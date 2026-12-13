use super::*;
use crate::{Db, ListEntry, Media, Platform, User};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_PROFILE: AtomicU64 = AtomicU64::new(0);

struct LocalPlatform;

impl Platform for LocalPlatform {
    fn open_url(&self, _: &str) -> Result<(), String> {
        panic!("unexpected external URL")
    }
    fn open_path(&self, _: &Path) -> Result<(), String> {
        panic!("unexpected external path")
    }
    fn reveal_path(&self, _: &Path) -> Result<(), String> {
        panic!("unexpected external reveal")
    }
}

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

struct Fixture {
    core: Core,
    profile: Profile,
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kurisu-config-{}-{seq}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap();
        let db = Db::open(&path.join("kurisu.db")).unwrap();
        db.replace_account(
            "test-session",
            &User {
                id: 7,
                name: "Fixture".into(),
                ..Default::default()
            },
        )
        .unwrap();
        db.upsert_media(&Media {
            id: 1,
            title_english: Some("Controlled series".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&ListEntry {
            id: Some(22),
            media_id: 1,
            status: "CURRENT".into(),
            progress: 1,
            ..Default::default()
        })
        .unwrap();
        let core = Core::from_db(
            db,
            path.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(LocalPlatform),
        );
        let fixture = Self {
            core,
            profile: Profile(path),
        };
        let state = fixture.core.state();
        let sample = fixture.sample();
        assert!(state.anilist.lock().has_token());
        let matched =
            crate::recognize::match_title(&state.matchers.lock(), &sample.title, &sample.location)
                .expect("fixture playback title must match")
                .media_id;
        assert_eq!(Some(matched), sample.media_id);
        fixture
    }

    fn sample(&self) -> TickInfo {
        TickInfo {
            playing: true,
            eof_reached: false,
            player: "controlled".into(),
            player_id: None,
            player_track_id: None,
            mpv_endpoint: None,
            process_id: None,
            mpv_entry_id: None,
            location: self
                .profile
                .0
                .join("episode02.mkv")
                .to_str()
                .unwrap()
                .into(),
            title: "Controlled series 02".into(),
            length_us: 100_000_000,
            position_us: 90_000_000,
            rate: None,
            recognition_conflict: false,
            media_id: Some(1),
            matched_title: Some("Controlled series".into()),
            episode: Some(2),
        }
    }

    fn fail_read(&self) -> String {
        self.core
            .state()
            .db
            .0
            .lock()
            .execute_batch("UPDATE settings SET value=X'00' WHERE key='tracking_prompt_seconds'")
            .unwrap();
        let error = self
            .core
            .state()
            .db
            .get_settings_batch(&["tracking_prompt_seconds"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("Invalid column type Blob"), "{error}");
        assert_eq!(
            self.core
                .state()
                .db
                .get_setting("tracking_discord")
                .unwrap()
                .as_deref(),
            Some("0")
        );
        error
    }

    fn repair_read(&self) {
        self.core
            .state()
            .db
            .set_setting("tracking_prompt_seconds", "91")
            .unwrap();
    }

    #[cfg(unix)]
    async fn tick(
        &self,
        work: &PlaybackWork,
        active: &mut Option<ActiveTrack>,
    ) -> anyhow::Result<()> {
        self.tick_sample(work, active, Some(self.sample())).await
    }

    async fn tick_sample(
        &self,
        work: &PlaybackWork,
        active: &mut Option<ActiveTrack>,
        sample: Option<TickInfo>,
    ) -> anyhow::Result<()> {
        let mut cache = RecognitionCache {
            probe_result: Some(sample),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            tick(&self.core, work, active, &mut cache),
        )
        .await
        .unwrap()
    }
}

fn original(mode: &str) -> TrackingConfig {
    TrackingConfig {
        mode: mode.into(),
        prompt_seconds: 91,
        auto_percent: 77,
        auto_ask: false,
        mpv_ipc_socket: "/controlled-only.sock".into(),
        discord_enabled: false,
    }
}

fn value(config: &TrackingConfig) -> Value {
    serde_json::to_value(config).unwrap()
}

async fn mock_progress_advance(f: &Fixture) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
    let remote = |progress| json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
    let (mut api, requests) = crate::anilist::mock_api(vec![
        (
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":remote(1)}}}),
        ),
        (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
    ])
    .await;
    api.record_viewer(7);
    *f.core.state().anilist.lock() = api;
    requests
}

fn assert_progress_requests(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    sent: bool,
) {
    if sent {
        let lookup = requests.try_recv().unwrap();
        assert_eq!(lookup["variables"]["mediaId"], 1);
        let write = requests.try_recv().unwrap();
        assert!(write["query"]
            .as_str()
            .unwrap()
            .contains("SaveMediaListEntry"));
        assert_eq!(write["variables"]["id"], 22);
        assert_eq!(write["variables"]["progress"], 2);
    }
    assert!(requests.try_recv().is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn paired_url_mpris_distinguishes_excluded_episodes_from_a_plain_title() {
    for (title, episode) in [
        ("Controlled series - NCOP 01", None),
        ("Controlled series - NCED 01", None),
        ("Controlled series - Special 01", None),
        ("Controlled series - Episode 01 and Episode 03", None),
        ("Controlled series", Some(2)),
    ] {
        check_paired_mpris_recognition(
            title,
            &[(
                "clip.mkv",
                "Controlled series - Episode 02",
                true,
                (Some(1), false),
                (Some(1), episode),
            )],
        )
        .await;
    }
}

#[cfg(target_os = "linux")]
type PairedSample<'a> = (
    &'a str,
    &'a str,
    bool,
    (Option<i64>, bool),
    (Option<i64>, Option<i64>),
);

#[cfg(target_os = "linux")]
async fn check_paired_mpris_recognition(mpris_title: &str, cases: &[PairedSample<'_>]) {
    for &(filename, ipc_title, session_has_url, ipc_match, expected) in cases {
        let f = Fixture::new();
        let state = f.core.state();
        state
            .db
            .upsert_media(&Media {
                id: 2,
                title_english: Some("Actual series".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(23),
                media_id: 2,
                progress: 1,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        let matchers = Arc::new(crate::recognize::build_matchers(&state.db));
        let path = f.profile.0.join(filename);
        std::fs::write(&path, []).unwrap();
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let mut requests = mock_progress_advance(&f).await;
        original("auto").save(&state.db).unwrap();

        let work = PlaybackWork::default();
        let mut active: Option<ActiveTrack> = None;
        let mut cache = RecognitionCache::default();
        for position in [60, 65, 70, 75, 80, 85, 90] {
            if let Some(track) = &mut active {
                track.last_tick = Instant::now() - TICK;
            }
            let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
            let mut session = f.sample();
            session.title = mpris_title.into();
            session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
            session.process_id = Some(8);
            session.location = if session_has_url {
                url.to_string()
            } else {
                String::new()
            };
            let matched = matches
                .match_playing(&session.title, &session.location)
                .ok()
                .flatten();
            session.media_id = matched.map(|(m, _)| m.media_id);
            session.matched_title = matched.map(|(m, _)| m.display.clone());
            session.episode = matched.and_then(|(m, binding)| {
                playing_episode(m, &session.title, &basename(&session.location), binding)
            });
            let ipc = mpv_snapshot_info(
                &matches,
                &mpvipc::MpvSnapshot {
                    endpoint: Some("fixture-socket".into()),
                    process_id: Some(8),
                    playlist_entry_id: Some(1),
                    playing: true,
                    eof_reached: false,
                    path: path.to_str().unwrap().into(),
                    media_title: ipc_title.into(),
                    filename: filename.into(),
                    duration_us: 100_000_000,
                    position_us: position * 1_000_000,
                    rate: Some(1.0),
                },
            );
            assert_eq!((ipc.media_id, ipc.recognition_conflict), ipc_match);
            let selected =
                preferred_linux_source(vec![session], vec![ipc], &matches, None).unwrap();
            f.tick_sample(&work, &mut active, Some(selected))
                .await
                .unwrap();
        }
        let reconciled = !session_has_url && ipc_match == (None, false);
        assert_eq!(cache.recognitions, if reconciled { 3 } else { 2 });
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        let track = active.unwrap();
        let observed = (track.key.media_id, track.key.episode);
        let progress = state.db.get_entry(1).unwrap().unwrap().progress;
        let history = state.db.watch_history(7, 10, None).unwrap();
        assert_eq!(observed, expected, "{mpris_title}, {filename}");
        let track_progress = expected.1.is_some();
        assert_progress_requests(&mut requests, track_progress);
        assert_eq!(progress, if track_progress { 2 } else { 1 });
        assert_eq!(state.db.get_entry(2).unwrap().unwrap().progress, 1);
        assert_eq!(history.len(), usize::from(track_progress));
        if let Some(item) = history.first() {
            assert_eq!(
                (item.media_id, item.episode, item.path.as_str()),
                (1, 2, path.to_str().unwrap())
            );
        }
    }
}

#[tokio::test]
async fn tracking_load_defaults_and_legacy_contract_are_unchanged() {
    let f = Fixture::new();
    let db = &f.core.state().db;
    let defaults = value(&TrackingConfig::default());
    assert_eq!(
        value(&f.core.try_get_tracking_config().await.unwrap()),
        defaults
    );
    for (seconds, percent) in [("bad", "101"), ("0", "0"), ("-1", "invalid")] {
        db.set_settings(&[
            ("tracking_auto_ask", "0"),
            ("tracking_discord", "0"),
            ("tracking_prompt_seconds", seconds),
            ("tracking_auto_percent", percent),
        ])
        .unwrap();
        let expected = TrackingConfig {
            auto_ask: false,
            discord_enabled: false,
            ..TrackingConfig::default()
        };
        assert_eq!(
            value(&TrackingConfig::try_load(db).unwrap()),
            value(&expected)
        );
    }
    let saved = original("auto");
    saved.save(db).unwrap();
    assert_eq!(value(&f.core.get_tracking_config().await), value(&saved));
    f.fail_read();
    assert!(f.core.try_get_tracking_config().await.is_err());
    assert_eq!(value(&TrackingConfig::load(db)), defaults);
    assert_eq!(value(&f.core.get_tracking_config().await), defaults);
    f.repair_read();
    assert_eq!(
        value(&f.core.try_get_tracking_config().await.unwrap()),
        value(&saved)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn delayed_prompt_history_keeps_the_sampled_file_after_stop_and_retargeting() {
    for qualification in [
        WatchQualification::BeforeRequest,
        WatchQualification::DuringPreflight,
        WatchQualification::DuringMutation,
        WatchQualification::AfterSwitch,
        WatchQualification::Never,
    ] {
        assert_delayed_history(true, qualification).await;
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum WatchQualification {
    BeforeRequest,
    DuringPreflight,
    DuringMutation,
    AfterSwitch,
    Never,
}

#[cfg(unix)]
async fn assert_delayed_history(confirm_prompt: bool, qualification: WatchQualification) {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    let state = f.core.state();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let remote = |progress| json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
    let (mut api, mut requests) = crate::anilist::mock_api_gated(
        vec![
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":remote(1)}}}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
        ],
        Some(gate.clone()),
    )
    .await;
    api.record_viewer(7);
    *state.anilist.lock() = api;
    TrackingConfig {
        prompt_seconds: 1,
        ..original(if confirm_prompt { "prompt" } else { "auto" })
    }
    .save(&state.db)
    .unwrap();
    let alias = PathBuf::from(f.sample().location);
    let watched = f.profile.0.join("watched.mkv");
    let replacement = f.profile.0.join("replacement.mkv");
    std::fs::write(&watched, []).unwrap();
    std::fs::write(&replacement, []).unwrap();
    symlink(&watched, &alias).unwrap();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick(&work, &mut active).await.unwrap();
    active.as_mut().unwrap().accumulated =
        Duration::from_secs(if qualification == WatchQualification::BeforeRequest {
            60
        } else {
            2
        });
    f.tick(&work, &mut active).await.unwrap();
    let confirm = confirm_prompt.then(|| {
        let offer = state.retained_tracking_prompt().unwrap();
        let core = f.core.clone();
        tokio::spawn(async move { core.confirm_tracking_prompt(offer, 2).await })
    });
    let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first["variables"]["mediaId"], 1);
    if qualification == WatchQualification::DuringPreflight {
        active.as_mut().unwrap().accumulated = Duration::from_secs(60);
        f.tick(&work, &mut active).await.unwrap();
    }
    gate.add_permits(1);
    let second = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second["variables"]["progress"], 2);
    if qualification == WatchQualification::DuringMutation {
        active.as_mut().unwrap().accumulated = Duration::from_secs(60);
        f.tick(&work, &mut active).await.unwrap();
    }
    if qualification == WatchQualification::AfterSwitch {
        let mut other = f.sample();
        other.location = replacement.to_str().unwrap().into();
        f.tick_sample(&work, &mut active, Some(other.clone()))
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(60);
        f.tick_sample(&work, &mut active, Some(other))
            .await
            .unwrap();
        assert!(state.retained_tracking_prompt().is_some());
    }

    std::fs::remove_file(&alias).unwrap();
    symlink(&replacement, &alias).unwrap();
    f.tick_sample(&work, &mut active, None).await.unwrap();
    assert!(active.is_none());
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), work.join_retired(false))
        .await
        .unwrap();
    if let Some(confirm) = confirm {
        tokio::time::timeout(Duration::from_secs(5), confirm)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
    let history = state.db.watch_history(7, 10, None).unwrap();
    assert_eq!(
        history.len(),
        usize::from(matches!(
            qualification,
            WatchQualification::BeforeRequest
                | WatchQualification::DuringPreflight
                | WatchQualification::DuringMutation
        )),
        "{qualification:?}"
    );
    if let Some(entry) = history.first() {
        assert_eq!(Path::new(&entry.path), watched.canonicalize().unwrap());
    }
}

async fn check_automatic_progress_after_seek(
    withheld: impl IntoIterator<Item = (bool, Option<i64>)>,
    earned_seconds: u64,
    resumed: &[i64],
    already_watched: bool,
) {
    let f = Fixture::new();
    let state = f.core.state();
    let start_progress = if already_watched { 2 } else { 1 };
    if already_watched {
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        entry.progress = start_progress;
        state.db.upsert_entry(&entry).unwrap();
    }
    let mut requests = mock_progress_advance(&f).await;
    TrackingConfig {
        mode: "auto".into(),
        auto_percent: 80,
        ..TrackingConfig::default()
    }
    .save(&state.db)
    .unwrap();
    let work = PlaybackWork::default();
    let mut active: Option<ActiveTrack> = None;
    let mut sample = f.sample();
    std::fs::write(&sample.location, []).unwrap();
    for (playing, position) in withheld {
        if let Some(track) = &mut active {
            track.last_tick = Instant::now() - TICK;
        }
        sample.playing = playing;
        sample.length_us = if position.is_some() { 100_000_000 } else { 0 };
        sample.position_us = position.unwrap_or_default() * 1_000_000;
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
    assert_eq!(
        active.as_ref().unwrap().accumulated,
        Duration::from_secs(earned_seconds)
    );
    let progress = state.db.get_entry(1).unwrap().unwrap().progress;
    let history = state.db.watch_history(7, 10, None).unwrap();
    assert!(requests.try_recv().is_err());
    assert_eq!(progress, start_progress);
    assert!(history.is_empty());

    for &position in resumed {
        active.as_mut().unwrap().last_tick = Instant::now() - TICK;
        sample.playing = true;
        sample.position_us = position * 1_000_000;
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
    assert_progress_requests(&mut requests, !already_watched);
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
    let history = state.db.watch_history(7, 10, None).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        (
            history[0].media_id,
            history[0].episode,
            history[0].path.as_str()
        ),
        (1, 2, sample.location.as_str())
    );
}

#[tokio::test]
async fn stationary_playback_and_seeks_do_not_qualify_for_automatic_progress() {
    let positions = [90; 8].into_iter().chain([10, 90, 90]);
    check_automatic_progress_after_seek(
        positions.map(|pos| (true, Some(pos))),
        0,
        &[55, 60, 65, 70, 75, 80],
        false,
    )
    .await;
}

#[tokio::test]
async fn mpv_eof_finishes_after_pausing_near_end_and_rejects_stationary_eof_after_seek() {
    for (samples, expected_progress) in [
        (
            vec![
                (true, false, 95),
                (false, false, 96),
                (true, false, 97),
                (false, true, 100),
            ],
            2,
        ),
        (
            vec![
                (true, false, 30),
                (false, false, 30),
                (false, false, 100),
                (true, false, 100),
                (false, true, 100),
            ],
            1,
        ),
    ] {
        let f = Fixture::new();
        std::fs::write(f.sample().location, []).unwrap();
        let state = f.core.state();
        let remote = |progress| json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
        let (mut api, mut requests) = crate::anilist::mock_api(vec![
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":remote(1)}}}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
        ])
        .await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        TrackingConfig {
            auto_percent: 100,
            ..original("auto")
        }
        .save(&state.db)
        .unwrap();

        let work = PlaybackWork::default();
        let mut active: Option<ActiveTrack> = None;
        let mut sample = f.sample();
        sample.mpv_endpoint = Some("fixture-socket".into());
        for (index, (playing, eof_reached, position)) in samples.into_iter().enumerate() {
            if let Some(track) = &mut active {
                track.last_tick = Instant::now() - TICK;
            }
            sample.playing = playing;
            sample.eof_reached = eof_reached;
            sample.position_us = position * 1_000_000;
            f.tick_sample(&work, &mut active, Some(sample.clone()))
                .await
                .unwrap();
            if index == 0 {
                active.as_mut().unwrap().accumulated = Duration::from_secs(30);
            }
        }
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().progress,
            expected_progress
        );
        let advanced = expected_progress == 2;
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(advanced)
        );
        assert_eq!(
            std::iter::from_fn(|| requests.try_recv().ok()).count(),
            if advanced { 2 } else { 0 }
        );
    }
}
