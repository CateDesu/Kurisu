use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{Core, EventKind, EventOrigin};
#[cfg(target_os = "linux")]
use mpris::{PlaybackStatus, PlayerFinder};
use parking_lot::Mutex;
use serde::Serialize;

use crate::commands::{self, AppState, TrackingConfig};
use crate::discord;
use crate::library;
use crate::mpvipc;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(unused_imports))]
use crate::recognize::basename;
#[cfg(target_os = "linux")]
use crate::recognize::strip_ext;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(unused_imports))]
use crate::recognize::{recognize_title, recognize_title_sources, TitleRecognition};

#[cfg(test)]
#[path = "playback_config_tests.rs"]
mod config_tests;

const TICK: Duration = Duration::from_secs(5);
const MAX_POSITION_INTERVAL: Duration = TICK.saturating_mul(3);
const AUTO_ASK_DELAY: Duration = Duration::from_secs(15);
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
const BROWSER_PLAYERS: &[&str] = &[
    "firefox",
    "librewolf",
    "mozilla",
    "zen",
    "waterfox",
    "floorp",
    "chrome",
    "chromium",
    "brave",
    "vivaldi",
    "opera",
    "edge",
    "browser",
    "kdeconnect",
    "playerctld",
    // Windows can report Firefox without its name.
    "308046b0af4a39cb", // Firefox default install
    "e7cf176e110c211b", // Firefox alternate install
    "spotify",
    // Music titles can resemble episodes. Windows exposes no file URL to check audio extensions.
    "amberol",
    "lollypop",
    "rhythmbox",
    "elisa",
    "audacious",
    "foobar2000",
    "musicbee",
    "clementine",
    "strawberry",
    "quodlibet",
    "deadbeef",
    "sayonara",
    "gmusicbrowser",
    "cmus",
    "mpd",
];

/// Known video players override substring exclusions in Windows IDs.
#[cfg_attr(not(windows), allow(dead_code))]
const KNOWN_VIDEO_PLAYERS: &[&str] = &[
    "mpv",
    "vlc",
    "mpc-hc",
    "mpc-be",
    "potplayer",
    "celluloid",
    "haruna",
    "smplayer",
];

const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "m4a", "m4b", "mka", "aac", "ogg", "oga", "opus", "wav", "wma", "aif", "aiff",
    "aifc", "ape", "wv", "wvp", "tta",
];

fn is_audio_url(url: &str) -> bool {
    let parsed = reqwest::Url::parse(url).ok();
    let path = parsed
        .as_ref()
        .filter(|u| matches!(u.scheme(), "http" | "https" | "file"))
        .map_or(url, |u| u.path());
    let decoded = crate::recognize::percent_decode(path);
    let name = decoded.rsplit(['/', '\\']).next().unwrap_or_default();
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    AUDIO_EXTS.contains(&ext.to_lowercase().as_str())
}

#[derive(Debug, Serialize, Clone)]
pub struct NowPlaying {
    pub active: bool,
    pub player: String,
    pub title: String,
    pub matched: Option<String>,
    pub media_id: Option<i64>,
    pub episode: Option<i64>,
    pub length_us: i64,
    pub position_us: i64,
}

#[derive(Debug, Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct TrackingPrompt {
    pub media_id: i64,
    pub episode: i64,
    pub title: String,
    pub raw_title: String,
    pub progress: i64,
}

enum ProgressOutcome {
    Rejected,
    Accepted,
}

type ProgressTask = tokio::task::JoinHandle<Result<ProgressOutcome, String>>;

struct ActiveTrack {
    key: TrackKey,
    accumulated: Duration,
    unobserved_prompt_time: Duration,
    last_tick: Instant,
    last_position: Option<i64>,
    last_rate: f64,
    unchanged_playback: Duration,
    position_discontinuous: bool,
    position_gap: bool,
    was_playing: bool,
    eof_after_playing: bool,
    prompt_watch: Option<PromptWatch>,
    incremented: bool,
    asked: bool,
    fail_count: u32,
    retry_at: Option<Instant>,
    history_recorded: Arc<AtomicBool>,
    push: Option<ProgressTask>,
    work: PlaybackWork,
}

impl Drop for ActiveTrack {
    fn drop(&mut self) {
        if let Some(push) = self.push.take() {
            self.work.retire(push);
        }
    }
}

impl ActiveTrack {
    fn new(key: TrackKey, work: PlaybackWork) -> Self {
        Self {
            key,
            accumulated: Duration::ZERO,
            unobserved_prompt_time: Duration::ZERO,
            last_tick: Instant::now(),
            last_position: None,
            last_rate: 2.0,
            unchanged_playback: Duration::ZERO,
            position_discontinuous: false,
            position_gap: false,
            was_playing: false,
            eof_after_playing: false,
            prompt_watch: None,
            incremented: false,
            asked: false,
            fail_count: 0,
            retry_at: None,
            history_recorded: Arc::default(),
            push: None,
            work,
        }
    }

    fn watched_episode(&self) -> WatchedEpisode {
        WatchedEpisode {
            key: self.key.clone(),
            recorded: self.history_recorded.clone(),
        }
    }

    fn prompt_time(&self) -> Duration {
        self.accumulated + self.unobserved_prompt_time
    }

    fn credit_sample(&mut self, info: &TickInfo, same_mpv_eof: bool) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_tick);
        self.last_tick = now;
        let position = (info.position_us >= 0 && (info.length_us > 0 || info.position_us > 0))
            .then_some(info.position_us);
        let previous = std::mem::replace(&mut self.last_position, position);
        // A gap leaves continuity unknown but still allows elapsed prompt time.
        self.position_gap |= position.is_none();
        let rate = info
            .rate
            .filter(|rate| (0.01..=100.0).contains(rate))
            .unwrap_or(2.0);
        // A rate change can occur between samples.
        let max_rate = std::mem::replace(&mut self.last_rate, rate)
            .max(rate)
            .max(2.0);
        let final_frame = same_mpv_eof
            && !info.playing
            && info.length_us > 0
            && position.is_some_and(|pos| pos > 0 && pos.abs_diff(info.length_us) <= 1_000_000)
            && previous.is_some();
        if !(info.playing || final_frame) || !self.was_playing {
            if previous != position && previous.is_some() {
                self.position_discontinuous = true;
            }
            self.unchanged_playback = Duration::ZERO;
            return false;
        }
        if let Some((before, after)) = previous.zip(position) {
            let interval = (self.unchanged_playback + elapsed).min(MAX_POSITION_INTERVAL);
            if after == before {
                self.unchanged_playback = interval;
                return !self.position_discontinuous && !self.position_gap;
            }
            self.unchanged_playback = Duration::ZERO;
            let advance = Duration::from_micros(after.abs_diff(before));
            // Allow faster playback and coarse player timestamps without crediting seek jumps.
            if after < before || advance.as_secs_f64() > interval.as_secs_f64() * max_rate + 1.0 {
                self.position_discontinuous = true;
                return false;
            }
            if info.playing {
                self.accumulated += interval.min(advance);
            }
        } else {
            self.unchanged_playback = Duration::ZERO;
            if !self.position_discontinuous {
                self.unobserved_prompt_time += elapsed.min(TICK * 2);
            }
            return false;
        }
        self.position_discontinuous = false;
        self.position_gap = false;
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
struct TrackKey {
    source: TrackSource,
    player: Option<String>,
    track_id: Option<String>,
    mpv_endpoint: Option<PathBuf>,
    process_id: Option<u32>,
    mpv_entry_id: Option<u64>,
    media_id: Option<i64>,
    episode: Option<i64>,
    session: Option<String>,
}

impl TrackKey {
    fn same_mpv_instance(&self, next: &Self) -> bool {
        (self.process_id.is_some() && self.process_id == next.process_id)
            || (self.mpv_endpoint.is_some() && self.mpv_endpoint == next.mpv_endpoint)
    }

    fn continues_with(&self, next: &mut Self) -> bool {
        let processes = self.process_id.zip(next.process_id);
        if self.media_id != next.media_id
            || self.episode != next.episode
            || self.session != next.session
            || processes.is_some_and(|(previous, current)| previous != current)
            || self
                .player
                .as_ref()
                .zip(next.player.as_ref())
                .is_some_and(|(previous, current)| previous != current)
        {
            return false;
        }
        if let (Some(previous), Some(current)) = (&self.mpv_endpoint, &next.mpv_endpoint) {
            if previous != current
                || self
                    .mpv_entry_id
                    .zip(next.mpv_entry_id)
                    .is_some_and(|(previous, current)| previous != current)
            {
                return false;
            }
        }
        let same_process = processes.is_some_and(|(previous, current)| previous == current);
        let same_session = self.player.is_some() && self.player == next.player;
        if self.mpv_endpoint.is_some() != next.mpv_endpoint.is_some()
            && !same_process
            && !same_session
        {
            return false;
        }
        let same_player = self.player == next.player || same_process;
        let same_file = matches!((&self.source, &next.source),
            (TrackSource::File(previous), TrackSource::File(current)) if previous == current);
        let same_title_track = matches!(
            (&self.source, &next.source),
            (TrackSource::Title(_), TrackSource::Title(_))
        ) && self.track_id.is_some()
            && self.track_id == next.track_id;
        if !(same_file || same_player && (self.source == next.source || same_title_track)) {
            return false;
        }
        if same_player
            && self.track_id.is_some()
            && next.track_id.is_some()
            && self.track_id != next.track_id
        {
            return false;
        }
        if let (TrackSource::File(previous), TrackSource::File(current)) =
            (&self.source, &mut next.source)
        {
            if (current.reported == current.resolved || current.reported.to_str().is_none())
                && previous.reported != previous.resolved
                && previous.reported.to_str().is_some()
            {
                current.reported.clone_from(&previous.reported);
            }
        }
        if next.player.is_none() {
            next.player.clone_from(&self.player);
        }
        if self.player == next.player && next.track_id.is_none() {
            next.track_id.clone_from(&self.track_id);
        }
        if next.mpv_endpoint.is_none() {
            next.mpv_endpoint.clone_from(&self.mpv_endpoint);
        }
        if same_player || next.mpv_endpoint.is_some() {
            next.process_id = next.process_id.or(self.process_id);
        }
        if next.mpv_endpoint.is_some() {
            next.mpv_entry_id = next.mpv_entry_id.or(self.mpv_entry_id);
        }
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
enum TrackSource {
    File(PlaybackFile),
    Location(String),
    Title(String),
}

#[derive(Clone)]
struct PlaybackFile {
    reported: std::path::PathBuf,
    resolved: std::path::PathBuf,
    identity: Option<library::FileIdentity>,
}

impl PartialEq for PlaybackFile {
    fn eq(&self, other: &Self) -> bool {
        self.resolved == other.resolved && self.identity == other.identity
    }
}

impl Eq for PlaybackFile {}

impl PlaybackFile {
    fn history_path(&self) -> Option<&str> {
        let identity = self.identity?;
        [&self.reported, &self.resolved]
            .into_iter()
            .find_map(|path| {
                path.to_str()
                    .filter(|_| library::file_identity(path) == Some(identity))
            })
    }
}

pub(crate) struct WatchedEpisode {
    key: TrackKey,
    recorded: Arc<AtomicBool>,
}

// A sent confirmation can outlive the active track and its prompt.
pub(crate) type PromptWatch = Arc<Mutex<Option<WatchedEpisode>>>;

impl WatchedEpisode {
    pub(crate) fn record(&self, state: &AppState, origin: EventOrigin) {
        record_history(state, origin, &self.key, &self.recorded);
    }
}

const MAX_AUTO_PUSH_FAILURES: u32 = 4;

fn auto_push_backoff(fail_count: u32) -> Duration {
    match fail_count {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_secs(120),
        _ => Duration::from_secs(600),
    }
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
struct AutoGate {
    incremented: bool,
    was_playing_before: bool,
    eof_after_playing: bool,
    accumulated: Duration,
    fail_count: u32,
    retry_due: bool,
    length_us: i64,
    position_us: i64,
    auto_percent: u64,
    episode: i64,
    progress: i64,
}

impl AutoGate {
    fn pct(&self) -> f64 {
        if self.length_us <= 0 {
            0.0
        } else if self.eof_after_playing {
            // At EOF MPV can still report the start time of the final frame.
            100.0
        } else {
            (self.position_us as f64 / self.length_us as f64) * 100.0
        }
    }

    /// Resuming or seeking past the threshold is not evidence of watching.
    fn should_push(&self) -> bool {
        !self.incremented
            && self.watched_enough()
            && self.retry_due
            && self.fail_count < MAX_AUTO_PUSH_FAILURES
            && self.episode > self.progress
    }

    fn watched_enough(&self) -> bool {
        self.was_playing_before
            && self.accumulated >= min_watch_time(self.length_us)
            && self.pct() >= self.auto_percent as f64
    }
}

fn min_watch_time(length_us: i64) -> Duration {
    if length_us <= 0 {
        return Duration::from_secs(60);
    }
    let quarter = Duration::from_micros((length_us / 4) as u64);
    quarter.min(Duration::from_secs(60))
}

#[derive(Clone, Default)]
struct PlaybackWork {
    active: Arc<AtomicUsize>,
    idle: Arc<tokio::sync::Notify>,
    retired: Arc<Mutex<Vec<ProgressTask>>>,
}

struct WorkGuard(PlaybackWork);

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl PlaybackWork {
    fn retire(&self, push: ProgressTask) {
        self.retired.lock().push(push);
    }

    async fn join_retired(&self, finished_only: bool) {
        let tasks = {
            let mut retired = self.retired.lock();
            let mut tasks = Vec::new();
            let mut index = 0;
            while index < retired.len() {
                if !finished_only || retired[index].is_finished() {
                    tasks.push(retired.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            tasks
        };
        for task in tasks {
            if let Err(error) = task.await {
                log::warn!("retired playback write failed to join: {error}");
            }
        }
    }

    fn guard(&self) -> WorkGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        WorkGuard(self.clone())
    }

    fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let guard = self.guard();
        tokio::spawn(async move {
            let _guard = guard;
            future.await
        })
    }

    fn spawn_blocking<F, T>(&self, work: F) -> tokio::task::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let guard = self.guard();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            work()
        })
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    fn abort(&self) {
        self.0.abort();
    }

    async fn join(&mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn join_or_cancel<F, T>(
    work: &PlaybackWork,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    future: F,
) -> Option<Result<T, tokio::task::JoinError>>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut task = AbortOnDrop(work.spawn(future));
    tokio::select! {
        result = task.join() => Some(result),
        _ = cancel.changed() => {
            task.abort();
            let _ = task.join().await;
            None
        }
    }
}

pub(crate) struct PlaybackTask {
    cancel: tokio::sync::watch::Sender<bool>,
    handle: Option<tokio::task::JoinHandle<()>>,
    work: PlaybackWork,
}

impl PlaybackTask {
    pub async fn shutdown(mut self) {
        self.cancel.send_replace(true);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        self.work.join_retired(false).await;
        self.work.wait_idle().await;
    }
}

impl Drop for PlaybackTask {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// A tick panic does not stop later playback checks.
pub(crate) fn spawn(app: Core) -> PlaybackTask {
    let (cancel, mut receiver) = tokio::sync::watch::channel(false);
    let work = PlaybackWork::default();
    let worker = work.clone();
    let runtime = app.clone();
    let handle = runtime.spawn(async move {
        let mut active: Option<ActiveTrack> = None;
        let mut recognition = RecognitionCache::default();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {},
                _ = receiver.changed() => break,
            }
            if *receiver.borrow() {
                break;
            }
            let app_tick = app.clone();
            let prev = active.take();
            let mut cache = std::mem::take(&mut recognition);
            let tick_work = worker.clone();
            let Some(joined) = join_or_cancel(&worker, &mut receiver, async move {
                let mut track = prev;
                let result = tick(&app_tick, &tick_work, &mut track, &mut cache).await;
                (track, cache, result)
            })
            .await
            else {
                break;
            };
            match joined {
                Ok((track, cache, result)) => {
                    active = track;
                    recognition = cache;
                    if let Err(e) = result {
                        log::debug!("playback tick error: {e}");
                    }
                }
                Err(e) => {
                    active = None;
                    log::warn!("playback tick panicked (watcher continues): {e}");
                }
            }
            worker.join_retired(true).await;
        }
        drop(active);
    });
    PlaybackTask {
        cancel,
        handle: Some(handle),
        work,
    }
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
#[derive(Clone)]
struct TickInfo {
    playing: bool,
    eof_reached: bool,
    player: String,
    player_id: Option<String>,
    player_track_id: Option<String>,
    mpv_endpoint: Option<PathBuf>,
    process_id: Option<u32>,
    mpv_entry_id: Option<u64>,
    location: String,
    title: String,
    length_us: i64,
    position_us: i64,
    rate: Option<f64>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    recognition_conflict: bool,
    media_id: Option<i64>,
    matched_title: Option<String>,
    episode: Option<i64>,
}

impl TickInfo {
    fn key(&self, session: Option<String>) -> TrackKey {
        let source = if let Some(reported) = video_path(&self.location) {
            let resolved = reported.canonicalize().unwrap_or_else(|_| reported.clone());
            let identity = library::file_identity(&resolved);
            TrackSource::File(PlaybackFile {
                reported,
                resolved,
                identity,
            })
        } else if !self.location.is_empty() {
            TrackSource::Location(self.location.clone())
        } else {
            TrackSource::Title(self.title.clone())
        };
        let player = self.player_id.clone().or_else(|| {
            (self.mpv_endpoint.is_none() && !matches!(source, TrackSource::File(_)))
                .then(|| self.player.clone())
        });
        TrackKey {
            source,
            player,
            track_id: self.player_track_id.clone(),
            mpv_endpoint: self.mpv_endpoint.clone(),
            process_id: self.process_id,
            mpv_entry_id: self.mpv_entry_id,
            media_id: self.media_id,
            episode: self.episode,
            session,
        }
    }
}

async fn tick(
    app: &Core,
    work: &PlaybackWork,
    active: &mut Option<ActiveTrack>,
    recognition: &mut RecognitionCache,
) -> anyhow::Result<()> {
    let state = app.state();
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let probe_token = expected_token.clone();
    let app_for_blocking = app.clone();
    let previous = active
        .as_ref()
        .filter(|track| track.was_playing)
        .map(|track| (track.key.clone(), track.accumulated));
    let mut cache = std::mem::take(recognition);
    let (cache, sample) = work
        .spawn_blocking(move || {
            let identify = |info: TickInfo| {
                let key = info.key(probe_token);
                (info, key)
            };
            #[cfg(test)]
            if let Some(info) = cache.probe_result.take() {
                return (cache, Ok(info.map(identify)));
            }
            let previous = previous.as_ref().map(|(key, elapsed)| (key, *elapsed));
            let sample =
                read_now(&app_for_blocking, &mut cache, previous).map(|info| info.map(identify));
            (cache, sample)
        })
        .await?;
    *recognition = cache;
    let sample = sample?;
    let _session_guard = state.entry_lock.lock().await;
    if state.anilist.lock().token() != expected_token || !state.origin_is_current(origin) {
        *active = None;
        app.update_discord(None);
        return Ok(());
    }

    let Some((info, mut key)) = sample else {
        if active.is_some() {
            state.emit_from(origin, EventKind::NowPlaying(idle()));
            *active = None;
            app.update_discord(None);
        }
        return Ok(());
    };

    let same_mpv_eof = info.eof_reached
        && active
            .as_ref()
            .is_some_and(|track| track.key.same_mpv_instance(&key));
    let track = if let Some(track) = active
        .as_mut()
        .filter(|track| track.key.continues_with(&mut key))
    {
        track.key = key;
        track
    } else {
        state.clear_tracking_prompt_from(origin);
        active.insert(ActiveTrack::new(key, work.clone()))
    };
    state.emit_from(
        origin,
        EventKind::NowPlaying(NowPlaying {
            active: true,
            player: info.player.clone(),
            title: info.title.clone(),
            matched: info.matched_title.clone(),
            media_id: info.media_id,
            episode: info.episode,
            length_us: info.length_us,
            position_us: info.position_us,
        }),
    );

    let was_playing_before = track.was_playing;
    let watched_sample = track.credit_sample(&info, same_mpv_eof);
    track.eof_after_playing = same_mpv_eof
        && track.last_position.is_some()
        && !track.position_discontinuous
        && !track.position_gap
        && (watched_sample || track.eof_after_playing);
    track.was_playing = info.playing;

    let cfg = match read_config(app) {
        Ok(cfg) => cfg,
        Err(error) => {
            app.update_discord(None);
            return Err(anyhow::anyhow!(error));
        }
    };
    let entry_result = info
        .media_id
        .filter(|_| cfg.discord_enabled || info.episode.is_some())
        .map(|media_id| state.db.get_entry(media_id));
    let entry = entry_result
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .and_then(|entry| entry.as_ref());

    let desired = if cfg.discord_enabled {
        match (info.matched_title.as_ref(), info.media_id) {
            (Some(title), Some(_)) => {
                let (cover_url, total_episodes) = entry
                    .and_then(|e| e.media.as_ref())
                    .map(|m| {
                        (
                            m.cover_large.clone().or_else(|| m.cover_medium.clone()),
                            m.episodes,
                        )
                    })
                    .unwrap_or_default();
                Some(discord::PresenceInfo {
                    title: title.clone(),
                    episode: info.episode,
                    playing: info.playing,
                    length_us: info.length_us,
                    position_us: info.position_us,
                    cover_url,
                    total_episodes,
                })
            }
            _ => None,
        }
    } else {
        None
    };
    app.update_discord(desired);

    let Some(media_id) = info.media_id else {
        return Ok(());
    };
    let Some(episode) = info.episode else {
        return Ok(());
    };
    let Some(entry) = entry else {
        return Ok(());
    };
    let progress = entry.progress;

    if track.push.as_ref().is_some_and(|push| push.is_finished()) {
        let result = track
            .push
            .take()
            .unwrap()
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
        match result {
            Ok(ProgressOutcome::Rejected) => {}
            Ok(ProgressOutcome::Accepted) => {
                track.incremented = true;
                if state
                    .db
                    .get_entry(media_id)
                    .ok()
                    .flatten()
                    .is_some_and(|entry| entry.progress >= episode)
                {
                    record_history(state, origin, &track.key, &track.history_recorded);
                }
            }
            Err(e) => {
                track.fail_count += 1;
                track.retry_at = Some(Instant::now() + auto_push_backoff(track.fail_count));
                if track.fail_count >= MAX_AUTO_PUSH_FAILURES {
                    log::warn!(
                        "auto progress-update of {media_id} failed {} times, giving up on this track: {e}",
                        track.fail_count
                    );
                } else {
                    log::warn!(
                        "auto progress-update of {media_id} failed (attempt {}), retrying later: {e}",
                        track.fail_count
                    );
                }
            }
        }
    }

    // Emit at most one prompt offer per track, and never while auto progress is active or done.
    if cfg.auto_ask
        && info.playing
        && episode > progress
        && !track.asked
        && track.prompt_watch.is_none()
        && !track.incremented
        && track.push.is_none()
        && track.prompt_time() >= AUTO_ASK_DELAY
    {
        track.asked = true;
        state.emit_tracking_offer(
            origin,
            EventKind::TrackingAsk(TrackingPrompt {
                media_id,
                episode,
                title: info
                    .matched_title
                    .clone()
                    .unwrap_or_else(|| info.title.clone()),
                raw_title: info.title.clone(),
                progress,
            }),
            track.prompt_watch.insert(PromptWatch::default()).clone(),
        );
    }

    let gate = AutoGate {
        incremented: track.incremented,
        was_playing_before: was_playing_before || track.eof_after_playing,
        eof_after_playing: track.eof_after_playing,
        accumulated: track.accumulated,
        fail_count: track.fail_count,
        retry_due: track.retry_at.map(|t| Instant::now() >= t).unwrap_or(true),
        length_us: info.length_us,
        position_us: info.position_us,
        auto_percent: cfg.auto_percent,
        episode,
        progress,
    };
    let eligible_sample = watched_sample || track.eof_after_playing;
    let watched_enough = eligible_sample && gate.watched_enough();
    if watched_enough && progress >= episode {
        record_history(state, origin, &track.key, &track.history_recorded);
    }
    match cfg.mode.as_str() {
        "prompt" if info.playing && episode > progress => {
            if track.prompt_watch.is_none()
                && !track.incremented
                && track.push.is_none()
                && track.prompt_time() >= Duration::from_secs(cfg.prompt_seconds)
            {
                state.emit_tracking_offer(
                    origin,
                    EventKind::TrackingPrompt(TrackingPrompt {
                        media_id,
                        episode,
                        title: info
                            .matched_title
                            .clone()
                            .unwrap_or_else(|| info.title.clone()),
                        raw_title: info.title.clone(),
                        progress,
                    }),
                    track.prompt_watch.insert(PromptWatch::default()).clone(),
                );
            }
        }
        "auto" if eligible_sample && gate.should_push() && track.push.is_none() => {
            let handle = app.clone();
            let watched = track.watched_episode();
            track.push = Some(work.spawn(async move {
                let state = handle.state();
                let result = commands::watcher_set_progress_from(
                    state,
                    origin,
                    media_id,
                    episode,
                    expected_token.as_deref(),
                )
                .await?;
                let _guard = state.entry_lock.lock().await;
                if state.anilist.lock().token() != expected_token
                    || !state.origin_is_current(origin)
                {
                    return Ok(ProgressOutcome::Rejected);
                }
                if let Some(entry) = result {
                    state.emit_from(origin, EventKind::EpisodeUpdated(entry.clone()));
                }
                let progress_reached = state
                    .db
                    .get_entry(media_id)
                    .ok()
                    .flatten()
                    .is_some_and(|entry| entry.progress >= episode);
                if progress_reached {
                    watched.record(state, origin);
                }
                Ok(ProgressOutcome::Accepted)
            }));
        }
        _ => {}
    }
    if watched_enough && progress < episode && matches!(track.key.source, TrackSource::File(_)) {
        if let Some(watched) = &track.prompt_watch {
            *watched.lock() = Some(track.watched_episode());
        }
    }

    Ok(())
}

fn video_path(source: &str) -> Option<std::path::PathBuf> {
    let path = if std::path::Path::new(source).is_absolute() {
        std::path::PathBuf::from(source)
    } else if let Ok(url) = reqwest::Url::parse(source) {
        if url.scheme() != "file" {
            return None;
        }
        url.to_file_path().ok()?
    } else {
        std::path::PathBuf::from(source)
    };
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                crate::recognize::VIDEO_EXTS
                    .iter()
                    .any(|video| ext.eq_ignore_ascii_case(video))
            })
    {
        return None;
    }
    Some(path)
}

// Callers hold entry_lock while checking and recording the episode.
fn record_history(state: &AppState, origin: EventOrigin, key: &TrackKey, recorded: &AtomicBool) {
    if !recorded.load(Ordering::Relaxed) && save_history(state, origin, key) {
        recorded.store(true, Ordering::Relaxed);
    }
}

fn save_history(state: &AppState, origin: EventOrigin, watched: &TrackKey) -> bool {
    let (Some(media_id), Some(episode), TrackSource::File(path)) =
        (watched.media_id, watched.episode, &watched.source)
    else {
        return false;
    };
    let Some(path) = path.history_path() else {
        return false;
    };
    let Some(account_id) = origin.account_id else {
        return false;
    };
    let Ok(intent) = commands::write_origin_guard(state, origin, &watched.session) else {
        return false;
    };
    let result = state.db.record_watch(account_id, path, media_id, episode);
    drop(intent);
    match result {
        Ok(()) => {
            state.emit_from(origin, EventKind::WatchHistoryUpdated(media_id));
            true
        }
        Err(error) => {
            log::warn!("could not save local watch history: {error}");
            false
        }
    }
}

pub(crate) fn idle() -> NowPlaying {
    NowPlaying {
        active: false,
        player: String::new(),
        title: String::new(),
        matched: None,
        media_id: None,
        episode: None,
        length_us: 0,
        position_us: 0,
    }
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn probe_mpv(app: &Core, matches: &PlaybackMatches<'_>) -> Vec<TickInfo> {
    let paths = mpv_socket_paths(&app.state().db);
    mpvipc::probe(&paths)
        .iter()
        .map(|s| mpv_snapshot_info(matches, s))
        .collect()
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn mpv_socket_paths(db: &crate::db::Db) -> Vec<PathBuf> {
    let socket = match db.get_setting("tracking_mpv_socket") {
        Ok(socket) => socket.unwrap_or_default(),
        Err(error) => {
            log::warn!("MPV socket read failed, using defaults: {error}");
            String::new()
        }
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    let custom = socket.trim();
    if !custom.is_empty() {
        paths.push(PathBuf::from(custom));
    }
    for p in mpvipc::default_socket_paths() {
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn mpv_snapshot_info(matches: &PlaybackMatches<'_>, snap: &mpvipc::MpvSnapshot) -> TickInfo {
    let title = if snap.media_title.is_empty() {
        snap.filename.clone()
    } else {
        snap.media_title.clone()
    };
    let recognition = if is_audio_url(&snap.filename) {
        Ok(None)
    } else {
        matches.match_playing(&title, &snap.path)
    };
    let matched = recognition.ok().flatten();
    let base = basename(&snap.path);
    let episode = matched.and_then(|(m, binding)| playing_episode(m, &title, &base, binding));
    TickInfo {
        playing: snap.playing,
        eof_reached: snap.eof_reached,
        player: "mpv".into(),
        player_id: None,
        player_track_id: None,
        mpv_endpoint: snap.endpoint.clone(),
        process_id: snap.process_id,
        mpv_entry_id: snap.playlist_entry_id,
        location: snap.path.clone(),
        title,
        length_us: snap.duration_us,
        position_us: snap.position_us,
        rate: snap.rate,
        recognition_conflict: recognition.is_err(),
        media_id: matched.map(|(m, _)| m.media_id),
        matched_title: matched.map(|(m, _)| m.display.clone()),
        episode,
    }
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
#[derive(Default)]
struct RecognitionCache {
    // Weak identity prevents address reuse without retaining old matchers.
    matchers: std::sync::Weak<Vec<crate::recognize::Matcher>>,
    account: Option<i64>,
    entries: std::collections::VecDeque<RecognizedTitle>,
    #[cfg(test)]
    recognitions: usize,
    #[cfg(test)]
    probe_result: Option<Option<TickInfo>>,
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
struct RecognizedTitle {
    title: String,
    path: String,
    alias: String,
    extra_title: String,
    result: TitleRecognition<usize>,
    created: Instant,
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
impl RecognitionCache {
    const CAPACITY: usize = 16;
    const LIFETIME: Duration = Duration::from_secs(60);

    fn prepare(
        &mut self,
        matchers: &std::sync::Arc<Vec<crate::recognize::Matcher>>,
        account: Option<i64>,
    ) {
        let identity = std::sync::Arc::downgrade(matchers);
        if !self.matchers.ptr_eq(&identity) || self.account != account {
            self.entries.clear();
            self.matchers = identity;
            self.account = account;
        }
    }

    fn match_unbound<'a>(
        &mut self,
        matchers: &'a [crate::recognize::Matcher],
        title: &str,
        path: &str,
    ) -> TitleRecognition<&'a crate::recognize::Matcher> {
        self.match_unbound_sources(matchers, title, path, "", "")
    }

    fn match_unbound_sources<'a>(
        &mut self,
        matchers: &'a [crate::recognize::Matcher],
        title: &str,
        path: &str,
        alias: &str,
        extra_title: &str,
    ) -> TitleRecognition<&'a crate::recognize::Matcher> {
        let now = Instant::now();
        self.entries
            .retain(|entry| now.duration_since(entry.created) < Self::LIFETIME);
        if let Some(entry) = self.entries.iter().find(|entry| {
            entry.title == title
                && entry.path == path
                && entry.alias == alias
                && entry.extra_title == extra_title
        }) {
            return entry
                .result
                .map(|index| index.and_then(|index| matchers.get(index)));
        }
        #[cfg(test)]
        {
            self.recognitions += 1;
        }
        let matched = if alias.is_empty() && extra_title.is_empty() {
            recognize_title(matchers, title, path)
        } else {
            let path_base = basename(path);
            let alias_base = basename(alias);
            let mut sources = Vec::with_capacity(4);
            for source in [title, path_base.as_str(), alias_base.as_str(), extra_title] {
                if !source.is_empty() && !sources.contains(&source) {
                    sources.push(source);
                }
            }
            recognize_title_sources(matchers, &sources)
        };
        let result = matched.map(|matched| {
            matched.and_then(|matched| {
                matchers
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, matched))
            })
        });
        if self.entries.len() == Self::CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(RecognizedTitle {
            title: title.into(),
            path: path.into(),
            alias: alias.into(),
            extra_title: extra_title.into(),
            result,
            created: now,
        });
        matched
    }
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
struct PlaybackMatches<'a> {
    db: &'a crate::db::Db,
    matchers: &'a [crate::recognize::Matcher],
    bindings: std::cell::OnceCell<Option<library::BindingPaths>>,
    recognition: std::cell::RefCell<&'a mut RecognitionCache>,
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
impl<'a> PlaybackMatches<'a> {
    // Recreate each poll so edits and filesystem changes become visible.
    fn new(
        db: &'a crate::db::Db,
        matchers: &'a std::sync::Arc<Vec<crate::recognize::Matcher>>,
        recognition: &'a mut RecognitionCache,
    ) -> Self {
        recognition.prepare(matchers, crate::sync_queue::account_id(db));
        Self {
            db,
            matchers,
            bindings: std::cell::OnceCell::new(),
            recognition: std::cell::RefCell::new(recognition),
        }
    }

    fn match_unbound(
        &self,
        title: &str,
        path: &str,
    ) -> TitleRecognition<&'a crate::recognize::Matcher> {
        self.recognition
            .borrow_mut()
            .match_unbound(self.matchers, title, path)
    }

    fn bindings(&self) -> Option<&library::BindingPaths> {
        self.bindings
            .get_or_init(|| match library::get_bindings(self.db) {
                Ok(bindings) => Some(library::BindingPaths::new(&bindings)),
                Err(error) => {
                    log::warn!("cannot read library bindings, skipping playback match: {error}");
                    None
                }
            })
            .as_ref()
    }

    fn match_playing(
        &self,
        title: &str,
        path: &str,
    ) -> TitleRecognition<(
        &'a crate::recognize::Matcher,
        Option<library::LibraryBinding>,
    )> {
        if is_audio_url(path) {
            return Ok(None);
        }
        let Some(bindings) = self.bindings() else {
            return Ok(None);
        };
        if let Some((matched, binding)) = bindings.bound_match(self.matchers, path) {
            return Ok(Some((matched, Some(binding))));
        }
        self.match_unbound(title, path)
            .map(|matched| matched.map(|m| (m, None)))
    }

    #[cfg(target_os = "linux")]
    fn match_paired_playing(
        &self,
        title: &str,
        mpris_location: &str,
        ipc_location: &str,
        ipc_title: &str,
    ) -> TitleRecognition<(
        &'a crate::recognize::Matcher,
        Option<library::LibraryBinding>,
    )> {
        if is_audio_url(ipc_location) || is_audio_url(mpris_location) {
            return Ok(None);
        }
        let Some(bindings) = self.bindings() else {
            return Ok(None);
        };
        if let Some((matched, binding)) = bindings.bound_match(self.matchers, ipc_location) {
            return Ok(Some((matched, Some(binding))));
        }
        self.recognition
            .borrow_mut()
            .match_unbound_sources(
                self.matchers,
                title,
                mpris_location,
                ipc_location,
                ipc_title,
            )
            .map(|matched| matched.map(|m| (m, None)))
    }
}

fn playing_episode(
    matched: &crate::recognize::Matcher,
    title: &str,
    filename: &str,
    binding: Option<library::LibraryBinding>,
) -> Option<i64> {
    let candidates = if binding.is_some() {
        [filename, title]
    } else {
        [title, filename]
    };
    library::resolve_bound_episode(matched, &candidates, binding)
}

#[cfg(target_os = "linux")]
fn playing_episode_paired(
    matched: &crate::recognize::Matcher,
    title: &str,
    mpris_filename: &str,
    ipc_filename: &str,
    ipc_title: &str,
    binding: Option<library::LibraryBinding>,
) -> Option<i64> {
    let raw = if binding.is_some() {
        [ipc_filename, title, mpris_filename, ipc_title]
    } else {
        [title, mpris_filename, ipc_filename, ipc_title]
    };
    let mut candidates = Vec::with_capacity(raw.len());
    for candidate in raw {
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    library::resolve_bound_episode(matched, &candidates, binding)
}

fn preferred_source(
    sources: impl IntoIterator<Item = TickInfo>,
    previous: Option<(&TrackKey, Duration)>,
) -> Option<TickInfo> {
    let rank = |info: &TickInfo| {
        // Give an eligible final frame one tick before another player takes over.
        let finishing = info.eof_reached
            && info.episode.is_some()
            && info.length_us > 0
            && previous.is_some_and(|(key, elapsed)| {
                if elapsed < min_watch_time(info.length_us) {
                    return false;
                }
                let mut next = info.key(key.session.clone());
                key.same_mpv_instance(&next) && key.continues_with(&mut next)
            });
        (
            finishing,
            info.playing,
            info.media_id.is_some(),
            info.episode.is_some(),
            info.length_us > 0 && info.position_us >= 0,
            video_path(&info.location).is_some(),
        )
    };
    sources
        .into_iter()
        .map(|info| (rank(&info), info))
        .reduce(|(best_rank, best), (next_rank, next)| {
            let same_paused_track_at_eof = next_rank == best_rank
                && next.eof_reached
                && !best.eof_reached
                && best.player_id.is_none()
                && best.mpv_endpoint.is_none()
                && next.media_id == best.media_id
                && next.episode == best.episode
                && same_playback_location(&next.location, &best.location);
            if next_rank > best_rank || same_paused_track_at_eof {
                (next_rank, next)
            } else {
                (best_rank, best)
            }
        })
        .map(|(_, info)| info)
}

fn same_playback_location(a: &str, b: &str) -> bool {
    !a.is_empty() && a == b
        || video_path(a).zip(video_path(b)).is_some_and(|(a, b)| {
            a == b
                || a.canonicalize()
                    .ok()
                    .zip(b.canonicalize().ok())
                    .is_some_and(|(a, b)| a == b)
        })
}

#[cfg(target_os = "linux")]
fn mpris_players(finder: &PlayerFinder) -> Vec<mpris::Player> {
    finder
        .iter_players()
        .map(|players| players.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn mpris_timeline(player: &mpris::Player, metadata: &mpris::Metadata) -> (i64, i64) {
    let microseconds = |duration: Duration| i64::try_from(duration.as_micros()).ok();
    let position = player.get_position().ok().and_then(microseconds);
    (
        position
            .and(metadata.length())
            .and_then(microseconds)
            .unwrap_or(0),
        position.unwrap_or(0),
    )
}

#[cfg(target_os = "linux")]
fn mpris_process_id(player: &mpris::Player) -> Option<u32> {
    if player.bus_name_trimmed().split('.').next() != Some("mpv") {
        return None;
    }
    const DBUS: &str = "org.freedesktop.DBus";
    let (pid,): (u32,) = dbus::blocking::Connection::new_session()
        .ok()?
        .with_proxy(DBUS, "/org/freedesktop/DBus", Duration::from_millis(500))
        .method_call(DBUS, "GetConnectionUnixProcessID", (player.unique_name(),))
        .ok()?;
    (pid != 0).then_some(pid)
}

#[cfg(target_os = "linux")]
fn mpris_source(player: &mpris::Player, matches: &PlaybackMatches<'_>, playing: bool) -> TickInfo {
    let md = player.get_metadata().unwrap_or_default();
    let title = md.title().unwrap_or_default();
    let url = md.url().unwrap_or_default();
    let recognition = matches.match_playing(title, url);
    let matched = recognition.ok().flatten();
    let base = basename(url);
    let episode = matched.and_then(|(m, binding)| playing_episode(m, title, &base, binding));
    let (length_us, position_us) = mpris_timeline(player, &md);
    TickInfo {
        playing,
        eof_reached: false,
        player: player.identity().to_string(),
        player_id: Some(format!("{} {}", player.bus_name(), player.unique_name())),
        player_track_id: md
            .track_id()
            .filter(|id| *id != mpris::TrackID::no_track())
            .map(String::from),
        mpv_endpoint: None,
        process_id: mpris_process_id(player),
        mpv_entry_id: None,
        location: url.to_string(),
        title: title.to_string(),
        length_us,
        position_us,
        rate: player.get_playback_rate().ok(),
        recognition_conflict: recognition.is_err(),
        media_id: matched.map(|(m, _)| m.media_id),
        matched_title: matched.map(|(m, _)| m.display.clone()),
        episode,
    }
}

#[cfg(target_os = "linux")]
fn preferred_linux_source(
    mut sessions: Vec<TickInfo>,
    mut ipc: Vec<TickInfo>,
    matches: &PlaybackMatches<'_>,
    previous: Option<(&TrackKey, Duration)>,
) -> Option<TickInfo> {
    // MPV reports the opened path and EOF over IPC even when MPRIS reports a canonical URL.
    for session in &mut sessions {
        let Some(index) = ipc.iter().position(|snapshot| {
            snapshot.process_id.is_some()
                && snapshot.process_id == session.process_id
                && (session.location.is_empty()
                    || same_playback_location(&snapshot.location, &session.location))
        }) else {
            continue;
        };
        let mut snapshot = ipc.remove(index);
        snapshot.player = std::mem::take(&mut session.player);
        snapshot.player_id = session.player_id.take();
        snapshot.player_track_id = session.player_track_id.take();
        if snapshot.media_id.is_none()
            && !snapshot.recognition_conflict
            && !session.recognition_conflict
            && (!session.title.is_empty() || !session.location.is_empty())
            && !is_audio_url(&snapshot.location)
        {
            let ipc_base = basename(&snapshot.location);
            let mpris_base = basename(&session.location);
            let ipc_title = strip_ext(&snapshot.title);
            let extra_ipc_title = !snapshot.title.is_empty()
                && ipc_title != ipc_base
                && ipc_title != mpris_base
                && ipc_title != strip_ext(&session.title);
            if session.location.is_empty()
                || (!ipc_base.is_empty() && mpris_base != ipc_base)
                || extra_ipc_title
            {
                let extra_title = if extra_ipc_title {
                    ipc_title.as_str()
                } else {
                    ""
                };
                let recognition = if session.location.is_empty() && !extra_ipc_title {
                    matches.match_playing(&session.title, &snapshot.location)
                } else {
                    matches.match_paired_playing(
                        &session.title,
                        &session.location,
                        &snapshot.location,
                        extra_title,
                    )
                };
                session.recognition_conflict = recognition.is_err();
                let matched = recognition.ok().flatten();
                session.media_id = matched.map(|(m, _)| m.media_id);
                session.matched_title = matched.map(|(m, _)| m.display.clone());
                session.episode = matched.and_then(|(m, binding)| {
                    if session.location.is_empty() && !extra_ipc_title {
                        playing_episode(m, &session.title, &ipc_base, binding)
                    } else {
                        playing_episode_paired(
                            m,
                            &session.title,
                            &mpris_base,
                            &ipc_base,
                            extra_title,
                            binding,
                        )
                    }
                });
            }
            if session.media_id.is_some() && !session.title.is_empty() {
                snapshot.title = std::mem::take(&mut session.title);
            }
            snapshot.recognition_conflict = session.recognition_conflict;
            snapshot.media_id = session.media_id;
            snapshot.matched_title = session.matched_title.take();
            snapshot.episode = session.episode;
        } else if !session.location.is_empty()
            && session.media_id == snapshot.media_id
            && session.episode != snapshot.episode
        {
            if let Ok(Some((matched, None))) =
                matches.match_playing(&snapshot.title, &snapshot.location)
            {
                snapshot.episode = playing_episode_paired(
                    matched,
                    &session.title,
                    &basename(&session.location),
                    &basename(&snapshot.location),
                    &snapshot.title,
                    None,
                );
            }
        }
        if snapshot.length_us <= 0 || snapshot.position_us < 0 {
            snapshot.length_us = session.length_us;
            snapshot.position_us = session.position_us;
        }
        *session = snapshot;
    }
    preferred_source(sessions.into_iter().chain(ipc), previous)
}

#[cfg(target_os = "linux")]
fn read_now(
    app: &Core,
    cache: &mut RecognitionCache,
    previous: Option<(&TrackKey, Duration)>,
) -> anyhow::Result<Option<TickInfo>> {
    let state = app.state();
    let matchers = state.matchers.lock().clone();
    let matches = PlaybackMatches::new(&state.db, &matchers, cache);
    let mut sources = Vec::new();
    if let Ok(finder) = PlayerFinder::new() {
        for player in mpris_players(&finder)
            .into_iter()
            .filter(|p| !is_browser(p))
        {
            let playing = match player.get_playback_status() {
                Ok(PlaybackStatus::Playing) => true,
                Ok(PlaybackStatus::Paused) => false,
                _ => continue,
            };
            sources.push(mpris_source(&player, &matches, playing));
        }
    }
    Ok(preferred_linux_source(
        sources,
        probe_mpv(app, &matches),
        &matches,
        previous,
    ))
}

fn read_config(app: &Core) -> Result<TrackingConfig, String> {
    TrackingConfig::try_load(&app.state().db)
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn is_browser_str(id: &str) -> bool {
    let id = id.to_lowercase();
    if KNOWN_VIDEO_PLAYERS.iter().any(|p| id.contains(p)) {
        return false;
    }
    BROWSER_PLAYERS.iter().any(|b| id.contains(b))
}

#[cfg(target_os = "linux")]
fn is_browser(player: &mpris::Player) -> bool {
    is_browser_str(&format!("{} {}", player.bus_name(), player.identity()))
}

#[cfg(any(windows, test))]
fn windows_timeline(start: Option<i64>, end: Option<i64>, position: Option<i64>) -> (i64, i64) {
    let Some(start) = start else {
        return (0, 0);
    };
    let relative = |timestamp: i64| {
        timestamp
            .checked_sub(start)
            .filter(|value| *value >= 0)
            .map(|value| value / 10)
    };
    let position = position.and_then(relative);
    (
        position.and(end).and_then(relative).unwrap_or(0),
        position.unwrap_or(0),
    )
}

#[cfg(any(windows, test))]
fn is_windows_game_client(id: &str) -> bool {
    let id = id.to_lowercase();
    let app = id.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    const CLIENTS: &[&str] = &[
        "vrchat",
        "vrchatinc.vrchat",
        "com.vrchat",
        "riotclient",
        "riotclientservices",
        "riotclientux",
        "riotclientuxrender",
        "leagueclient",
        "leagueclientux",
        "leagueclientuxrender",
        "com.riotgames",
        "riotgames",
        "steam",
        "steamwebhelper",
        "steamvr",
        "com.valvesoftware.steam",
        "valve.steam",
        "epicgameslauncher",
        "epicwebhelper",
        "epic games launcher",
        "com.epicgames",
        "battle.net",
        "blizzard battle.net",
        "blizzard.battlenet",
        "blizzardentertainment.battle.net",
        "com.blizzard",
        "eadesktop",
        "ealauncher",
        "eabackgroundservice",
        "ea desktop",
        "ea app",
        "origin",
        "originwebhelperservice",
        "com.ea",
        "ubisoftconnect",
        "ubisoftgamelauncher",
        "ubisoft connect",
        "uplay",
        "uplaywebcore",
        "com.ubisoft",
        "galaxyclient",
        "gog galaxy",
        "gog.galaxy",
        "com.gog.galaxy",
        "microsoft.gamingapp",
        "microsoft.xboxapp",
        "microsoft.xboxgamingoverlay",
        "xbox",
        "itch",
        "io.itch",
        "playnite",
        "prismlauncher",
        "multimc",
        "minecraftlauncher",
        "minecraft launcher",
        "com.mojang.minecraftlauncher",
        "robloxplayerbeta",
        "robloxplayerlauncher",
        "robloxcorporation.roblox",
        "rockstargameslauncher",
        "rockstar games launcher",
        "com.rockstargames.launcher",
        "amazon games",
        "amazongames",
        "hoyoplay",
        "oculusclient",
    ];
    CLIENTS.iter().any(|name| {
        app.strip_prefix(name).is_some_and(|suffix| {
            suffix.is_empty() || suffix.starts_with(['.', '_', '!', '-', ' '])
        })
    })
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionMediaType {
    Video,
    Music,
    Other,
}

#[cfg(any(windows, test))]
fn windows_video_session(
    player: &str,
    title: &str,
    video_types: [Option<SessionMediaType>; 2],
) -> bool {
    let player = player.to_lowercase();
    let app = player.rsplit(['/', '\\']).next().unwrap_or_default();
    if app.trim().is_empty()
        || title.trim().is_empty()
        || is_browser_str(app)
        || is_windows_game_client(app)
        || is_audio_url(title)
    {
        return false;
    }
    let vlc = matches!(app, "vlc" | "vlc.exe" | "vlc media player")
        || app
            .strip_prefix("videolan.vlc")
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['_', '!']));
    if video_types.contains(&Some(SessionMediaType::Other))
        || video_types.contains(&Some(SessionMediaType::Music)) && !vlc
    {
        return false;
    }
    // VLC's SMTC plugin labels video metadata as Music to display the artist.
    video_types.contains(&Some(SessionMediaType::Video))
        || vlc
        || KNOWN_VIDEO_PLAYERS.iter().any(|name| app.contains(name))
}

#[cfg(windows)]
fn read_now(
    app: &Core,
    cache: &mut RecognitionCache,
    previous: Option<(&TrackKey, Duration)>,
) -> anyhow::Result<Option<TickInfo>> {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSessionManager as SessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    };
    use windows::Media::MediaPlaybackType;
    let state = app.state();
    let matchers = state.matchers.lock().clone();
    let matches = PlaybackMatches::new(&state.db, &matchers, cache);
    let mut sources = Vec::new();
    let sessions = SessionManager::RequestAsync()
        .and_then(|request| request.join())
        .and_then(|manager| manager.GetSessions());
    if let Ok(sessions) = sessions {
        for session in sessions {
            let player = session
                .SourceAppUserModelId()
                .map(|h| h.to_string_lossy())
                .unwrap_or_default();
            let app = player.rsplit(['/', '\\']).next().unwrap_or_default();
            if is_browser_str(app) || is_windows_game_client(app) {
                continue;
            }
            let Ok(playback) = session.GetPlaybackInfo() else {
                continue;
            };
            let playing = match playback.PlaybackStatus() {
                Ok(PlaybackStatus::Playing) => true,
                Ok(PlaybackStatus::Paused) => false,
                _ => continue,
            };
            let Ok(properties) = session
                .TryGetMediaPropertiesAsync()
                .and_then(|op| op.join())
            else {
                continue;
            };
            let title = properties
                .Title()
                .map(|h| h.to_string_lossy())
                .unwrap_or_default();
            let video_type = |kind: Option<MediaPlaybackType>| {
                kind.filter(|kind| *kind != MediaPlaybackType::Unknown)
                    .map(|kind| match kind {
                        MediaPlaybackType::Video => SessionMediaType::Video,
                        MediaPlaybackType::Music => SessionMediaType::Music,
                        _ => SessionMediaType::Other,
                    })
            };
            if !windows_video_session(
                &player,
                &title,
                [
                    video_type(playback.PlaybackType().and_then(|kind| kind.Value()).ok()),
                    video_type(properties.PlaybackType().and_then(|kind| kind.Value()).ok()),
                ],
            ) {
                continue;
            }
            let timeline = session.GetTimelineProperties().ok();
            let (length_us, position_us) = windows_timeline(
                timeline
                    .as_ref()
                    .and_then(|t| t.StartTime().ok())
                    .map(|t| t.Duration),
                timeline
                    .as_ref()
                    .and_then(|t| t.EndTime().ok())
                    .map(|t| t.Duration),
                timeline
                    .as_ref()
                    .and_then(|t| t.Position().ok())
                    .map(|t| t.Duration),
            );
            let recognition = matches.match_unbound(&title, "");
            let matched = recognition.ok().flatten();
            let episode =
                matched.and_then(|m| library::resolve_bound_episode(m, &[title.as_str()], None));
            sources.push(TickInfo {
                playing,
                eof_reached: false,
                player,
                player_id: None,
                player_track_id: None,
                mpv_endpoint: None,
                process_id: None,
                mpv_entry_id: None,
                location: String::new(),
                title,
                length_us,
                position_us,
                rate: playback.PlaybackRate().and_then(|rate| rate.Value()).ok(),
                recognition_conflict: recognition.is_err(),
                media_id: matched.map(|m| m.media_id),
                matched_title: matched.map(|m| m.display.clone()),
                episode,
            });
        }
    }
    sources.extend(probe_mpv(app, &matches));
    Ok(preferred_source(sources, previous))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_now(
    _app: &Core,
    _cache: &mut RecognitionCache,
    _previous: Option<(&TrackKey, Duration)>,
) -> anyhow::Result<Option<TickInfo>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoPlatform;
    impl crate::Platform for NoPlatform {
        fn open_url(&self, _: &str) -> Result<(), String> {
            panic!("unexpected platform call")
        }
        fn open_path(&self, _: &std::path::Path) -> Result<(), String> {
            panic!("unexpected platform call")
        }
        fn reveal_path(&self, _: &std::path::Path) -> Result<(), String> {
            panic!("unexpected platform call")
        }
    }

    async fn assert_tick_progress_origin(
        cancel_before_tick: bool,
        cancel_after_spawn: bool,
        already_pending: bool,
        local_history: bool,
    ) {
        use crate::{anilist, Db, ListEntry, User};
        use serde_json::json;
        use std::path::Path;

        let remote = |progress| json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
        let (mut api, mut requests) = anilist::mock_api(vec![
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":remote(3)}}}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":remote(5)}})),
        ])
        .await;
        api.record_viewer(7);
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.replace_account(
            "test-session",
            &User {
                id: 7,
                ..Default::default()
            },
        )
        .unwrap();
        db.upsert_entry(&ListEntry {
            id: Some(22),
            media_id: 1,
            status: "CURRENT".into(),
            progress: 3,
            score: Some(0.0),
            ..Default::default()
        })
        .unwrap();
        db.set_setting("tracking_mode", "auto").unwrap();
        let core = Core::from_db(
            db,
            std::env::temp_dir().join("kurisu-playback-origin-fixture"),
            tokio::runtime::Handle::current(),
            Arc::new(NoPlatform),
        );
        let state = core.state();
        *state.anilist.lock() = api;
        if already_pending {
            let (_, pending, _) = crate::sync_queue::stage(
                state,
                1,
                crate::sync_queue::Patch {
                    progress: Some(4),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
            crate::sync_queue::local_entry(state, &pending).unwrap();
        }
        let saved_entry = serde_json::to_value(state.db.get_entry(1).unwrap()).unwrap();
        let saved_pending = serde_json::to_value(state.db.pending(7).unwrap()).unwrap();
        if cancel_before_tick {
            state.cancel_login();
        }
        let origin = state.origin();
        assert_eq!(origin.generation, u64::from(cancel_before_tick));
        let folder_label =
            format!("origin-{cancel_before_tick}-{cancel_after_spawn}-{already_pending}");
        let folder = local_history.then(|| BindingFolder::new(&folder_label));
        let info = TickInfo {
            location: if let Some(folder) = &folder {
                let path = folder.0.join("episode05.mkv");
                std::fs::write(&path, []).unwrap();
                path.to_str().unwrap().into()
            } else {
                "https://example.org/episode05.m3u8".into()
            },
            length_us: 100_000_000,
            position_us: 90_000_000,
            ..source("fixture", true, Some(1), Some(5))
        };
        let work = PlaybackWork::default();
        let mut track = ActiveTrack::new(info.key(Some("test-session".into())), work.clone());
        track.was_playing = true;
        track.last_position = Some(info.position_us);
        track.accumulated = Duration::from_secs(60);
        let mut active = Some(track);
        let mut recognition = RecognitionCache {
            probe_result: Some(Some(info.clone())),
            ..Default::default()
        };
        tick(&core, &work, &mut active, &mut recognition)
            .await
            .unwrap();
        let task = active
            .as_ref()
            .unwrap()
            .push
            .as_ref()
            .expect("tick must spawn an automatic write");
        // The current thread has not yielded since tick spawned the writer.
        assert!(!task.is_finished());
        assert!(matches!(
            requests.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        if cancel_after_spawn {
            state.cancel_login();
        }
        assert_eq!(state.origin_is_current(origin), !cancel_after_spawn);
        assert_eq!(
            state.anilist.lock().token().as_deref(),
            Some("test-session")
        );
        assert_eq!(state.origin().account_id, Some(7));
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        assert!(active
            .as_ref()
            .unwrap()
            .push
            .as_ref()
            .unwrap()
            .is_finished());
        assert!(!requests.is_closed());
        if cancel_after_spawn {
            assert!(
                requests.try_recv().is_err(),
                "obsolete tick changed cached {:?}",
                state.db.get_entry(1).unwrap()
            );
            assert_eq!(
                serde_json::to_value(state.db.get_entry(1).unwrap()).unwrap(),
                saved_entry
            );
            assert_eq!(
                serde_json::to_value(state.db.pending(7).unwrap()).unwrap(),
                saved_pending
            );
            assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
        }
        // Joining the task here would bypass tick's recovery state.
        for _ in 0..3 {
            recognition.probe_result = Some(Some(info.clone()));
            tick(&core, &work, &mut active, &mut recognition)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
                .await
                .unwrap();
        }
        let track = active.as_ref().unwrap();
        assert!(track.key == info.key(Some("test-session".into())));
        assert!(track.accumulated >= Duration::from_secs(60));
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().progress,
            5,
            "same track must recover after rejection, pending={already_pending}"
        );
        assert!(track.incremented);
        assert!(track.push.is_none());
        assert_eq!(track.fail_count, 0);
        assert!(track.retry_at.is_none());
        assert_eq!(
            track.history_recorded.load(Ordering::Relaxed),
            local_history
        );
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(local_history)
        );
        assert!(!requests.is_closed());
        let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        if already_pending {
            assert!(sent.is_empty());
            assert_eq!(
                state
                    .db
                    .pending_change(7, 1)
                    .unwrap()
                    .unwrap()
                    .patch
                    .progress,
                Some(5)
            );
        } else {
            assert!(state.db.pending(7).unwrap().is_empty());
            assert_eq!(sent.len(), 2);
            assert!(sent[0]["query"]
                .as_str()
                .unwrap()
                .contains("mediaListEntry"));
            assert_eq!(
                sent[0]["variables"],
                json!({"mediaId":1,"scoreFormat":null})
            );
            assert!(sent[1]["query"]
                .as_str()
                .unwrap()
                .contains("SaveMediaListEntry"));
            assert_eq!(
                sent[1]["variables"],
                json!({"id":22,"progress":5,"scoreFormat":null})
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tick_progress_rejects_cancellation_before_the_spawned_writer_is_polled() {
        assert_tick_progress_origin(false, true, false, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tick_progress_recovers_a_pending_update_after_rejecting_a_stale_task() {
        assert_tick_progress_origin(false, true, true, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tick_progress_accepts_an_unchanged_generation() {
        for already_pending in [false, true] {
            assert_tick_progress_origin(false, false, already_pending, true).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tick_progress_accepts_a_fresh_tick_after_cancellation() {
        for already_pending in [false, true] {
            assert_tick_progress_origin(true, false, already_pending, true).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tick_progress_accepts_updates_without_local_history() {
        for already_pending in [false, true] {
            assert_tick_progress_origin(false, false, already_pending, false).await;
        }
    }

    #[tokio::test]
    async fn service_shutdown_joins_a_cancelled_tick() {
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let work = PlaybackWork::default();
        let worker = work.clone();
        let (cancel, mut receiver) = tokio::sync::watch::channel(false);
        let (entered, started) = tokio::sync::oneshot::channel();
        let drops = Arc::new(AtomicUsize::new(0));
        let marker = drops.clone();
        let handle = tokio::spawn(async move {
            join_or_cancel(&worker, &mut receiver, async move {
                let _drop = Dropped(marker);
                let _ = entered.send(());
                std::future::pending::<()>().await;
            })
            .await;
        });
        started.await.unwrap();
        crate::Services {
            tasks: Vec::new(),
            playback: Some(PlaybackTask {
                cancel,
                handle: Some(handle),
                work,
            }),
            started: None,
        }
        .shutdown()
        .await;
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn service_shutdown_waits_for_started_blocking_probe() {
        use std::sync::atomic::AtomicBool;
        let work = PlaybackWork::default();
        let worker = work.clone();
        let probe_work = work.clone();
        let (cancel, mut receiver) = tokio::sync::watch::channel(false);
        let (entered, started) = tokio::sync::oneshot::channel();
        let (watcher_done, watcher_exited) = tokio::sync::oneshot::channel();
        let probe_exited = Arc::new(AtomicBool::new(false));
        let exited = probe_exited.clone();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let handle = tokio::spawn(async move {
            join_or_cancel(&worker, &mut receiver, async move {
                let probe = probe_work.spawn_blocking(move || {
                    let _ = entered.send(());
                    let _ = released.recv_timeout(Duration::from_secs(10));
                    exited.store(true, Ordering::Release);
                });
                let _ = probe.await;
            })
            .await;
            let _ = watcher_done.send(());
        });
        tokio::time::timeout(Duration::from_secs(3), started)
            .await
            .unwrap()
            .unwrap();
        let mut shutdown = tokio::spawn(async move {
            crate::Services {
                tasks: Vec::new(),
                playback: Some(PlaybackTask {
                    cancel,
                    handle: Some(handle),
                    work,
                }),
                started: None,
            }
            .shutdown()
            .await;
            probe_exited.load(Ordering::Acquire)
        });
        tokio::time::timeout(Duration::from_secs(3), watcher_exited)
            .await
            .unwrap()
            .unwrap();
        let early = tokio::time::timeout(Duration::from_millis(80), &mut shutdown).await;
        release.send(()).unwrap();
        let returned_early = early.is_ok();
        let probe_exited_at_shutdown = match early {
            Ok(result) => result.unwrap(),
            Err(_) => tokio::time::timeout(Duration::from_secs(3), shutdown)
                .await
                .unwrap()
                .unwrap(),
        };
        assert!(
            !returned_early,
            "shutdown returned while the blocking probe was held"
        );
        assert!(
            probe_exited_at_shutdown,
            "shutdown must follow the probe's exit"
        );
    }

    #[tokio::test]
    async fn service_shutdown_joins_a_retired_track_write() {
        let work = PlaybackWork::default();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let completed = Arc::new(AtomicUsize::new(0));
        let recorded = completed.clone();
        let mut track = ActiveTrack::new(
            TrackKey {
                source: TrackSource::Title("synthetic player".into()),
                player: None,
                track_id: None,
                mpv_endpoint: None,
                process_id: None,
                mpv_entry_id: None,
                media_id: Some(1),
                episode: Some(3),
                session: Some("synthetic session".into()),
            },
            work.clone(),
        );
        track.push = Some(work.spawn(async move {
            let _ = entered.send(());
            let _ = released.await;
            recorded.fetch_add(1, Ordering::SeqCst);
            Ok(ProgressOutcome::Accepted)
        }));
        started.await.unwrap();
        drop(track);
        let (cancel, _) = tokio::sync::watch::channel(false);
        let shutdown = tokio::spawn(
            crate::Services {
                tasks: Vec::new(),
                playback: Some(PlaybackTask {
                    cancel,
                    handle: Some(tokio::spawn(async {})),
                    work,
                }),
                started: None,
            }
            .shutdown(),
        );
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), shutdown)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }

    struct SqlCount<'a> {
        db: &'a crate::db::Db,
        count: Box<std::cell::Cell<usize>>,
    }

    impl<'a> SqlCount<'a> {
        fn new(db: &'a crate::db::Db) -> Self {
            unsafe extern "C" fn record(
                _: u32,
                context: *mut std::ffi::c_void,
                _: *mut std::ffi::c_void,
                _: *mut std::ffi::c_void,
            ) -> i32 {
                let count = unsafe { &*context.cast::<std::cell::Cell<usize>>() };
                count.set(count.get() + 1);
                0
            }
            let mut trace = Self {
                db,
                count: Box::default(),
            };
            let result = unsafe {
                rusqlite::ffi::sqlite3_trace_v2(
                    db.0.lock().handle(),
                    rusqlite::ffi::SQLITE_TRACE_STMT,
                    Some(record),
                    std::ptr::from_mut(trace.count.as_mut()).cast(),
                )
            };
            assert_eq!(result, rusqlite::ffi::SQLITE_OK);
            trace
        }
    }

    impl Drop for SqlCount<'_> {
        fn drop(&mut self) {
            unsafe {
                rusqlite::ffi::sqlite3_trace_v2(
                    self.db.0.lock().handle(),
                    0,
                    None,
                    std::ptr::null_mut(),
                );
            }
        }
    }

    #[test]
    fn mpv_socket_discovery_reads_one_fresh_setting_instead_of_six() {
        let db = playback_binding_db();
        let defaults = mpvipc::default_socket_paths();
        assert_eq!(mpv_socket_paths(&db), defaults);
        for custom in ["  \t\n", " /custom/mpv.sock \n", " /changed/mpv.sock "] {
            db.set_setting("tracking_mpv_socket", custom).unwrap();
            let trace = SqlCount::new(&db);
            let config = TrackingConfig::load(&db);
            assert_eq!(trace.count.get(), 6);
            let paths = mpv_socket_paths(&db);
            assert_eq!(trace.count.get(), 7);
            let mut expected = defaults.clone();
            if !custom.trim().is_empty() {
                expected.insert(0, custom.trim().into());
            }
            assert_eq!(paths, expected);
            assert_eq!(config.mpv_ipc_socket, custom);
        }
        if let Some(default) = defaults.first().and_then(|path| path.to_str()) {
            db.set_setting("tracking_mpv_socket", default).unwrap();
            assert_eq!(mpv_socket_paths(&db), defaults);
        }
        db.0.lock()
            .execute(
                "UPDATE settings SET value=X'FF' WHERE key='tracking_mpv_socket'",
                [],
            )
            .unwrap();
        assert_eq!(mpv_socket_paths(&db), defaults);
        db.set_setting("tracking_mpv_socket", "/recovered/mpv.sock")
            .unwrap();
        db.set_setting("tracking_mode", "auto").unwrap();
        assert_eq!(
            mpv_socket_paths(&db)[0],
            PathBuf::from("/recovered/mpv.sock")
        );
        assert_eq!(TrackingConfig::load(&db).mode, "auto");
        db.delete_setting("tracking_mpv_socket").unwrap();
        assert_eq!(mpv_socket_paths(&db), defaults);
        db.0.lock().execute_batch("DROP TABLE settings").unwrap();
        assert_eq!(mpv_socket_paths(&db), defaults);
        println!("MPV socket discovery: 1 settings query instead of 6");
    }

    #[test]
    fn unchanged_sources_reuse_recognition_but_keep_timing_and_selection_fresh() {
        let db = playback_binding_db();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        for poll in 0..10 {
            let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
            let sources = [
                ("Some Show - 03", Some(1), Some(3)),
                ("Other Show - 07", Some(2), Some(7)),
                ("Unknown Program", None, None),
            ]
            .map(|(title, media_id, episode)| {
                let snapshot = mpvipc::MpvSnapshot {
                    endpoint: None,
                    process_id: None,
                    playlist_entry_id: None,
                    playing: poll % 2 == 1 && media_id == Some(2),
                    eof_reached: false,
                    path: format!("/videos/{title}.mkv"),
                    media_title: title.into(),
                    filename: format!("{title}.mkv"),
                    duration_us: 1_200_000_000 + poll,
                    position_us: poll * 5_000_000,
                    rate: None,
                };
                let info = mpv_snapshot_info(&matches, &snapshot);
                assert_eq!((info.media_id, info.episode), (media_id, episode));
                assert_eq!(info.playing, snapshot.playing);
                assert_eq!(info.length_us, snapshot.duration_us);
                assert_eq!(info.position_us, snapshot.position_us);
                info
            });
            assert_eq!(
                preferred_source(sources, None).unwrap().media_id,
                Some(if poll % 2 == 0 { 1 } else { 2 })
            );
            assert_eq!(cache.recognitions, 3);
        }
        assert_eq!(cache.entries.len(), 3);
        assert!(cache
            .entries
            .iter()
            .any(|entry| matches!(entry.result, Ok(None))));
        println!("3 sources over 10 polls: 3 recognitions instead of 30");
    }

    #[test]
    fn recognition_cache_tracks_exact_titles_paths_matchers_and_accounts() {
        let db = playback_binding_db();
        let mut matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let lookup = |matchers: &std::sync::Arc<Vec<crate::recognize::Matcher>>,
                      cache: &mut RecognitionCache,
                      title: &str,
                      path: &str| {
            PlaybackMatches::new(&db, matchers, cache)
                .match_playing(title, path)
                .unwrap()
                .map(|(matched, _)| matched.media_id)
        };
        for (title, path) in [
            ("Some Show - 03", "/video.mkv"),
            ("Some Show - 04", "/video.mkv"),
            ("Some Show - 04", "/alternate.mkv"),
            ("Some Show - 04 ", "/alternate.mkv"),
        ] {
            assert_eq!(lookup(&matchers, &mut cache, title, path), Some(1));
        }
        assert_eq!(cache.recognitions, 4);
        for account in [Some("7"), Some("8"), None, Some("invalid"), Some("7")] {
            if let Some(account) = account {
                db.set_setting("anilist_user_id", account).unwrap();
            } else {
                db.delete_setting("anilist_user_id").unwrap();
            }
            let before = cache.recognitions;
            assert_eq!(
                lookup(&matchers, &mut cache, "Some Show - 04", "/alternate.mkv"),
                Some(1)
            );
            assert_eq!(
                cache.recognitions - before,
                usize::from(account != Some("invalid"))
            );
        }
        let old = std::sync::Arc::downgrade(&matchers);
        db.delete_entry(1).unwrap();
        matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        assert!(old.upgrade().is_none());
        let before = cache.recognitions;
        assert_eq!(
            lookup(&matchers, &mut cache, "Some Show - 04", "/alternate.mkv"),
            None
        );
        assert_eq!(cache.recognitions, before + 1);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(std::sync::Arc::strong_count(&matchers), 1);
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        assert_eq!(
            lookup(&matchers, &mut cache, "Some Show - 04", "/alternate.mkv"),
            Some(1)
        );
        assert_eq!(cache.recognitions, before + 2);
    }

    #[test]
    fn recognition_cache_bounds_capacity_and_age_including_misses() {
        let db = playback_binding_db();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        for index in 0..=RecognitionCache::CAPACITY {
            assert!(PlaybackMatches::new(&db, &matchers, &mut cache)
                .match_playing(&format!("Unknown Program {index}"), "")
                .unwrap()
                .is_none());
            assert!(cache.entries.len() <= RecognitionCache::CAPACITY);
        }
        let before = cache.recognitions;
        assert!(PlaybackMatches::new(&db, &matchers, &mut cache)
            .match_playing("Unknown Program 0", "")
            .unwrap()
            .is_none());
        assert_eq!(cache.recognitions, before + 1);
        assert_eq!(cache.entries.len(), RecognitionCache::CAPACITY);
        for entry in &mut cache.entries {
            entry.created = Instant::now() - RecognitionCache::LIFETIME;
        }
        assert!(PlaybackMatches::new(&db, &matchers, &mut cache)
            .match_playing("Unknown Program 0", "")
            .unwrap()
            .is_none());
        assert_eq!(cache.recognitions, before + 2);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn cached_recognition_preserves_seasons_ranges_and_single_episode_movies() {
        let db = playback_binding_db();
        for (id, title, episodes, format) in [
            (3, "Some Show Season 2", 12, "TV"),
            (4, "Example Movie", 1, "MOVIE"),
        ] {
            db.upsert_media(&crate::models::Media {
                id,
                title_english: Some(title.into()),
                episodes: Some(episodes),
                format: Some(format.into()),
                ..Default::default()
            })
            .unwrap();
            db.upsert_entry(&crate::models::ListEntry {
                media_id: id,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        }
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let cases = [
            ("Some Show - 03", Some(1), Some(3)),
            ("Some Show S02E04", Some(3), Some(4)),
            ("Some Show - 01-12", Some(1), None),
            ("Example Movie", Some(4), Some(1)),
        ];
        for _ in 0..3 {
            let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
            for (title, media_id, episode) in cases {
                let path = format!("/videos/{title}.mkv");
                let matched = matches.match_playing(title, &path).unwrap();
                let actual_episode = matched
                    .and_then(|(m, binding)| playing_episode(m, title, &basename(&path), binding));
                assert_eq!(
                    (matched.map(|(m, _)| m.media_id), actual_episode),
                    (media_id, episode),
                    "{title}"
                );
            }
            assert_eq!(cache.recognitions, cases.len());
        }
    }

    #[test]
    fn windows_media_timestamps_are_relative_to_the_start_of_the_item() {
        let timeline = |start_seconds: i64, end_seconds: i64, position_seconds: i64| {
            windows_timeline(
                Some(start_seconds * 10_000_000),
                Some(end_seconds * 10_000_000),
                Some(position_seconds * 10_000_000),
            )
        };
        assert_eq!(timeline(0, 100, 75), (100_000_000, 75_000_000));
        for start in [100, -100] {
            let (length_us, position_us) = timeline(start, start + 100, start + 75);
            assert_eq!((length_us, position_us), (100_000_000, 75_000_000));
            assert!(!AutoGate {
                length_us,
                position_us,
                ..watched()
            }
            .should_push());
        }
    }

    #[test]
    fn unavailable_or_invalid_windows_timestamps_do_not_trigger_auto_tracking() {
        for (start, end, position, expected) in [
            (Some(0), Some(100), None, (0, 0)),
            (None, Some(100), Some(75), (0, 0)),
            (Some(50), Some(100), Some(49), (0, 0)),
            (Some(50), None, Some(75), (0, 2)),
            (Some(50), Some(49), Some(75), (0, 2)),
            (Some(i64::MIN), Some(i64::MAX), Some(0), (0, 0)),
        ] {
            let (length_us, position_us) = windows_timeline(start, end, position);
            assert_eq!((length_us, position_us), expected);
            assert!(!AutoGate {
                length_us,
                position_us,
                ..watched()
            }
            .should_push());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broken_mpris_sessions_and_invalid_timelines_do_not_poison_tracking() {
        use dbus::arg::Variant;
        use dbus::channel::{MatchingReceiver, Sender};
        use std::io::BufRead;
        use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
        use std::sync::Arc;

        struct Bus(std::process::Child);
        impl Drop for Bus {
            fn drop(&mut self) {
                self.0.kill().ok();
                self.0.wait().ok();
            }
        }
        let mut bus = Bus(std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("install dbus-daemon to run the MPRIS integration test"));
        let mut address = String::new();
        std::io::BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_string();
        let broken = Arc::new(AtomicBool::new(true));
        let service_broken = broken.clone();
        let position = Arc::new(AtomicI64::new(42_000_000));
        let service_position = position.clone();
        let length = Arc::new(AtomicI64::new(1_200_000_000));
        let service_length = length.clone();
        let include_url = Arc::new(AtomicBool::new(true));
        let service_include_url = include_url.clone();
        let track_id = Arc::new(AtomicI64::new(1));
        let service_track_id = track_id.clone();
        let service_address = address.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let service = std::thread::spawn(move || {
            let connection = dbus::blocking::Connection::new_address(&service_address).unwrap();
            for name in ["aaa_healthy", "bbb_broken", "ccc_healthy"] {
                connection
                    .request_name(format!("org.mpris.MediaPlayer2.{name}"), false, false, true)
                    .unwrap();
            }
            connection.start_receive(
                dbus::message::MatchRule::new_method_call(),
                Box::new(move |message, connection| {
                    if message
                        .member()
                        .is_some_and(|member| member == "Introspect")
                    {
                        connection
                            .send(message.method_return().append1("<node/>"))
                            .unwrap();
                        return true;
                    }
                    let (_, property) = message.read2::<String, String>().unwrap();
                    let failed = message
                        .destination()
                        .is_some_and(|name| name.ends_with("bbb_broken"))
                        && service_broken.load(Ordering::SeqCst);
                    let response = match property.as_str() {
                        "Identity" if !failed => message.method_return().append1(Variant("VLC")),
                        "HasTrackList" => message.method_return().append1(Variant(false)),
                        "PlaybackStatus" => message.method_return().append1(Variant("Playing")),
                        "Position" => message
                            .method_return()
                            .append1(Variant(service_position.load(Ordering::SeqCst))),
                        "Metadata" => {
                            let mut metadata: dbus::arg::PropMap =
                                std::collections::HashMap::from([
                                    (
                                        "mpris:length".into(),
                                        Variant(Box::new(service_length.load(Ordering::SeqCst))
                                            as Box<dyn dbus::arg::RefArg>),
                                    ),
                                    (
                                        "xesam:title".into(),
                                        Variant(Box::new("Some Show - 03".to_string())
                                            as Box<dyn dbus::arg::RefArg>),
                                    ),
                                    (
                                        "mpris:trackid".into(),
                                        Variant(Box::new(
                                            dbus::Path::new(format!(
                                                "/fixture/{}",
                                                service_track_id.load(Ordering::SeqCst)
                                            ))
                                            .unwrap(),
                                        )
                                            as Box<dyn dbus::arg::RefArg>),
                                    ),
                                ]);
                            if service_include_url.load(Ordering::SeqCst) {
                                metadata.insert(
                                    "xesam:url".into(),
                                    Variant(Box::new(
                                        "file:///anime/Some%20Show%20-%2003.mkv".to_string(),
                                    )),
                                );
                            }
                            message.method_return().append1(Variant(metadata))
                        }
                        _ => message.error(
                            &"org.freedesktop.DBus.Error.UnknownProperty".into(),
                            c"session is unavailable",
                        ),
                    };
                    connection.send(response).unwrap();
                    true
                }),
            );
            ready_tx.send(()).unwrap();
            while matches!(
                stop_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                connection.process(Duration::from_millis(20)).unwrap();
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let connection = dbus::ffidisp::Connection::open_private(&address).unwrap();
        connection.register().unwrap();
        let finder = PlayerFinder::for_connection(connection);
        let players = mpris_players(&finder);
        let healthy = players
            .iter()
            .map(|player| {
                (
                    player.bus_name().to_string(),
                    player.get_playback_status().unwrap(),
                    player.get_metadata().unwrap().title().unwrap().to_string(),
                    player.get_position().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        broken.store(false, Ordering::SeqCst);
        let recovered = mpris_players(&finder).len();
        let timeline = || {
            let metadata = players[0].get_metadata().unwrap();
            mpris_timeline(&players[0], &metadata)
        };
        let valid_timeline = timeline();
        let invalid_positions = [-1, i64::MIN].map(|invalid| {
            position.store(invalid, Ordering::SeqCst);
            timeline()
        });
        position.store(42_000_000, Ordering::SeqCst);
        let invalid_lengths = [-1, i64::MIN].map(|invalid| {
            length.store(invalid, Ordering::SeqCst);
            timeline()
        });
        let db = playback_binding_db();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
        let local_sources: Vec<_> = players
            .iter()
            .map(|p| mpris_source(p, &matches, true))
            .collect();
        include_url.store(false, Ordering::SeqCst);
        let title_only: Vec<_> = players
            .iter()
            .map(|p| mpris_source(p, &matches, true))
            .collect();
        track_id.store(2, Ordering::SeqCst);
        let next_track = mpris_source(&players[0], &matches, true);
        include_url.store(true, Ordering::SeqCst);
        let next_local_track = mpris_source(&players[0], &matches, true);
        stop_tx.send(()).unwrap();
        service.join().unwrap();

        assert_eq!(healthy.len(), 2);
        assert!(healthy[0].0.ends_with("aaa_healthy"));
        assert!(healthy[1].0.ends_with("ccc_healthy"));
        for (_, status, title, position) in healthy {
            assert_eq!(status, PlaybackStatus::Playing);
            assert_eq!(title, "Some Show - 03");
            assert_eq!(position, Duration::from_secs(42));
        }
        assert_eq!(recovered, 3);
        assert_eq!(valid_timeline, (1_200_000_000, 42_000_000));
        assert_eq!(invalid_positions, [(0, 0); 2]);
        assert_eq!(invalid_lengths, [(0, 42_000_000); 2]);
        assert!(!local_sources[0]
            .key(None)
            .continues_with(&mut local_sources[1].key(None)));
        assert_eq!(title_only[0].player, title_only[1].player);
        assert_eq!(title_only[0].title, title_only[1].title);
        assert_eq!(title_only[0].media_id, Some(1));
        assert_eq!(title_only[0].episode, Some(3));
        assert!(title_only[0].key(None) != title_only[1].key(None));
        assert!(title_only[0].key(None) != next_track.key(None));
        assert!(!local_sources[0]
            .key(None)
            .continues_with(&mut next_local_track.key(None)));
        assert!(video_path(&title_only[0].location).is_none());
    }

    #[test]
    fn separated_release_titles_keep_episode_numbers_in_scans_and_playback() {
        struct Folder(std::path::PathBuf);
        impl Drop for Folder {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let folder = Folder(
            std::env::temp_dir().join(format!("kurisu-separated-titles-{}", std::process::id())),
        );
        std::fs::create_dir(&folder.0).unwrap();
        let cases = [
            ("Some.Show.-.05.-.Part.2.mkv", Some(5)),
            ("Some_Show_-_05_-_Part_2.mkv", Some(5)),
            ("Some_Show_-_05_-_1-2-3_Go.mkv", Some(5)),
            ("Some_Show_01-12.mkv", None),
            ("Some Show_01-12.mkv", None),
            ("Some_Show_E01-E12.mkv", None),
            ("Some_Show_01-12_1080p.mkv", None),
            ("Some.Show.mkv", None),
            ("Some_Show.mkv", None),
        ];
        for (filename, _) in cases {
            std::fs::write(folder.0.join(filename), []).unwrap();
        }
        let scan = library::ScanCache::default().scan(
            &[folder.0.to_str().unwrap().into()],
            &matchers,
            &Default::default(),
        );
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), cases.len());
        for file in scan.files {
            let filename = std::path::Path::new(&file.path)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            let expected = cases.iter().find(|(name, _)| *name == filename).unwrap().1;
            assert_eq!(file.media_id, Some(1), "{}", file.path);
            assert_eq!(file.episode, expected, "{}", file.path);
            assert!(!file.bound);
            for title in ["", "Some Show"] {
                let info = mpv_snapshot_info(
                    &PlaybackMatches::new(&db, &matchers, &mut cache),
                    &mpvipc::MpvSnapshot {
                        endpoint: None,
                        process_id: None,
                        playlist_entry_id: None,
                        playing: true,
                        eof_reached: false,
                        path: file.path.clone(),
                        media_title: title.into(),
                        filename: filename.into(),
                        duration_us: 1_200_000_000,
                        position_us: 1_100_000_000,
                        rate: None,
                    },
                );
                assert_eq!(
                    (info.media_id, info.episode),
                    (Some(1), expected),
                    "{filename}, title: {title}"
                );
            }
        }
    }

    #[test]
    fn bound_playback_uses_library_numbering_despite_embedded_titles() {
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let binding = Some(library::LibraryBinding {
            media_id: 1,
            episode_offset: -12,
            scope: None,
        });
        for title in ["Some Show - Episode 1", "Some Show - Episode 24"] {
            assert_eq!(
                playing_episode(&matchers[0], title, "ep13.mkv", binding),
                Some(1)
            );
        }
        assert_eq!(
            playing_episode(&matchers[0], "Some Show - Episode 13", "video.mkv", binding),
            Some(1)
        );
        assert_eq!(
            playing_episode(&matchers[0], "Some Show - Episode 13", "ep25.mkv", binding),
            None
        );
        assert_eq!(
            playing_episode(&matchers[0], "Some Show E13 and E14", "ep13.mkv", binding),
            Some(1)
        );
        for binding in [None, binding] {
            for filename in [
                "Some Show E13 and E14.mkv",
                "Some Show S01.E05 S02.E05.mkv",
                "Some Show Season 1 - 2 Batch.mkv",
                "Some Show Seasons 1, 2.mkv",
            ] {
                assert_eq!(
                    playing_episode(&matchers[0], "Some Show - Episode 13", filename, binding),
                    None,
                    "{filename}"
                );
            }
        }
    }

    struct BindingFolder(std::path::PathBuf);

    impl BindingFolder {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "kurisu-playback-bindings-{label}-{}",
                std::process::id()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for BindingFolder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn playback_binding_db() -> crate::db::Db {
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
        for (id, title) in [(1, "Some Show"), (2, "Other Show")] {
            db.upsert_media(&crate::models::Media {
                id,
                title_english: Some(title.into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
            db.upsert_entry(&crate::models::ListEntry {
                media_id: id,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        }
        db
    }

    #[test]
    fn playback_binding_snapshots_refresh_edits_and_failed_reads_each_poll() {
        let db = playback_binding_db();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let folder = BindingFolder::new("edits");
        let path = folder.0.join("ep13.mkv");
        std::fs::write(&path, []).unwrap();
        let snapshot = mpvipc::MpvSnapshot {
            endpoint: None,
            process_id: None,
            playlist_entry_id: None,
            playing: false,
            eof_reached: false,
            path: path.to_str().unwrap().into(),
            media_title: "Other Show - 03".into(),
            filename: "ep13.mkv".into(),
            duration_us: 1_200_000_000,
            position_us: 1_100_000_000,
            rate: None,
        };
        let bind = |offset| {
            let bindings = std::collections::HashMap::from([(
                folder.0.to_str().unwrap(),
                library::LibraryBinding {
                    media_id: 1,
                    episode_offset: offset,
                    scope: None,
                },
            )]);
            db.set_setting(
                "library_bindings",
                &serde_json::to_string(&bindings).unwrap(),
            )
            .unwrap();
        };
        let result = |matches: &PlaybackMatches<'_>| {
            let info = mpv_snapshot_info(matches, &snapshot);
            assert!(!info.playing);
            (info.media_id, info.episode)
        };

        assert_eq!(
            result(&PlaybackMatches::new(&db, &matchers, &mut cache)),
            (Some(2), None)
        );
        assert_eq!(cache.recognitions, 1);
        bind(-12);
        let first_poll = PlaybackMatches::new(&db, &matchers, &mut cache);
        assert_eq!(result(&first_poll), (Some(1), Some(1)));
        bind(-11);
        assert_eq!(result(&first_poll), (Some(1), Some(1)));
        assert_eq!(
            result(&PlaybackMatches::new(&db, &matchers, &mut cache)),
            (Some(1), Some(2))
        );

        db.set_setting("library_bindings", "{invalid").unwrap();
        let failed_poll = PlaybackMatches::new(&db, &matchers, &mut cache);
        assert_eq!(result(&failed_poll), (None, None));
        bind(-12);
        assert_eq!(result(&failed_poll), (None, None));
        assert_eq!(
            result(&PlaybackMatches::new(&db, &matchers, &mut cache)),
            (Some(1), Some(1))
        );

        library::unbind_media(&db, 1).unwrap();
        assert_eq!(
            result(&PlaybackMatches::new(&db, &matchers, &mut cache)),
            (Some(2), None)
        );
        assert_eq!(cache.recognitions, 1);
        bind(-12);
        let current_matchers = std::sync::Arc::new(
            crate::recognize::build_matchers(&db)
                .into_iter()
                .filter(|matcher| matcher.media_id == 2)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            result(&PlaybackMatches::new(&db, &current_matchers, &mut cache)),
            (Some(2), None)
        );
        assert_eq!(cache.recognitions, 2);
    }

    #[test]
    fn playback_uses_saved_scope_after_library_path_changes_type() {
        use library::LibraryBindingScope::{File, Folder};

        let db = playback_binding_db();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let folder = BindingFolder::new("path-type");
        let path = folder.0.join("Other Show - 03.mkv");
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let descendant = path.join("Other Show - 04.mkv");
        let child_url = reqwest::Url::from_file_path(&descendant).unwrap();
        let mut playback = |url: &reqwest::Url| {
            let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
            let (matched, binding) = matches.match_playing("", url.as_str()).unwrap().unwrap();
            (
                matched.media_id,
                playing_episode(matched, "", &basename(url.as_str()), binding),
            )
        };

        std::fs::write(&path, []).unwrap();
        library::bind_scoped_path(&db, url.as_str(), File, 1, 2).unwrap();
        assert_eq!(playback(&url), (1, Some(5)));

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(&descendant, []).unwrap();
        assert_eq!(playback(&child_url), (2, Some(4)));
        library::bind_scoped_path(&db, url.as_str(), Folder, 1, 2).unwrap();
        assert_eq!(playback(&child_url), (1, Some(6)));

        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, []).unwrap();
        assert_eq!(playback(&url), (2, Some(3)));
    }

    #[cfg(unix)]
    #[test]
    fn playback_binding_snapshots_refresh_symlinks_and_missing_paths() {
        use std::os::unix::fs::symlink;

        let db = playback_binding_db();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let folder = BindingFolder::new("symlinks");
        let first = folder.0.join("first");
        let second = folder.0.join("second");
        let alias = folder.0.join("alias");
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("ep13.mkv"), []).unwrap();
        }
        symlink(&first, &alias).unwrap();
        library::bind_path(&db, alias.to_str().unwrap(), 1, -12).unwrap();
        let matched = |matches: &PlaybackMatches<'_>, path: &std::path::Path| {
            matches
                .match_playing("", path.to_str().unwrap())
                .unwrap()
                .map(|(matcher, binding)| (matcher.media_id, binding.unwrap().episode_offset))
        };
        let first_poll = PlaybackMatches::new(&db, &matchers, &mut cache);
        assert_eq!(
            matched(&first_poll, &alias.join("ep13.mkv")),
            Some((1, -12))
        );
        std::fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        assert_eq!(matched(&first_poll, &alias.join("ep13.mkv")), None);

        let next_poll = PlaybackMatches::new(&db, &matchers, &mut cache);
        assert_eq!(matched(&next_poll, &first.join("ep13.mkv")), None);
        assert_eq!(
            matched(&next_poll, &second.join("ep13.mkv")),
            Some((1, -12))
        );
        std::fs::remove_file(&alias).unwrap();
        assert_eq!(
            matched(
                &PlaybackMatches::new(&db, &matchers, &mut cache),
                &second.join("ep13.mkv")
            ),
            None
        );
        symlink(&first, &alias).unwrap();
        assert_eq!(
            matched(
                &PlaybackMatches::new(&db, &matchers, &mut cache),
                &first.join("ep13.mkv")
            ),
            Some((1, -12))
        );
    }

    fn source(
        player: &str,
        playing: bool,
        media_id: Option<i64>,
        episode: Option<i64>,
    ) -> TickInfo {
        TickInfo {
            playing,
            eof_reached: false,
            player: player.into(),
            player_id: None,
            player_track_id: None,
            mpv_endpoint: None,
            process_id: None,
            mpv_entry_id: None,
            location: String::new(),
            title: "Title".into(),
            length_us: 0,
            position_us: 0,
            rate: None,
            recognition_conflict: false,
            media_id,
            matched_title: media_id.map(|_| "Anime".into()),
            episode,
        }
    }

    #[test]
    fn windows_sessions_reject_riot_clients_even_when_previews_claim_to_be_video() {
        for player in [
            "com.riotgames.RiotGames.RiotClient",
            "RiotClientServices.exe",
            "LeagueClientUx.exe",
            "COM.RIOTGAMES.RIOTGAMES.RIOTCLIENT",
        ] {
            for title in ["", "League of Legends", "Some Show - 03"] {
                for types in [
                    [None, None],
                    [Some(SessionMediaType::Video), None],
                    [Some(SessionMediaType::Video), Some(SessionMediaType::Video)],
                ] {
                    assert!(
                        !windows_video_session(player, title, types),
                        "{player}: {title}"
                    );
                }
            }
        }
    }

    #[test]
    fn windows_sessions_reject_game_clients_and_vrchat() {
        for player in [
            "VRChat",
            "VRCHAT.EXE",
            "com.vrchat.client",
            "VRChatInc.VRChat!App",
            r"C:\Program Files (x86)\Steam\steamapps\common\VRChat\VRChat.exe",
            "Steam.exe",
            "Steam.Client!App",
            "steamwebhelper.exe",
            "com.valvesoftware.steam",
            "SteamVR.exe",
            "EpicGamesLauncher.exe",
            "EpicWebHelper.exe",
            "com.epicgames.launcher",
            "Battle.net.exe",
            "Blizzard Battle.net Launcher",
            "com.blizzard.battlenet",
            "EADesktop.exe",
            "EALauncher.exe",
            "EABackgroundService.exe",
            "EA Desktop",
            "Origin.exe",
            "OriginWebHelperService.exe",
            "com.ea.origin",
            "UbisoftConnect.exe",
            "UbisoftGameLauncher.exe",
            "Ubisoft Connect",
            "uplay.exe",
            "UplayWebCore.exe",
            "com.ubisoft.connect",
            "GalaxyClient.exe",
            "GOG Galaxy",
            "com.gog.galaxy",
            "Microsoft.GamingApp_8wekyb3d8bbwe!Microsoft.Xbox.App",
            "Microsoft.XboxApp_8wekyb3d8bbwe!Microsoft.XboxApp",
            "Microsoft.XboxGamingOverlay_8wekyb3d8bbwe!App",
            "Xbox.exe",
            "itch.exe",
            "io.itch.itch",
            "Playnite.DesktopApp.exe",
            "Playnite.FullscreenApp.exe",
            "PrismLauncher.exe",
            "MultiMC.exe",
            "MinecraftLauncher.exe",
            "com.mojang.minecraftlauncher",
            "RobloxPlayerBeta.exe",
            "RobloxPlayerLauncher.exe",
            "ROBLOXCORPORATION.ROBLOX_55nm5eh3cm0pr!App",
            "Rockstar Games Launcher",
            "com.rockstargames.launcher",
            "Amazon Games",
            "HoYoPlay.exe",
            "OculusClient.exe",
        ] {
            for types in [
                [None, None],
                [Some(SessionMediaType::Video), None],
                [None, Some(SessionMediaType::Video)],
                [Some(SessionMediaType::Video), Some(SessionMediaType::Video)],
            ] {
                assert!(
                    !windows_video_session(player, "Some Show - 03", types),
                    "{player}: {types:?}"
                );
            }
        }
    }

    #[test]
    fn windows_sessions_game_exclusions_do_not_match_folders_or_video_titles() {
        for player in [
            r"C:\Users\VRChat\Programs\vlc.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Video Player\mpv.exe",
            r"C:\Users\EpicGamesLauncher\Programs\CustomVideoPlayer.exe",
            "OriginStoryPlayer.exe",
            "SteamshipVideo.exe",
            "itchyPlayer.exe",
        ] {
            for title in ["VRChat", "Steam - 03", "Origin - 04", "League of Legends"] {
                assert!(
                    windows_video_session(player, title, [Some(SessionMediaType::Video), None]),
                    "{player}: {title}"
                );
            }
        }
    }

    #[test]
    fn windows_sessions_game_clients_cannot_displace_video_playback() {
        let clients = ["VRChat.exe", "Steam.exe", "EpicGamesLauncher.exe"];
        let filter = |info: &TickInfo| {
            windows_video_session(
                &info.player,
                &info.title,
                [Some(SessionMediaType::Video), Some(SessionMediaType::Video)],
            )
        };
        for client in clients {
            let selected = preferred_source(
                [
                    source(client, true, Some(1), Some(3)),
                    source("VLC", false, Some(1), Some(3)),
                ]
                .into_iter()
                .filter(filter),
                None,
            )
            .unwrap();
            assert_eq!(selected.player, "VLC", "{client}");
            assert!(!selected.playing);
        }
        assert!(preferred_source(
            clients
                .into_iter()
                .map(|client| source(client, true, Some(1), Some(3)))
                .filter(filter),
            None
        )
        .is_none());
    }

    #[test]
    fn windows_sessions_require_video_evidence_and_usable_titles() {
        assert!(!windows_video_session(
            "",
            "Some Show - 03",
            [Some(SessionMediaType::Video), None]
        ));
        for title in ["", " \t\n", "\u{2003}"] {
            assert!(!windows_video_session(
                "VLC",
                title,
                [Some(SessionMediaType::Video), Some(SessionMediaType::Video)]
            ));
        }
        for title in ["Some Show - 03", "League of Legends"] {
            assert!(!windows_video_session("UnknownApp", title, [None, None]));
            assert!(windows_video_session(
                "CustomVideoPlayer",
                title,
                [Some(SessionMediaType::Video), None]
            ));
            assert!(windows_video_session(
                "CustomVideoPlayer",
                title,
                [None, Some(SessionMediaType::Video)]
            ));
        }
        assert!(windows_video_session(
            r"C:\Users\opera\Programs\CustomVideoPlayer.exe",
            "Some Show - 03",
            [Some(SessionMediaType::Video), None],
        ));
        for player in [
            "VLC media player",
            "mpv.net",
            "MPC-HC64.exe",
            "MPC-BE64.exe",
            "PotPlayerMini64.exe",
        ] {
            assert!(
                windows_video_session(player, "Unlisted Show - 03", [None, None]),
                "{player}"
            );
        }
    }

    #[test]
    fn windows_sessions_use_application_names_instead_of_parent_folders() {
        assert!(windows_video_session(
            r"C:\Users\RiotGames\AppData\mpv.net\mpvnet.exe",
            "Some Show - 03",
            [None, None],
        ));
        assert!(!windows_video_session(
            r"C:\Users\mpv\Games\UnknownGame.exe",
            "Some Show - 03",
            [None, None],
        ));
        for player in [
            r"C:\Users\mpv\Programs\msedge.exe",
            r"C:\Users\vlc\Programs\foobar2000.exe",
            r"C:\Riot Games\RiotClientServices.exe",
            "RiotGames.RiotClient!App",
        ] {
            assert!(!windows_video_session(
                player,
                "Some Show - 03",
                [Some(SessionMediaType::Video), None]
            ));
        }
    }

    #[test]
    fn windows_sessions_reject_music_images_and_conflicting_media_types() {
        for player in ["CustomVideoPlayer", "Microsoft.ZuneMusic"] {
            for types in [
                [Some(SessionMediaType::Music), None],
                [None, Some(SessionMediaType::Music)],
                [Some(SessionMediaType::Video), Some(SessionMediaType::Music)],
                [Some(SessionMediaType::Music), Some(SessionMediaType::Video)],
            ] {
                assert!(
                    !windows_video_session(player, "Some Show - 03", types),
                    "{player}: {types:?}"
                );
            }
        }
        for player in [
            "Firefox",
            "308046B0AF4A39CB",
            "msedge.exe",
            "Spotify",
            "foobar2000",
        ] {
            assert!(!windows_video_session(
                player,
                "Some Show - 03",
                [Some(SessionMediaType::Video), Some(SessionMediaType::Video)]
            ));
        }
        assert!(!windows_video_session(
            "VLC",
            "Some Show - 03.flac",
            [None, None]
        ));
        assert!(windows_video_session(
            "VLC",
            "Some Show - 03.mkv",
            [None, None]
        ));
    }

    #[test]
    fn windows_sessions_accept_vlc_plugin_music_metadata_but_not_images_or_audio_files() {
        for player in [
            "VLC",
            "vlc.exe",
            "VLC media player",
            "VideoLAN.VLC_paz6r1rewnh0a!App",
        ] {
            for types in [
                [None, Some(SessionMediaType::Music)],
                [Some(SessionMediaType::Music), None],
                [Some(SessionMediaType::Music), Some(SessionMediaType::Music)],
                [Some(SessionMediaType::Video), Some(SessionMediaType::Music)],
            ] {
                assert!(
                    windows_video_session(player, "Some Show - 03", types),
                    "{player}: {types:?}"
                );
                assert!(!windows_video_session(player, "Some Show - 03.flac", types));
            }
            assert!(!windows_video_session(
                player,
                "Some Show - 03",
                [Some(SessionMediaType::Other), None]
            ));
            assert!(!windows_video_session(
                player,
                "Some Show - 03",
                [Some(SessionMediaType::Music), Some(SessionMediaType::Other)]
            ));
        }
        assert!(!windows_video_session(
            "SomeVlcGame.exe",
            "Some Show - 03",
            [Some(SessionMediaType::Music), None]
        ));
    }

    #[test]
    fn windows_sessions_do_not_let_a_playing_launcher_displace_a_paused_video() {
        let mut riot = source("com.riotgames.RiotGames.RiotClient", true, None, None);
        riot.title = "Some Show - 03".into();
        riot.length_us = 10_000_000;
        let paused = source("VLC", false, Some(1), Some(3));
        let accepted = [riot, paused].into_iter().filter(|info| {
            windows_video_session(
                &info.player,
                &info.title,
                [Some(SessionMediaType::Video), Some(SessionMediaType::Video)],
            )
        });
        let selected = preferred_source(accepted, None).unwrap();
        assert_eq!(selected.player, "VLC");
        assert!(!selected.playing);
        assert!(preferred_source(
            [source(
                "com.riotgames.RiotGames.RiotClient",
                true,
                None,
                None
            )]
            .into_iter()
            .filter(|info| windows_video_session(
                &info.player,
                &info.title,
                [None, None]
            )),
            None
        )
        .is_none());
    }

    #[test]
    fn recognized_playing_sources_outrank_unrelated_media_sessions() {
        let selected = preferred_source(
            [
                source("vlc", true, None, None),
                source("mpv-ipc", true, Some(1), Some(3)),
                source("other", true, None, None),
            ],
            None,
        )
        .unwrap();
        assert_eq!(selected.player, "mpv-ipc");
        let selected = preferred_source(
            [
                source("matched-paused", false, Some(1), Some(3)),
                source("playing", true, None, None),
            ],
            None,
        )
        .unwrap();
        assert_eq!(selected.player, "playing");
        let selected = preferred_source(
            [
                source("unknown-episode", true, Some(1), None),
                source("known-episode", true, Some(1), Some(3)),
                source("same-rank", true, Some(2), Some(4)),
            ],
            None,
        )
        .unwrap();
        assert_eq!(selected.player, "known-episode");
    }

    #[test]
    fn watch_history_accepts_local_video_paths_but_not_stream_urls_or_titles() {
        let file = std::env::temp_dir().join("kurisu history episode 03.mkv");
        let url = reqwest::Url::from_file_path(&file).unwrap();
        assert_eq!(video_path(url.as_str()), Some(file.clone()));
        assert_eq!(video_path(file.to_str().unwrap()), Some(file));
        for source in [
            "https://example.org/episode.mkv",
            "Some Show - 03",
            "relative.mkv",
            "file:///tmp/song.flac",
        ] {
            assert_eq!(video_path(source), None, "{source}");
        }
    }

    #[test]
    fn a_local_path_breaks_equal_player_ties_for_watch_history() {
        let session = source("media-session", true, Some(1), Some(3));
        let mut mpv = source("mpv-ipc", true, Some(1), Some(3));
        mpv.location = std::env::temp_dir()
            .join("episode.mkv")
            .to_str()
            .unwrap()
            .into();
        assert_eq!(
            preferred_source([session, mpv], None).unwrap().player,
            "mpv-ipc"
        );
    }

    #[test]
    fn timed_mpv_eof_outranks_a_paused_session_for_the_same_file() {
        let file = std::env::temp_dir().join("episode.mkv");
        let mut paused = source("media-session", false, Some(1), Some(3));
        paused.location = reqwest::Url::from_file_path(&file).unwrap().into();
        paused.length_us = 100_000_000;
        paused.position_us = 78_000_000;
        let mut eof = paused.clone();
        eof.player = "mpv-ipc".into();
        eof.location = file.to_str().unwrap().into();
        eof.position_us = 99_000_000;
        eof.eof_reached = true;
        let selected = preferred_source([paused.clone(), eof.clone()], None).unwrap();
        assert!(selected.eof_reached);
        let mut other = paused.clone();
        other.location = file.with_file_name("other.mkv").to_str().unwrap().into();
        let selected = preferred_source([other, eof.clone()], None).unwrap();
        assert!(!selected.eof_reached);
        paused.playing = true;
        assert!(preferred_source([paused, eof], None).unwrap().playing);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn paired_mpv_sources_use_the_ipc_alias_binding() {
        use std::os::unix::fs::symlink;

        let folder = BindingFolder::new("paired-mpv");
        let route = folder.0.join("route");
        let storage = folder.0.join("storage");
        std::fs::create_dir(&route).unwrap();
        std::fs::create_dir(&storage).unwrap();
        let target = storage.join("Episode 03.mkv");
        let alias = route.join("Episode 03.mkv");
        std::fs::write(&target, []).unwrap();
        symlink(&target, &alias).unwrap();

        let db = playback_binding_db();
        library::bind_path(&db, route.to_str().unwrap(), 1, 0).unwrap();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        for media_id in [1, 2] {
            library::bind_path(&db, storage.to_str().unwrap(), media_id, 1).unwrap();
            let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
            let mut session = source("mpv", true, None, None);
            session.location = reqwest::Url::from_file_path(&target).unwrap().into();
            session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
            session.process_id = Some(8);
            let (matched, binding) = matches
                .match_playing("", &session.location)
                .unwrap()
                .unwrap();
            session.media_id = Some(matched.media_id);
            session.episode = playing_episode(matched, "", &basename(&session.location), binding);
            assert_eq!(
                (session.media_id, session.episode),
                (Some(media_id), Some(4))
            );

            let ipc = mpv_snapshot_info(
                &matches,
                &mpvipc::MpvSnapshot {
                    endpoint: Some("fixture-socket".into()),
                    process_id: Some(8),
                    playlist_entry_id: Some(1),
                    playing: true,
                    eof_reached: false,
                    path: alias.to_str().unwrap().into(),
                    media_title: String::new(),
                    filename: "Episode 03.mkv".into(),
                    duration_us: 100_000_000,
                    position_us: 90_000_000,
                    rate: None,
                },
            );
            let selected =
                preferred_linux_source(vec![session], vec![ipc], &matches, None).unwrap();
            assert_eq!((selected.media_id, selected.episode), (Some(1), Some(3)));
            assert_eq!(selected.location, alias.to_str().unwrap());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unmatched_ipc_keeps_paired_mpris_recognition_and_eof() {
        let db = playback_binding_db();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
        let mut session = source("mpv", true, Some(1), Some(3));
        session.title = "Some Show - 03".into();
        session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
        session.player_track_id = Some("/fixture/3".into());
        session.process_id = Some(8);
        let mut ipc = source("mpv", true, None, None);
        ipc.location = "/fixture/episode03.mkv".into();
        ipc.process_id = Some(8);
        ipc.mpv_endpoint = Some("fixture-socket".into());
        ipc.mpv_entry_id = Some(1);
        ipc.length_us = 100_000_000;
        ipc.position_us = 99_000_000;

        for location in ["", "file:///fixture/episode03.mkv"] {
            session.location = location.into();
            for eof in [false, true] {
                ipc.eof_reached = eof;
                ipc.playing = !eof;
                let selected = preferred_linux_source(
                    vec![session.clone()],
                    vec![ipc.clone()],
                    &matches,
                    None,
                )
                .unwrap();
                assert_eq!((selected.media_id, selected.episode), (Some(1), Some(3)));
                assert_eq!(selected.title, session.title);
                assert_eq!(selected.player_track_id, session.player_track_id);
                assert_eq!(selected.location, ipc.location);
                assert_eq!(selected.position_us, ipc.position_us);
                assert_eq!((selected.playing, selected.eof_reached), (!eof, eof));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ipc_eof_suppresses_only_the_matching_mpris_sample() {
        let db = playback_binding_db();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
        let file = std::env::temp_dir().join("episode.mkv");
        let mut session = source("mpv", true, Some(1), Some(3));
        session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
        session.process_id = Some(8);
        session.location = reqwest::Url::from_file_path(&file).unwrap().into();
        let mut eof = source("mpv", false, Some(1), Some(3));
        eof.mpv_endpoint = Some("fixture-socket".into());
        eof.process_id = Some(8);
        eof.location = file.to_str().unwrap().into();
        eof.eof_reached = true;
        let selected =
            preferred_linux_source(vec![session.clone()], vec![eof.clone()], &matches, None)
                .unwrap();
        assert!(selected.eof_reached && !selected.playing);

        let mut no_location = session.clone();
        no_location.location.clear();
        let selected =
            preferred_linux_source(vec![no_location], vec![eof.clone()], &matches, None).unwrap();
        assert!(selected.eof_reached && !selected.playing);

        for (pid, location) in [
            (Some(9), session.location.clone()),
            (None, session.location.clone()),
            (Some(8), "file:///other.mkv".into()),
            (Some(9), String::new()),
        ] {
            let other = TickInfo {
                process_id: pid,
                location,
                ..session.clone()
            };
            let selected = preferred_linux_source(
                vec![session.clone(), other],
                vec![eof.clone()],
                &matches,
                None,
            )
            .unwrap();
            assert!(selected.playing && !selected.eof_reached);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mpv_reload_resets_watch_time_even_when_mpris_reuses_its_track_id() {
        let db = playback_binding_db();
        let matchers = Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let matches = PlaybackMatches::new(&db, &matchers, &mut cache);
        for location in ["file:///fixture/episode03.mkv", "http://localhost/stream"] {
            let mut mpris = source("mpv", true, Some(1), Some(3));
            mpris.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
            mpris.player_track_id = Some("/mpv/mpris/Track/0".into());
            mpris.process_id = Some(8);
            mpris.location = location.into();
            let mut mpv = mpris.clone();
            mpv.player_id = None;
            mpv.player_track_id = None;
            mpv.mpv_endpoint = Some("fixture-socket".into());
            mpv.mpv_entry_id = Some(1);

            let key =
                preferred_linux_source(vec![mpris.clone()], vec![mpv.clone()], &matches, None)
                    .unwrap()
                    .key(None);
            assert_eq!(key.track_id, mpris.player_track_id);
            assert_eq!(key.mpv_entry_id, Some(1));
            let mut during_ipc_loss = mpris.key(None);
            assert!(key.continues_with(&mut during_ipc_loss));
            assert!(during_ipc_loss.continues_with(&mut mpv.key(None)));

            mpv.mpv_entry_id = Some(2);
            let next = preferred_linux_source(vec![mpris], vec![mpv], &matches, None).unwrap();
            assert_eq!(next.player_track_id, key.track_id);
            assert!(!during_ipc_loss.continues_with(&mut next.key(None)));
        }
    }

    #[test]
    fn an_eligible_mpv_eof_gets_one_tick_before_a_parallel_player_takes_over() {
        let mut playing = source("mpv", true, Some(1), Some(3));
        playing.location = "https://example.invalid/episode03.mkv".into();
        playing.mpv_endpoint = Some("fixture-socket".into());
        playing.mpv_entry_id = Some(1);
        let key = playing.key(None);
        let mut eof = playing;
        eof.playing = false;
        eof.eof_reached = true;
        eof.length_us = 100_000_000;
        eof.position_us = 99_000_000;
        let parallel = source("VLC", true, None, None);

        for (previous_seconds, expected_eof) in [(None, false), (Some(24), false), (Some(25), true)]
        {
            let previous = previous_seconds.map(|seconds| (&key, Duration::from_secs(seconds)));
            let chosen = preferred_source([parallel.clone(), eof.clone()], previous).unwrap();
            assert_eq!(chosen.eof_reached, expected_eof);
        }
        eof.mpv_entry_id = Some(2);
        let previous = Some((&key, Duration::from_secs(25)));
        assert!(preferred_source([parallel, eof], previous).unwrap().playing);
    }

    #[test]
    fn switching_file_url_and_ipc_sources_preserves_watch_time() {
        let file = std::env::temp_dir().join("kurisu episode 03.mkv");
        let mut session = source("mpv", true, Some(1), Some(3));
        session.location = reqwest::Url::from_file_path(&file).unwrap().to_string();
        session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
        session.process_id = Some(8);
        let mut ipc = source("mpv-ipc", true, Some(1), Some(3));
        ipc.location = file.to_str().unwrap().into();
        ipc.mpv_endpoint = Some("fixture-socket".into());
        ipc.process_id = session.process_id;
        let account = Some("account-token".into());
        let key = session.key(account.clone());
        assert!(key.continues_with(&mut ipc.key(account.clone())));
        assert!(ipc
            .key(account.clone())
            .continues_with(&mut session.key(account.clone())));
        assert!(!key.continues_with(&mut ipc.key(Some("other-account".into()))));
        ipc.episode = Some(4);
        assert!(!key.continues_with(&mut ipc.key(account.clone())));
        ipc.episode = Some(3);
        ipc.location = std::env::temp_dir()
            .join("another release 03.mkv")
            .to_str()
            .unwrap()
            .into();
        assert!(!key.continues_with(&mut ipc.key(account)));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_key_follows_the_canonical_mapping_at_each_sample() {
        use std::os::unix::fs::symlink;

        let folder = BindingFolder::new("file-key");
        let watched = folder.0.join("watched.mkv");
        let replacement = folder.0.join("replacement.mkv");
        let alias = folder.0.join("Episode 03.mkv");
        std::fs::write(&watched, []).unwrap();
        std::fs::write(&replacement, []).unwrap();
        symlink(&watched, &alias).unwrap();

        let mut session = source("vlc", true, Some(1), Some(3));
        session.location = reqwest::Url::from_file_path(&alias).unwrap().into();
        let key = session.key(None);
        let mut ipc = source("mpv", true, Some(1), Some(3));
        ipc.location = watched.to_str().unwrap().into();
        assert!(key == ipc.key(None));

        std::fs::remove_file(&alias).unwrap();
        symlink(&replacement, &alias).unwrap();
        assert!(key == ipc.key(None));
        assert!(key != session.key(None));
    }

    #[cfg(unix)]
    #[test]
    fn file_history_rejects_a_replacement_at_the_sampled_canonical_path() {
        use std::os::unix::fs::symlink;

        let folder = BindingFolder::new("history-replaced-file");
        let original = folder.0.join("original.mkv");
        let alias = folder.0.join("episode03.mkv");
        std::fs::write(&original, []).unwrap();
        symlink(&original, &alias).unwrap();
        let mut sample = source("mpv", true, Some(1), Some(3));
        sample.location = alias.to_str().unwrap().into();
        let before = sample.key(None);
        let TrackSource::File(file) = &before.source else {
            panic!()
        };
        assert_eq!(file.history_path(), alias.to_str());

        std::fs::rename(&original, folder.0.join("moved.mkv")).unwrap();
        std::fs::write(&original, []).unwrap();
        assert!(file.history_path().is_none());
        assert!(!before.continues_with(&mut sample.key(None)));
    }

    #[cfg(unix)]
    #[test]
    fn file_history_keeps_a_utf8_alias_when_the_next_source_reports_the_target() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let folder = BindingFolder::new("history-source-alias");
        let target = folder
            .0
            .join(std::ffi::OsStr::from_bytes(b"video-\xff.mkv"));
        let alias = folder.0.join("episode03.mkv");
        std::fs::write(&target, []).unwrap();
        symlink(&target, &alias).unwrap();
        let mut sample = source("mpv", true, Some(1), Some(3));
        sample.location = alias.to_str().unwrap().into();
        let before = sample.key(None);
        sample.location = reqwest::Url::from_file_path(target).unwrap().into();
        let mut after = sample.key(None);
        assert!(before.continues_with(&mut after));
        let TrackSource::File(file) = &after.source else {
            panic!()
        };
        assert_eq!(file.history_path(), alias.to_str());
    }

    #[test]
    fn a_stream_key_keeps_known_track_ids_when_metadata_is_incomplete() {
        let mut info = source("vlc", true, Some(1), Some(3));
        info.player_id = Some("org.mpris.MediaPlayer2.vlc :1.8".into());
        info.location = "https://example.invalid/shared.m3u8".into();
        let initial = info.key(None);
        info.player_track_id = Some("/fixture/1".into());
        let mut enriched = info.key(None);
        assert!(initial.continues_with(&mut enriched));

        info.player_track_id = None;
        let mut incomplete = info.key(None);
        assert!(enriched.continues_with(&mut incomplete));
        assert!(incomplete == enriched);

        info.player_track_id = Some("/fixture/2".into());
        assert!(!incomplete.continues_with(&mut info.key(None)));
        info.player_track_id = None;
        info.player_id = Some("org.mpris.MediaPlayer2.vlc :1.9".into());
        assert!(!incomplete.continues_with(&mut info.key(None)));
    }

    #[test]
    fn mpv_stream_handoffs_require_a_shared_process_and_keep_endpoint_identity() {
        let mut session = source("mpv", true, Some(1), Some(3));
        session.location = "https://example.invalid/episode.m3u8".into();
        session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
        session.player_track_id = Some("/fixture/1".into());
        session.process_id = Some(8);
        let mut ipc = session.clone();
        ipc.player_id = None;
        ipc.player_track_id = None;
        ipc.mpv_endpoint = Some("fixture-endpoint-1".into());
        let mut lost_pid = session.clone();
        lost_pid.process_id = None;
        let mut same_session = lost_pid.key(None);
        assert!(session.key(None).continues_with(&mut same_session));
        assert!(same_session.continues_with(&mut ipc.key(None)));

        let mut handoff = ipc.key(None);
        assert!(session.key(None).continues_with(&mut handoff));
        assert_eq!(handoff.track_id, session.player_track_id);
        assert!(handoff.continues_with(&mut ipc.key(None)));
        assert!(ipc.key(None).continues_with(&mut session.key(None)));
        assert!(handoff.continues_with(&mut session.key(None)));

        session.player_track_id = Some("/fixture/2".into());
        assert!(!handoff.continues_with(&mut session.key(None)));
        ipc.mpv_endpoint = Some("fixture-endpoint-2".into());
        assert!(!handoff.continues_with(&mut ipc.key(None)));
        for pid in [None, Some(9)] {
            ipc.process_id = pid;
            assert!(!session.key(None).continues_with(&mut ipc.key(None)));
        }
    }

    #[test]
    fn a_title_only_session_keeps_watch_time_when_the_track_id_appears() {
        let mut info = source("vlc", true, Some(1), Some(3));
        let initial = info.key(None);
        info.player_track_id = Some("/fixture/1".into());
        let mut enriched = info.key(None);
        assert!(initial.continues_with(&mut enriched));

        info.player_track_id = None;
        let mut incomplete = info.key(None);
        assert!(enriched.continues_with(&mut incomplete));
        info.player_track_id = Some("/fixture/2".into());
        assert!(!incomplete.continues_with(&mut info.key(None)));
    }

    #[test]
    fn two_mpv_endpoints_do_not_share_watch_time_for_the_same_file() {
        let mut info = source("mpv", true, Some(1), Some(3));
        let file = std::env::temp_dir().join("episode.mkv");
        info.location = file.to_str().unwrap().into();
        info.mpv_endpoint = Some("fixture-endpoint-1".into());
        info.process_id = Some(8);
        let first = info.key(None);
        let mut session = source("mpv", true, Some(1), Some(3));
        session.location = reqwest::Url::from_file_path(&file).unwrap().into();
        session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
        session.process_id = info.process_id;
        let mut handoff = session.key(None);
        assert!(first.continues_with(&mut handoff));

        info.process_id = Some(9);
        assert!(!handoff.continues_with(&mut info.key(None)));
        info.mpv_endpoint = Some("fixture-endpoint-2".into());
        assert!(!first.continues_with(&mut info.key(None)));
        assert!(!handoff.continues_with(&mut info.key(None)));
    }

    #[tokio::test]
    async fn switching_title_only_players_restarts_watch_time_before_auto_progress() {
        use crate::{anilist, Db, ListEntry, User};

        let (mut api, _requests) = anilist::mock_api(vec![]).await;
        api.record_viewer(7);
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.replace_account(
            "test-session",
            &User {
                id: 7,
                ..Default::default()
            },
        )
        .unwrap();
        db.upsert_entry(&ListEntry {
            id: Some(22),
            media_id: 1,
            status: "CURRENT".into(),
            progress: 3,
            ..Default::default()
        })
        .unwrap();
        db.set_setting("tracking_mode", "auto").unwrap();
        let core = Core::from_db(
            db,
            std::env::temp_dir().join("kurisu-playback-source-fixture"),
            tokio::runtime::Handle::current(),
            Arc::new(NoPlatform),
        );
        *core.state().anilist.lock() = api;
        let mut info = source("VLC", true, Some(1), Some(4));
        info.length_us = 100_000_000;
        info.position_us = 70_000_000;
        let work = PlaybackWork::default();
        let mut active = None;
        let mut recognition = RecognitionCache {
            probe_result: Some(Some(info.clone())),
            ..Default::default()
        };
        tick(&core, &work, &mut active, &mut recognition)
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(60);
        info.player = "MPV".into();
        info.position_us = 95_000_000;
        recognition.probe_result = Some(Some(info));
        tick(&core, &work, &mut active, &mut recognition)
            .await
            .unwrap();
        let track = active.unwrap();
        assert!(
            track.push.is_none(),
            "the new player inherited automatic progress eligibility"
        );
        assert_eq!(track.accumulated, Duration::ZERO);
        assert_eq!(core.state().db.get_entry(1).unwrap().unwrap().progress, 3);
    }

    #[test]
    fn usable_timing_breaks_recognized_player_ties_for_tracking() {
        let file = std::env::temp_dir().join("episode.mkv");
        let mut session = source("media-session", true, Some(1), Some(3));
        session.location = reqwest::Url::from_file_path(&file).unwrap().to_string();
        let mut mpv = source("mpv-ipc", true, Some(1), Some(3));
        mpv.location = file.to_str().unwrap().into();
        mpv.length_us = 1_200_000_000;
        mpv.position_us = 1_080_000_000;
        let selected = preferred_source([session, mpv], None).unwrap();
        let gate = AutoGate {
            length_us: selected.length_us,
            position_us: selected.position_us,
            ..watched()
        };
        assert!(
            gate.should_push(),
            "selected {} with no usable timing",
            selected.player
        );
        assert_eq!(selected.player, "mpv-ipc");
    }

    #[test]
    fn timing_does_not_override_playback_or_recognition_priority() {
        for playing in [true, false] {
            let mut timed = source("timed", playing, None, None);
            timed.length_us = 1_200_000_000;
            timed.position_us = 1_080_000_000;
            let recognized = source("recognized", true, Some(1), Some(3));
            assert_eq!(
                preferred_source([timed, recognized], None).unwrap().player,
                "recognized"
            );
        }
        let mut paused = source("paused", false, Some(1), Some(3));
        paused.length_us = 1_200_000_000;
        paused.position_us = 1_080_000_000;
        let playing = source("playing", true, Some(1), Some(3));
        assert_eq!(
            preferred_source([paused, playing], None).unwrap().player,
            "playing"
        );
        let mut invalid = source("invalid-position", true, Some(1), Some(3));
        invalid.length_us = 1_200_000_000;
        invalid.position_us = -1;
        let mut valid = source("valid", true, Some(1), Some(3));
        valid.length_us = 1_200_000_000;
        assert_eq!(
            preferred_source([invalid, valid], None).unwrap().player,
            "valid"
        );
    }

    #[test]
    fn watched_history_can_record_existing_progress_without_another_remote_update() {
        let already_recorded = AutoGate {
            episode: 4,
            progress: 4,
            ..watched()
        };
        assert!(already_recorded.watched_enough());
        assert!(!already_recorded.should_push());
        let just_resumed = AutoGate {
            accumulated: Duration::from_secs(5),
            ..already_recorded
        };
        assert!(!just_resumed.watched_enough());
    }

    fn watched() -> AutoGate {
        AutoGate {
            incremented: false,
            was_playing_before: true,
            eof_after_playing: false,
            accumulated: Duration::from_secs(600),
            fail_count: 0,
            retry_due: true,
            length_us: 24 * 60 * 1_000_000,
            position_us: 24 * 60 * 1_000_000 * 9 / 10,
            auto_percent: 80,
            episode: 5,
            progress: 4,
        }
    }

    #[test]
    fn stream_episodes_and_sessions_reset_tracking_state() {
        let mut info = TickInfo {
            playing: true,
            eof_reached: false,
            player: "mpv".into(),
            player_id: None,
            player_track_id: None,
            mpv_endpoint: None,
            process_id: None,
            mpv_entry_id: None,
            location: "https://example.org/stream.m3u8".into(),
            title: "Some Show - 05".into(),
            length_us: 1_440_000_000,
            position_us: 0,
            rate: None,
            recognition_conflict: false,
            media_id: Some(1),
            matched_title: Some("Some Show".into()),
            episode: Some(5),
        };
        let first = info.key(Some("first-session".into()));
        assert!(first == info.key(Some("first-session".into())));
        info.episode = Some(6);
        assert!(first != info.key(Some("first-session".into())));
        info.episode = Some(5);
        assert!(first != info.key(Some("second-session".into())));
        info.media_id = Some(2);
        assert!(first != info.key(Some("first-session".into())));
    }

    #[test]
    fn auto_push_fires_for_a_genuinely_watched_episode() {
        assert!(watched().should_push());
    }

    #[test]
    fn confirmed_final_frame_counts_as_complete_after_earning_minimum_watch_time() {
        let mut gate = AutoGate {
            length_us: 3_000_000,
            position_us: 2_960_000,
            accumulated: Duration::from_millis(750),
            auto_percent: 100,
            ..watched()
        };
        assert!(!gate.should_push());
        gate.eof_after_playing = true;
        assert!(gate.should_push());
        gate.accumulated = Duration::from_millis(749);
        assert!(!gate.should_push());
        gate.accumulated = Duration::from_millis(750);
        gate.length_us = 0;
        assert!(!gate.should_push());
    }

    #[test]
    fn seeking_to_the_credits_does_not_push() {
        let g = AutoGate {
            accumulated: Duration::from_secs(5),
            ..watched()
        };
        assert!(!g.should_push());
        let g = AutoGate {
            was_playing_before: false,
            accumulated: Duration::ZERO,
            ..watched()
        };
        assert!(!g.should_push());
    }

    #[test]
    fn resume_on_open_does_not_complete_a_show() {
        let g = AutoGate {
            was_playing_before: false,
            accumulated: Duration::ZERO,
            position_us: 24 * 60 * 1_000_000 * 97 / 100,
            episode: 24,
            progress: 3,
            ..watched()
        };
        assert!(!g.should_push());
    }

    #[test]
    fn short_specials_still_track() {
        let len = 4 * 60 * 1_000_000_i64;
        let g = AutoGate {
            length_us: len,
            position_us: len * 9 / 10,
            accumulated: Duration::from_secs(65),
            ..watched()
        };
        assert!(g.should_push());
        assert_eq!(min_watch_time(len), Duration::from_secs(60));
        assert_eq!(min_watch_time(2 * 60 * 1_000_000), Duration::from_secs(30));
        assert_eq!(min_watch_time(0), Duration::from_secs(60));
    }

    #[test]
    fn below_threshold_or_already_done_does_not_push() {
        let g = AutoGate {
            position_us: 24 * 60 * 1_000_000 / 2,
            ..watched()
        };
        assert!(!g.should_push(), "50% is under the 80% threshold");
        let g = AutoGate {
            incremented: true,
            ..watched()
        };
        assert!(!g.should_push(), "already pushed for this track");
        let g = AutoGate {
            episode: 4,
            progress: 4,
            ..watched()
        };
        assert!(
            !g.should_push(),
            "never rewinds or rewrites the same episode"
        );
        let g = AutoGate {
            episode: 2,
            progress: 9,
            ..watched()
        };
        assert!(
            !g.should_push(),
            "rewatching an earlier episode must not rewind"
        );
    }

    #[test]
    fn a_player_with_no_duration_never_auto_pushes() {
        let g = AutoGate {
            length_us: 0,
            position_us: 0,
            ..watched()
        };
        assert_eq!(g.pct(), 0.0);
        assert!(!g.should_push());
    }

    #[test]
    fn failed_pushes_back_off_and_then_give_up() {
        let g = AutoGate {
            fail_count: 1,
            retry_due: false,
            ..watched()
        };
        assert!(!g.should_push());
        let g = AutoGate {
            fail_count: 1,
            retry_due: true,
            ..watched()
        };
        assert!(g.should_push());
        let g = AutoGate {
            fail_count: MAX_AUTO_PUSH_FAILURES,
            retry_due: true,
            ..watched()
        };
        assert!(!g.should_push());
        assert!(auto_push_backoff(1) < auto_push_backoff(2));
        assert!(auto_push_backoff(2) < auto_push_backoff(3));
    }

    #[test]
    fn browsers_are_excluded_but_known_players_are_not() {
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.firefox.instance_1 Firefox"
        ));
        assert!(is_browser_str("308046B0AF4A39CB"), "opaque Firefox AUMID");
        assert!(is_browser_str("Chromium"));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.plasma.browser.integration Plasma Browser Integration"
        ));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.kdeconnect.pixel_7 KDE Connect"
        ));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.playerctld playerctld"
        ));
        assert!(!is_browser_str("org.mpris.MediaPlayer2.mpv mpv"));
        assert!(!is_browser_str("io.github.celluloid_player.Celluloid"));
        assert!(!is_browser_str("VLC media player"));
        assert!(!is_browser_str(
            r"C:\Users\opera\AppData\mpv.net\mpvnet.exe"
        ));
    }

    #[test]
    fn spotify_never_drives_the_banner_or_tracking() {
        assert!(is_browser_str("org.mpris.MediaPlayer2.spotify Spotify"));
        assert!(is_browser_str("SpotifyAB.SpotifyMusic-hz89res2p8targ!App"));
        assert!(is_browser_str("org.mpris.MediaPlayer2.spotifyd spotifyd"));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.spotify-qt spotify-qt"
        ));
    }

    #[test]
    fn local_music_players_are_excluded() {
        assert!(is_browser_str("org.mpris.MediaPlayer2.amberol Amberol"));
        assert!(is_browser_str("org.mpris.MediaPlayer2.lollypop Lollypop"));
        assert!(is_browser_str("org.mpris.MediaPlayer2.rhythmbox Rhythmbox"));
        assert!(is_browser_str("org.mpris.MediaPlayer2.elisa Elisa"));
        assert!(is_browser_str("org.mpris.MediaPlayer2.audacious Audacious"));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.clementine Clementine"
        ));
        assert!(is_browser_str(
            "org.mpris.MediaPlayer2.strawberry Strawberry"
        ));
        assert!(is_browser_str("org.mpris.MediaPlayer2.mpd mpd"));
        assert!(is_browser_str("foobar2000"));
        assert!(!is_browser_str("org.mpris.MediaPlayer2.vlc VLC"));
        assert!(!is_browser_str("org.mpris.MediaPlayer2.mpv mpv"));
    }

    #[test]
    fn audio_urls_never_match() {
        assert!(is_audio_url("file:///music/Sousou no Frieren - 05.flac"));
        assert!(is_audio_url("file:///music/ost.MP3"));
        assert!(is_audio_url("http://127.0.0.1:8000/stream.opus"));
        assert!(is_audio_url("https://example.com/track.MP3?token=abc#part"));
        assert!(is_audio_url("file:///music/track%2Emp3"));
        assert!(is_audio_url(r"C:\Music\track.FLAC"));
        assert!(!is_audio_url("file:///anime/[Group] Show - 05 [1080p].mkv"));
        assert!(!is_audio_url("https://example.com/show.mkv?name=track.mp3"));
        assert!(!is_audio_url("https://example.com/stream"));
        assert!(!is_audio_url("file:///anime/Show.mp3.mkv"));
        assert!(is_audio_url("file:///music/Show.mkv.mp3"));
        assert!(!is_audio_url("file:///anime/movie.2024"));
    }

    #[test]
    fn audio_only_containers_cannot_supply_recognizable_episode_titles() {
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let mut cache = RecognitionCache::default();
        let title = "Some Show - 03";
        let folder = std::env::temp_dir().join(format!("kurisu-audio-only-{}", std::process::id()));
        library::bind_path(&db, folder.to_str().unwrap(), 1, -12).unwrap();
        let snapshot = |path: String, filename: String| mpvipc::MpvSnapshot {
            endpoint: None,
            process_id: None,
            playlist_entry_id: None,
            playing: true,
            eof_reached: false,
            path,
            filename,
            media_title: title.into(),
            duration_us: 1_200_000_000,
            position_us: 1_100_000_000,
            rate: None,
        };
        let video = snapshot(
            reqwest::Url::from_file_path(folder.join("ep13.mkv"))
                .unwrap()
                .into(),
            "ep13.mkv".into(),
        );
        let recognized =
            mpv_snapshot_info(&PlaybackMatches::new(&db, &matchers, &mut cache), &video);
        assert_eq!(recognized.media_id, Some(1));
        assert_eq!(recognized.matched_title.as_deref(), Some("Some Show"));
        assert_eq!(recognized.episode, Some(1));
        for extension in [
            "mka", "m4b", "aif", "aifc", "ape", "wv", "wvp", "tta", "oga",
        ] {
            let url: String =
                reqwest::Url::from_file_path(folder.join(format!("ep13.{extension}")))
                    .unwrap()
                    .into();
            let https = format!(
                "https://example.com/Some%20Show%20-%2003.{}?token=1#part",
                extension.to_ascii_uppercase()
            );
            for (path, filename) in [
                (url.clone(), "video.mkv".into()),
                (https, "video.mkv".into()),
                (
                    "https://example.com/stream".into(),
                    format!("ep13.{extension}"),
                ),
            ] {
                let info = mpv_snapshot_info(
                    &PlaybackMatches::new(&db, &matchers, &mut cache),
                    &snapshot(path.clone(), filename),
                );
                assert!(info.playing);
                assert_eq!(info.title, title);
                assert_eq!(info.length_us, 1_200_000_000);
                assert_eq!(info.position_us, 1_100_000_000);
                assert_eq!(info.media_id, None, "{path} reached episode recognition");
                assert_eq!(info.matched_title, None);
                assert_eq!(info.episode, None);
            }
            assert!(PlaybackMatches::new(&db, &matchers, &mut cache)
                .match_playing(title, &url)
                .unwrap()
                .is_none());
        }
        db.set_setting("library_bindings", "{invalid").unwrap();
        let unrecognized =
            mpv_snapshot_info(&PlaybackMatches::new(&db, &matchers, &mut cache), &video);
        assert_eq!(unrecognized.media_id, None);
        assert_eq!(unrecognized.episode, None);
    }
}
