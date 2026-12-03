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

fn tracking_events(events: &mut tokio::sync::broadcast::Receiver<crate::Event>) -> Vec<EventKind> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.kind)
        .filter(|kind| {
            matches!(
                kind,
                EventKind::TrackingAsk(_) | EventKind::TrackingPrompt(_)
            )
        })
        .collect()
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
async fn paired_mpris_keeps_ipc_conflicts_and_fills_in_missing_recognition() {
    check_paired_mpris_recognition(
        "Controlled series - 02",
        &[
            (
                "episode02.mkv",
                "",
                false,
                (None, false),
                (Some(1), Some(2)),
            ),
            (
                "Controlled series - 02.mkv",
                "Controlled series - 02",
                false,
                (Some(1), false),
                (Some(1), Some(2)),
            ),
            (
                "Actual series - 02.mkv",
                "Controlled series - 02",
                true,
                (None, true),
                (None, None),
            ),
            (
                "Actual series - 02.mkv",
                "Controlled series - 02",
                false,
                (None, true),
                (None, None),
            ),
        ],
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn title_only_mpris_reconciles_the_ipc_filename_episode() {
    check_paired_mpris_recognition(
        "Controlled series - Episode 02",
        &[
            ("Episode 01.mkv", "", false, (None, false), (Some(1), None)),
            (
                "Episode 02.mkv",
                "",
                false,
                (None, false),
                (Some(1), Some(2)),
            ),
        ],
    )
    .await;
    check_paired_mpris_recognition(
        "Controlled series",
        &[(
            "Episode 02.mkv",
            "",
            false,
            (None, false),
            (Some(1), Some(2)),
        )],
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn title_only_mpris_reconciles_the_ipc_filename_season() {
    check_paired_mpris_recognition(
        "Controlled series S01E02",
        &[
            ("S02E02.mkv", "", false, (None, false), (None, None)),
            ("S01E02.mkv", "", false, (None, false), (Some(1), Some(2))),
        ],
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn paired_url_mpris_reconciles_episodes_when_ipc_recognizes_the_series() {
    check_paired_mpris_recognition(
        "Controlled series - Episode 02",
        &[
            (
                "Controlled series.mkv",
                "Controlled series",
                true,
                (Some(1), false),
                (Some(1), Some(2)),
            ),
            (
                "clip.mkv",
                "Controlled series - Episode 01",
                true,
                (Some(1), false),
                (Some(1), None),
            ),
            (
                "clip.mkv",
                "Controlled series - NCOP 01",
                true,
                (Some(1), false),
                (Some(1), None),
            ),
        ],
    )
    .await;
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
#[tokio::test]
async fn url_mpris_reconciles_differently_named_ipc_aliases() {
    use std::os::unix::fs::symlink;

    for (mpris_title, target_name, alias_name, expected, expected_title) in [
        (
            "",
            "Controlled series - Episode 02.mkv",
            "Episode 01.mkv",
            (Some(1), None),
            "Episode 01.mkv",
        ),
        (
            "Controlled series - Episode 02",
            "Controlled series - Episode 02.mkv",
            "Episode 01.mkv",
            (Some(1), None),
            "Controlled series - Episode 02",
        ),
        (
            "Controlled series",
            "Controlled series - Episode 02.mkv",
            "Episode 01.mkv",
            (Some(1), None),
            "Controlled series",
        ),
        (
            "",
            "Controlled series - Episode 02.mkv",
            "NCOP 01.mkv",
            (Some(1), None),
            "NCOP 01.mkv",
        ),
        (
            "",
            "Controlled series S01E02.mkv",
            "S02E02.mkv",
            (None, None),
            "S02E02.mkv",
        ),
        (
            "Controlled series",
            "S01E02.mkv",
            "S02E02.mkv",
            (None, None),
            "S02E02.mkv",
        ),
        (
            "",
            "Controlled series - Episode 02.mkv",
            "clip.mkv",
            (Some(1), Some(2)),
            "clip.mkv",
        ),
        (
            "",
            "Controlled series - Episode 02.mkv",
            "Episode 02.mkv",
            (Some(1), Some(2)),
            "Episode 02.mkv",
        ),
        (
            "",
            "Controlled series S01E02.mkv",
            "S01E02.mkv",
            (Some(1), Some(2)),
            "S01E02.mkv",
        ),
        (
            "",
            "Controlled series.mkv",
            "Episode 02.mkv",
            (Some(1), Some(2)),
            "Episode 02.mkv",
        ),
        (
            "Controlled series",
            "Season 2.mkv",
            "Episode 02.mkv",
            (Some(3), Some(2)),
            "Controlled series",
        ),
        (
            "",
            "Controlled series - Episode 02.mkv",
            "S02E01.mkv",
            (Some(3), None),
            "S02E01.mkv",
        ),
        (
            "Controlled series - Episode 02",
            "Season 2.mkv",
            "Episode 01.mkv",
            (Some(3), None),
            "Controlled series - Episode 02",
        ),
        (
            "",
            "Controlled series - Episode 02.mkv",
            "S02E02.mkv",
            (Some(3), Some(2)),
            "S02E02.mkv",
        ),
    ] {
        let f = Fixture::new();
        let state = f.core.state();
        state
            .db
            .upsert_media(&Media {
                id: 3,
                title_english: Some("Controlled series Season 2".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(24),
                media_id: 3,
                progress: 1,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        let matchers = Arc::new(crate::recognize::build_matchers(&state.db));
        let storage = f.profile.0.join("storage");
        let watch = f.profile.0.join("watch");
        std::fs::create_dir(&storage).unwrap();
        std::fs::create_dir(&watch).unwrap();
        let target = storage.join(target_name);
        let alias = watch.join(alias_name);
        std::fs::write(&target, []).unwrap();
        symlink(&target, &alias).unwrap();
        let url = reqwest::Url::from_file_path(&target).unwrap();
        let (target_media, target_entry) = if expected.0 == Some(3) {
            (3, 24)
        } else {
            (1, 22)
        };
        let remote = |progress| {
            json!({
                "id": target_entry,
                "mediaId": target_media,
                "status": "CURRENT",
                "progress": progress,
                "repeat": 0,
                "score": 0,
            })
        };
        let (mut api, mut requests) = crate::anilist::mock_api(vec![
            (
                200,
                json!({"data":{"Media":{"id":target_media,"mediaListEntry":remote(1)}}}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
        ])
        .await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        original("auto").save(&state.db).unwrap();

        let work = PlaybackWork::default();
        let mut active: Option<ActiveTrack> = None;
        let mut cache = RecognitionCache::default();
        let mut last_title = String::new();
        for position in [60, 65, 70, 75, 80, 85, 90] {
            if let Some(track) = &mut active {
                track.last_tick = Instant::now() - TICK;
            }
            let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
            let mut session = f.sample();
            session.title = mpris_title.into();
            session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
            session.process_id = Some(8);
            session.location = url.to_string();
            let recognition = matches.match_playing(&session.title, &session.location);
            session.recognition_conflict = recognition.is_err();
            let matched = recognition.ok().flatten();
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
                    path: alias.to_str().unwrap().into(),
                    media_title: String::new(),
                    filename: alias_name.into(),
                    duration_us: 100_000_000,
                    position_us: position * 1_000_000,
                    rate: Some(1.0),
                },
            );
            assert_eq!((ipc.media_id, ipc.recognition_conflict), (None, false));
            let selected =
                preferred_linux_source(vec![session], vec![ipc], &matches, None).unwrap();
            last_title = selected.title.clone();
            f.tick_sample(&work, &mut active, Some(selected))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        let track = active.unwrap();
        let observed = (track.key.media_id, track.key.episode);
        assert_eq!(
            observed, expected,
            "{mpris_title}, {target_name}, {alias_name}"
        );
        assert_eq!(
            last_title, expected_title,
            "{mpris_title}, {target_name}, {alias_name}"
        );
        assert_eq!(
            cache.recognitions, 3,
            "{mpris_title}, {target_name}, {alias_name}"
        );
        let track_progress = expected.1.is_some();
        if track_progress {
            let lookup = requests.try_recv().unwrap();
            assert_eq!(lookup["variables"]["mediaId"], target_media);
            let write = requests.try_recv().unwrap();
            assert_eq!(write["variables"]["id"], target_entry);
            assert_eq!(write["variables"]["progress"], 2);
        }
        assert!(requests.try_recv().is_err());
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().progress,
            if track_progress && target_media == 1 {
                2
            } else {
                1
            }
        );
        assert_eq!(
            state.db.get_entry(3).unwrap().unwrap().progress,
            if track_progress && target_media == 3 {
                2
            } else {
                1
            }
        );
        let history = state.db.watch_history(7, 10, None).unwrap();
        assert_eq!(history.len(), usize::from(track_progress));
        if let Some(item) = history.first() {
            assert_eq!(
                (item.media_id, item.episode, item.path.as_str()),
                (target_media, 2, alias.to_str().unwrap())
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn paired_mpris_reconciles_ipc_media_title() {
    use std::os::unix::fs::symlink;

    for (mode, mpris_title, target_name, ipc_title, expected, expected_title) in [
        (
            "same_url",
            "Alternate Title",
            "clip.mkv",
            "S02E02",
            (Some(3), Some(2)),
            "Alternate Title",
        ),
        (
            "title_only",
            "Alternate Title",
            "S02E02.mkv",
            "",
            (Some(3), Some(2)),
            "Alternate Title",
        ),
        (
            "symlink",
            "",
            "Alternate Title.mkv",
            "S02E02",
            (Some(3), Some(2)),
            "S02E02",
        ),
        (
            "same_url",
            "Controlled series - Episode 02",
            "clip.mkv",
            "Episode 01",
            (Some(1), None),
            "Controlled series - Episode 02",
        ),
        (
            "same_url",
            "Controlled series S01E02",
            "clip.mkv",
            "S02E02",
            (None, None),
            "S02E02",
        ),
        (
            "same_url",
            "Controlled series - Episode 02",
            "clip.mkv",
            "NCOP 01",
            (Some(1), None),
            "Controlled series - Episode 02",
        ),
        (
            "same_url",
            "Controlled series",
            "clip.mkv",
            "Episode 02",
            (Some(1), Some(2)),
            "Controlled series",
        ),
        (
            "same_url",
            "Controlled series",
            "clip.mkv",
            "Season 2 - Episode 02",
            (Some(3), Some(2)),
            "Controlled series",
        ),
        (
            "same_url",
            "Controlled series - Episode 02",
            "clip.mkv",
            "S02E01",
            (Some(3), None),
            "Controlled series - Episode 02",
        ),
        (
            "same_url",
            "Controlled series - Episode 02",
            "clip.mkv",
            "The Journey Begins",
            (Some(1), Some(2)),
            "Controlled series - Episode 02",
        ),
        (
            "title_only",
            "Controlled series - Episode 02",
            "clip.mkv",
            "Episode 01",
            (Some(1), None),
            "Controlled series - Episode 02",
        ),
        (
            "title_only",
            "Controlled series S01E02",
            "clip.mkv",
            "S02E02",
            (None, None),
            "S02E02",
        ),
        (
            "title_only",
            "Controlled series - Episode 02",
            "clip.mkv",
            "NCOP 01",
            (Some(1), None),
            "Controlled series - Episode 02",
        ),
        (
            "title_only",
            "Controlled series",
            "clip.mkv",
            "Episode 02",
            (Some(1), Some(2)),
            "Controlled series",
        ),
        (
            "symlink",
            "",
            "Controlled series - Episode 02.mkv",
            "Episode 01",
            (Some(1), None),
            "Episode 01",
        ),
        (
            "symlink",
            "",
            "Controlled series - Episode 02.mkv",
            "S02E01",
            (Some(3), None),
            "S02E01",
        ),
        (
            "symlink",
            "",
            "Controlled series - Episode 02.mkv",
            "NCOP 01",
            (Some(1), None),
            "NCOP 01",
        ),
        (
            "symlink",
            "",
            "Controlled series - Episode 02.mkv",
            "The Journey Begins",
            (Some(1), Some(2)),
            "The Journey Begins",
        ),
    ] {
        let f = Fixture::new();
        let state = f.core.state();
        state
            .db
            .upsert_media(&Media {
                id: 3,
                title_english: Some("Controlled series Season 2".into()),
                title_romaji: Some("Alternate Title Season 2".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(24),
                media_id: 3,
                progress: 1,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        let matchers = Arc::new(crate::recognize::build_matchers(&state.db));
        let storage = f.profile.0.join("storage");
        let watch = f.profile.0.join("watch");
        std::fs::create_dir(&storage).unwrap();
        std::fs::create_dir(&watch).unwrap();
        let target = storage.join(target_name);
        std::fs::write(&target, []).unwrap();
        let (session_location, ipc_path) = match mode {
            "same_url" => (
                reqwest::Url::from_file_path(&target).unwrap().to_string(),
                target.clone(),
            ),
            "title_only" => (String::new(), target.clone()),
            "symlink" => {
                let alias = watch.join("clip.mkv");
                symlink(&target, &alias).unwrap();
                (
                    reqwest::Url::from_file_path(&target).unwrap().to_string(),
                    alias,
                )
            }
            _ => unreachable!(),
        };
        let (target_media, target_entry) = if expected.0 == Some(3) {
            (3, 24)
        } else {
            (1, 22)
        };
        let remote = |progress| {
            json!({
                "id": target_entry,
                "mediaId": target_media,
                "status": "CURRENT",
                "progress": progress,
                "repeat": 0,
                "score": 0,
            })
        };
        let (mut api, mut requests) = crate::anilist::mock_api(vec![
            (
                200,
                json!({"data":{"Media":{"id":target_media,"mediaListEntry":remote(1)}}}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
        ])
        .await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        original("auto").save(&state.db).unwrap();

        let work = PlaybackWork::default();
        let mut active: Option<ActiveTrack> = None;
        let mut cache = RecognitionCache::default();
        let mut last_title = String::new();
        for position in [60, 65, 70, 75, 80, 85, 90] {
            if let Some(track) = &mut active {
                track.last_tick = Instant::now() - TICK;
            }
            let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
            let mut session = f.sample();
            session.title = mpris_title.into();
            session.player_id = Some("org.mpris.MediaPlayer2.mpv :1.8".into());
            session.process_id = Some(8);
            session.location = session_location.clone();
            let recognition = matches.match_playing(&session.title, &session.location);
            session.recognition_conflict = recognition.is_err();
            let matched = recognition.ok().flatten();
            if mpris_title == "Alternate Title" || target_name == "Alternate Title.mkv" {
                assert!(matched.is_none() && !session.recognition_conflict);
            }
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
                    path: ipc_path.to_str().unwrap().into(),
                    media_title: ipc_title.into(),
                    filename: ipc_path.file_name().unwrap().to_str().unwrap().into(),
                    duration_us: 100_000_000,
                    position_us: position * 1_000_000,
                    rate: Some(1.0),
                },
            );
            assert_eq!((ipc.media_id, ipc.recognition_conflict), (None, false));
            let selected =
                preferred_linux_source(vec![session], vec![ipc], &matches, None).unwrap();
            last_title = selected.title.clone();
            f.tick_sample(&work, &mut active, Some(selected))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        let track = active.unwrap();
        let observed = (track.key.media_id, track.key.episode);
        assert_eq!(
            observed, expected,
            "{mode}, {mpris_title}, {target_name}, {ipc_title}"
        );
        assert_eq!(
            last_title, expected_title,
            "{mode}, {mpris_title}, {target_name}, {ipc_title}"
        );
        assert_eq!(
            cache.recognitions, 3,
            "{mode}, {mpris_title}, {target_name}, {ipc_title}"
        );
        let track_progress = expected.1.is_some();
        if track_progress {
            let lookup = requests.try_recv().unwrap();
            assert_eq!(lookup["variables"]["mediaId"], target_media);
            let write = requests.try_recv().unwrap();
            assert_eq!(write["variables"]["id"], target_entry);
            assert_eq!(write["variables"]["progress"], 2);
        }
        assert!(requests.try_recv().is_err());
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().progress,
            if track_progress && target_media == 1 {
                2
            } else {
                1
            }
        );
        assert_eq!(
            state.db.get_entry(3).unwrap().unwrap().progress,
            if track_progress && target_media == 3 {
                2
            } else {
                1
            }
        );
        let history = state.db.watch_history(7, 10, None).unwrap();
        assert_eq!(history.len(), usize::from(track_progress));
        if let Some(item) = history.first() {
            assert_eq!(
                (item.media_id, item.episode, item.path.as_str()),
                (target_media, 2, ipc_path.to_str().unwrap())
            );
        }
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
async fn watch_credit_resumes_from_the_first_restored_position() {
    let stationary = [Some(90), None, None, None, None, None, Some(90)];
    let advances = [
        Some(60),
        Some(65),
        Some(70),
        None,
        Some(80),
        Some(85),
        Some(90),
        Some(95),
    ];
    for already_watched in [false, true] {
        let f = Fixture::new();
        let db = &f.core.state().db;
        if already_watched {
            let mut entry = db.get_entry(1).unwrap().unwrap();
            entry.progress = 2;
            db.upsert_entry(&entry).unwrap();
        }
        let start_progress = if already_watched { 2 } else { 1 };
        let mut requests = mock_progress_advance(&f).await;
        original("auto").save(db).unwrap();
        let work = PlaybackWork::default();
        let mut sample = f.sample();
        std::fs::write(&sample.location, []).unwrap();
        for (positions, qualifies) in [(stationary.as_slice(), false), (advances.as_slice(), true)]
        {
            let mut active: Option<ActiveTrack> = None;
            for (index, position) in positions.iter().enumerate() {
                if let Some(track) = &mut active {
                    track.last_tick = Instant::now() - TICK;
                }
                sample.length_us = if position.is_some() { 100_000_000 } else { 0 };
                sample.position_us = position.unwrap_or_default() * 1_000_000;
                f.tick_sample(&work, &mut active, Some(sample.clone()))
                    .await
                    .unwrap();
                if !qualifies || index + 1 < positions.len() {
                    assert!(active.as_ref().unwrap().push.is_none());
                    assert!(db.watch_history(7, 10, None).unwrap().is_empty());
                }
            }
            tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
                .await
                .unwrap();
            assert_progress_requests(&mut requests, qualifies && !already_watched);
            assert_eq!(
                db.get_entry(1).unwrap().unwrap().progress,
                if qualifies { 2 } else { start_progress }
            );
            let history = db.watch_history(7, 10, None).unwrap();
            assert_eq!(history.len(), usize::from(qualifies));
            if let Some(item) = history.first() {
                assert_eq!(
                    (item.media_id, item.episode, item.path.as_str()),
                    (1, 2, sample.location.as_str())
                );
            }
            assert_eq!(
                active.as_ref().unwrap().accumulated,
                Duration::from_secs(if qualifies { 25 } else { 0 })
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn library_scans_use_native_filenames_from_each_root_form() {
    let f = Fixture::new();
    let db = &f.core.state().db;
    for (id, title) in [(2, "Some Show"), (3, "Show")] {
        db.upsert_media(&Media {
            id,
            title_english: Some(title.into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&ListEntry {
            media_id: id,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
    }
    let matchers = Arc::new(crate::recognize::build_matchers(db));
    let relative = Path::new(f.profile.0.file_name().unwrap());
    let dir = std::env::current_dir().unwrap().join(relative);
    std::fs::create_dir(&dir).unwrap();
    let owned_dir = Profile(dir);
    let filename = r"Some\Show - 03.MKV";
    let file = owned_dir.0.join(filename);
    std::fs::write(&file, []).unwrap();
    let url = reqwest::Url::from_directory_path(&owned_dir.0).unwrap();
    let mut cache = library::ScanCache::default();
    for (root, expected) in [
        (relative.to_str().unwrap(), relative.join(filename)),
        (owned_dir.0.to_str().unwrap(), file.clone()),
        (url.as_str(), file),
    ] {
        let scan = cache.scan(&[root.into()], &matchers, &Default::default());
        assert_eq!(scan.files.len(), 1, "{root}");
        let row = &scan.files[0];
        assert_eq!(Path::new(&row.path), expected);
        assert_eq!((row.media_id, row.episode), (Some(2), Some(3)), "{root}");
    }
}

#[tokio::test]
async fn tracking_read_errors_preserve_opt_outs_and_recover() {
    let f = Fixture::new();
    let saved = original("prompt");
    saved.save(&f.core.state().db).unwrap();
    let mut presence = f.core.discord_updates.subscribe();
    let mut events = f.core.subscribe();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick(&work, &mut active).await.unwrap();
    assert!(presence.borrow_and_update().is_none());
    assert!(tracking_events(&mut events).is_empty());

    let mut enabled = saved.clone();
    enabled.discord_enabled = true;
    enabled.save(&f.core.state().db).unwrap();
    f.tick(&work, &mut active).await.unwrap();
    assert_eq!(
        presence.borrow_and_update().as_ref().unwrap().title,
        "Controlled series"
    );
    saved.save(&f.core.state().db).unwrap();
    active.as_mut().unwrap().accumulated = Duration::from_secs(20);
    let expected = f.fail_read();
    let error = f.tick(&work, &mut active).await.unwrap_err();
    assert!(presence.has_changed().unwrap());
    assert!(
        presence.borrow_and_update().is_none(),
        "read failure enabled Discord"
    );
    assert!(
        tracking_events(&mut events).is_empty(),
        "read failure enabled auto ask"
    );
    assert_eq!(error.to_string(), expected);
    let track = active.as_ref().unwrap();
    assert!(!track.asked && track.prompt_watch.is_none() && track.push.is_none());
    assert!(track.accumulated >= Duration::from_secs(20));

    f.repair_read();
    f.tick(&work, &mut active).await.unwrap();
    assert!(presence.borrow_and_update().is_none());
    assert!(tracking_events(&mut events).is_empty());
    active.as_mut().unwrap().accumulated = Duration::from_secs(95);
    let expected = f.fail_read();
    assert_eq!(
        f.tick(&work, &mut active).await.unwrap_err().to_string(),
        expected
    );
    assert!(active.as_ref().unwrap().prompt_watch.is_none());
    assert!(tracking_events(&mut events).is_empty());
    f.repair_read();
    f.tick(&work, &mut active).await.unwrap();
    assert!(
        matches!(tracking_events(&mut events).as_slice(), [EventKind::TrackingPrompt(prompt)] if prompt.media_id == 1 && prompt.episode == 2)
    );
    assert!(presence.borrow_and_update().is_none());
    assert_eq!(
        value(&f.core.try_get_tracking_config().await.unwrap()),
        value(&saved)
    );
    assert_eq!(f.core.state().db.get_entry(1).unwrap().unwrap().progress, 1);
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_tracking_keys_still_enable_default_optional_actions() {
    let f = Fixture::new();
    let mut presence = f.core.discord_updates.subscribe();
    let mut events = f.core.subscribe();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick(&work, &mut active).await.unwrap();
    assert!(presence.borrow_and_update().is_some());
    active.as_mut().unwrap().accumulated = Duration::from_secs(20);
    f.tick(&work, &mut active).await.unwrap();
    assert!(
        matches!(tracking_events(&mut events).as_slice(), [EventKind::TrackingAsk(prompt)] if prompt.episode == 2)
    );
    assert!(active.as_ref().unwrap().push.is_none());
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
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

#[tokio::test]
async fn failed_tracking_read_defers_new_writes_but_preserves_accepted_write() {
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
    original("auto").save(&state.db).unwrap();
    let work = PlaybackWork::default();
    let mut track = ActiveTrack::new(f.sample().key(state.anilist.lock().token()), work.clone());
    track.was_playing = true;
    track.last_position = Some(f.sample().position_us);
    track.accumulated = Duration::from_secs(60);
    let mut active = Some(track);
    f.fail_read();
    assert!(f.tick(&work, &mut active).await.is_err());
    assert!(active.as_ref().unwrap().push.is_none());
    assert!(requests.try_recv().is_err());

    let remote_guard = state.remote_lock.lock().await;
    f.repair_read();
    f.tick(&work, &mut active).await.unwrap();
    let task_id = active.as_ref().unwrap().push.as_ref().unwrap().id();
    f.fail_read();
    assert!(f.tick(&work, &mut active).await.is_err());
    let push = active.as_ref().unwrap().push.as_ref().unwrap();
    assert_eq!(push.id(), task_id);
    assert!(!push.is_finished());
    drop(remote_guard);
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
    let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["variables"]["progress"], 2);
    assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    assert!(f.tick(&work, &mut active).await.is_err());
    assert!(active
        .as_ref()
        .unwrap()
        .push
        .as_ref()
        .unwrap()
        .is_finished());
    f.repair_read();
    f.tick(&work, &mut active).await.unwrap();
    let track = active.as_ref().unwrap();
    assert!(
        track.incremented && track.history_recorded.load(Ordering::Relaxed) && track.push.is_none()
    );
    assert!(requests.try_recv().is_err());
    assert!(state.db.pending(7).unwrap().is_empty());
}

#[tokio::test]
async fn playback_switch_and_stop_retire_an_offer_before_its_preflight_finishes() {
    for switch_endpoint in [false, true] {
        let f = Fixture::new();
        let state = f.core.state();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (mut api, mut requests) = crate::anilist::mock_api_gated(
            vec![(
                200,
                json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":{
                    "id":22,"mediaId":1,"status":"CURRENT","progress":1,"repeat":0,"score":0
                }}}}),
            )],
            Some(gate.clone()),
        )
        .await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        TrackingConfig {
            prompt_seconds: 1,
            ..original("prompt")
        }
        .save(&state.db)
        .unwrap();
        let work = PlaybackWork::default();
        let mut active = None;
        let mut sample = f.sample();
        sample.mpv_endpoint = Some("first".into());
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(2);
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
        let offer = state.retained_tracking_prompt().unwrap();
        sample.playing = false;
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
        assert!(state.event_is_current(&offer));

        let core = f.core.clone();
        let confirm = tokio::spawn(async move { core.confirm_tracking_prompt(offer, 2).await });
        let lookup = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lookup["variables"]["mediaId"], 1);
        sample.playing = true;
        sample.mpv_endpoint = Some("second".into());
        f.tick_sample(&work, &mut active, switch_endpoint.then_some(sample))
            .await
            .unwrap();
        assert_eq!(active.is_some(), switch_endpoint);
        if let Some(track) = active {
            assert_eq!(track.accumulated, Duration::ZERO);
        }
        assert!(state.retained_tracking_prompt().is_none());
        gate.add_permits(1);
        assert!(tokio::time::timeout(Duration::from_secs(5), confirm)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(requests.try_recv().is_err());
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 1);
        assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_independent_player_cannot_finish_watch_history_for_mpv() {
    for ipc_first in [true, false] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        let mut mpv = f.sample();
        std::fs::write(&mpv.location, []).unwrap();
        mpv.episode = Some(1);
        mpv.process_id = Some(8);
        mpv.mpv_endpoint = Some("fixture-socket".into());
        let mut vlc = f.sample();
        vlc.episode = Some(1);
        vlc.player = "VLC".into();
        vlc.player_id = Some("org.mpris.MediaPlayer2.vlc :1.9".into());
        vlc.location = reqwest::Url::from_file_path(&mpv.location).unwrap().into();
        let (first, second) = if ipc_first { (mpv, vlc) } else { (vlc, mpv) };
        let work = PlaybackWork::default();
        let mut active = None;
        f.tick_sample(&work, &mut active, Some(first))
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(25);
        f.tick_sample(&work, &mut active, Some(second.clone()))
            .await
            .unwrap();
        assert_eq!(active.as_ref().unwrap().accumulated, Duration::ZERO);
        assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());

        active.as_mut().unwrap().accumulated = Duration::from_secs(25);
        f.tick_sample(&work, &mut active, Some(second))
            .await
            .unwrap();
        assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn mpv_eof_can_finish_at_100_percent_without_adding_watch_time() {
    for (earned, same_player, position, expected_progress) in [
        (24, true, 98_750_000, 1),
        (25, false, 98_750_000, 1),
        (25, true, 79_000_000, 1),
        (25, true, 98_750_000, 2),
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
        let mut active = None;
        let mut sample = f.sample();
        let endpoint = PathBuf::from("fixture-socket");
        sample.mpv_endpoint = Some(if same_player {
            endpoint.clone()
        } else {
            "independent-socket".into()
        });
        sample.position_us = position;
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
        let track = active.as_mut().unwrap();
        track.accumulated = Duration::from_secs(earned);
        track.last_tick -= TICK;
        sample.playing = false;
        sample.eof_reached = true;
        sample.mpv_endpoint = Some(endpoint);
        sample.position_us = 99_000_000;
        f.tick_sample(&work, &mut active, Some(sample))
            .await
            .unwrap();
        assert_eq!(
            active.as_ref().unwrap().accumulated,
            Duration::from_secs(if same_player { earned } else { 0 })
        );
        drop(active);
        tokio::time::timeout(Duration::from_secs(5), work.join_retired(false))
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

#[tokio::test]
async fn an_mpv_eof_retry_keeps_earned_watch_time_without_opening_a_prompt() {
    let f = Fixture::new();
    std::fs::write(f.sample().location, []).unwrap();
    let state = f.core.state();
    TrackingConfig {
        auto_percent: 80,
        auto_ask: true,
        ..original("auto")
    }
    .save(&state.db)
    .unwrap();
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
    let work = PlaybackWork::default();
    let mut active = None;
    let mut sample = f.sample();
    sample.mpv_endpoint = Some("fixture-socket".into());
    sample.position_us = 98_750_000;
    f.tick_sample(&work, &mut active, Some(sample.clone()))
        .await
        .unwrap();
    let track = active.as_mut().unwrap();
    track.accumulated = Duration::from_secs(25);
    track.fail_count = 1;
    track.retry_at = Some(Instant::now() + TICK);
    sample.playing = false;
    sample.eof_reached = true;
    sample.position_us = 99_000_000;
    f.tick_sample(&work, &mut active, Some(sample.clone()))
        .await
        .unwrap();
    let track = active.as_mut().unwrap();
    assert!(track.push.is_none());
    assert!(track.eof_after_playing);
    track.retry_at = Some(Instant::now());
    track.last_tick -= TICK;
    f.tick_sample(&work, &mut active, Some(sample))
        .await
        .unwrap();
    let track = active.as_ref().unwrap();
    assert_eq!(track.accumulated, Duration::from_secs(25));
    assert!(state.retained_tracking_prompt().is_none());
    assert!(track.push.is_some());
    tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
        .await
        .unwrap();
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
    assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    assert_eq!(std::iter::from_fn(|| requests.try_recv().ok()).count(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn history_preserves_a_playable_alias_for_utf8_and_non_utf8_targets() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    for target in [b"recording.mkv".as_slice(), b"recording-\xff.mkv"] {
        let f = Fixture::new();
        let mut sample = f.sample();
        let target = f.profile.0.join(std::ffi::OsStr::from_bytes(target));
        std::fs::write(&target, []).unwrap();
        symlink(target, &sample.location).unwrap();
        sample.episode = Some(1);
        original("auto").save(&f.core.state().db).unwrap();

        let work = PlaybackWork::default();
        let mut active = None;
        f.tick_sample(&work, &mut active, Some(sample.clone()))
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(25);
        let expected_path = sample.location.clone();
        f.tick_sample(&work, &mut active, Some(sample))
            .await
            .unwrap();

        let rows = f.core.get_watch_history(None, None).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, expected_path);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_pending_prompt_uses_a_utf8_alias_reported_after_it_qualified() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    let f = Fixture::new();
    let state = f.core.state();
    let remote = |progress| json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
    let (mut api, _) = crate::anilist::mock_api(vec![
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
        prompt_seconds: 1,
        ..original("prompt")
    }
    .save(&state.db)
    .unwrap();

    let mut sample = f.sample();
    let alias = PathBuf::from(&sample.location);
    let target = f
        .profile
        .0
        .join(std::ffi::OsStr::from_bytes(b"video-\xff.mkv"));
    std::fs::write(&target, []).unwrap();
    symlink(&target, &alias).unwrap();
    sample.location = reqwest::Url::from_file_path(target).unwrap().into();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick_sample(&work, &mut active, Some(sample.clone()))
        .await
        .unwrap();
    active.as_mut().unwrap().accumulated = Duration::from_secs(25);
    f.tick_sample(&work, &mut active, Some(sample))
        .await
        .unwrap();
    let offer = state.retained_tracking_prompt().unwrap();
    f.tick(&work, &mut active).await.unwrap();
    f.core.confirm_tracking_prompt(offer, 2).await.unwrap();

    let rows = f.core.get_watch_history(None, None).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(Path::new(&rows[0].path), alias);
}

#[cfg(unix)]
#[tokio::test]
async fn delayed_automatic_history_keeps_the_sampled_file_after_stop_and_retargeting() {
    assert_delayed_history(false, WatchQualification::BeforeRequest).await;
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

#[tokio::test]
async fn manual_progress_records_history_only_after_qualifying_playback() {
    let f = Fixture::new();
    std::fs::write(f.sample().location, []).unwrap();
    let state = f.core.state();
    let (mut api, mut requests) = crate::anilist::mock_api(vec![(
        200,
        json!({"data":{"SaveMediaListEntry":{
            "id":22,"mediaId":1,"status":"CURRENT","progress":2,"repeat":0,"score":0
        }}}),
    )])
    .await;
    api.record_viewer(7);
    *state.anilist.lock() = api;
    original("prompt").save(&state.db).unwrap();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick(&work, &mut active).await.unwrap();
    commands::set_progress(1, 2, Some(1), state).await.unwrap();
    assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 2);
    assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
    active.as_mut().unwrap().accumulated = Duration::from_secs(95);
    let mut events = f.core.subscribe();
    f.tick(&work, &mut active).await.unwrap();
    assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    assert!(tracking_events(&mut events).is_empty());
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn short_prompt_delay_suppresses_later_auto_ask_and_keeps_confirmation_valid() {
    let f = Fixture::new();
    let state = f.core.state();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (mut api, mut requests) = crate::anilist::mock_api_gated(
        vec![
            (
                200,
                json!({"data":{"Media":{
                    "id":1,"episodes":12,
                    "mediaListEntry":{
                        "id":22,"mediaId":1,"status":"CURRENT","progress":1,"repeat":0,"score":0
                    }
                }}}),
            ),
            (
                200,
                json!({"data":{"SaveMediaListEntry":{
                    "id":22,"mediaId":1,"status":"CURRENT","progress":2,"repeat":0,"score":0
                }}}),
            ),
        ],
        Some(gate.clone()),
    )
    .await;
    api.record_viewer(7);
    *state.anilist.lock() = api;
    TrackingConfig {
        mode: "prompt".into(),
        prompt_seconds: 5,
        auto_ask: true,
        discord_enabled: false,
        ..TrackingConfig::default()
    }
    .save(&state.db)
    .unwrap();
    let mut events = f.core.subscribe();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick(&work, &mut active).await.unwrap();
    active.as_mut().unwrap().accumulated = Duration::from_secs(6);
    f.tick(&work, &mut active).await.unwrap();
    assert!(matches!(
        tracking_events(&mut events).as_slice(),
        [EventKind::TrackingPrompt(prompt)] if prompt.media_id == 1 && prompt.episode == 2
    ));
    let offer = state.retained_tracking_prompt().unwrap();
    let confirm = {
        let core = f.core.clone();
        let offer = offer.clone();
        tokio::spawn(async move { core.confirm_tracking_prompt(offer, 2).await })
    };
    let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first["variables"]["mediaId"], 1);

    active.as_mut().unwrap().accumulated = Duration::from_secs(20);
    f.tick(&work, &mut active).await.unwrap();
    assert!(
        tracking_events(&mut events).is_empty(),
        "auto_ask must not emit after TrackingPrompt for the same episode"
    );
    assert_eq!(
        state.retained_tracking_prompt().and_then(|e| e.prompt_id),
        offer.prompt_id
    );

    gate.add_permits(2);
    let confirmed = tokio::time::timeout(Duration::from_secs(5), confirm)
        .await
        .unwrap()
        .unwrap();
    assert!(
        confirmed.is_ok(),
        "prompt confirmation failed: {confirmed:?}"
    );
    let second = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(second["query"]
        .as_str()
        .unwrap()
        .contains("SaveMediaListEntry"));
    assert_eq!(second["variables"]["progress"], 2);
    assert!(state.db.pending(7).unwrap().is_empty());
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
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
async fn a_paused_seek_requires_forward_playback_after_resuming() {
    let playing = (0..=6).map(|poll| (true, Some(poll * 5)));
    let paused_seek = [(false, 30), (false, 90), (true, 90), (true, 90)]
        .map(|(playing, pos)| (playing, Some(pos)));
    check_automatic_progress_after_seek(playing.chain(paused_seek), 30, &[95], false).await;
}

async fn check_seek_during_position_gap(already_watched: bool) {
    let positions = (0..=6)
        .map(|poll| Some(poll * 5))
        .chain([None, Some(90), Some(90), Some(90)]);
    check_automatic_progress_after_seek(
        positions.map(|pos| (true, pos)),
        30,
        &[95],
        already_watched,
    )
    .await;
}

#[tokio::test]
async fn a_seek_during_a_position_gap_cannot_advance_progress_before_forward_playback() {
    check_seek_during_position_gap(false).await;
}

#[tokio::test]
async fn a_seek_during_a_position_gap_cannot_record_history_before_forward_playback() {
    check_seek_during_position_gap(true).await;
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

#[tokio::test]
async fn coarse_timestamps_credit_the_bounded_interval_since_the_last_change() {
    let f = Fixture::new();
    let mut sample = f.sample();
    let mut track = ActiveTrack::new(sample.key(None), PlaybackWork::default());
    for position in [0, 0, 0, 15, 15, 15, 30] {
        track.last_tick = Instant::now() - TICK;
        sample.position_us = position * 1_000_000;
        track.credit_sample(&sample, false);
        track.was_playing = true;
    }
    assert_eq!(track.accumulated, Duration::from_secs(30));
    for _ in 0..20 {
        track.last_tick = Instant::now() - TICK;
        track.credit_sample(&sample, false);
    }
    track.last_tick = Instant::now() - TICK;
    sample.position_us = 90_000_000;
    assert!(!track.credit_sample(&sample, false));
    assert_eq!(track.accumulated, Duration::from_secs(30));
}

#[tokio::test]
async fn fast_playback_credits_elapsed_time_and_still_rejects_seeks() {
    let f = Fixture::new();
    let mut sample = f.sample();
    let mut track = ActiveTrack::new(sample.key(None), PlaybackWork::default());
    sample.rate = Some(3.0);
    sample.position_us = 0;
    track.credit_sample(&sample, false);
    track.was_playing = true;

    for position in [15_000_000, 30_000_000, 45_000_000] {
        track.last_tick = Instant::now() - TICK;
        sample.position_us = position;
        assert!(track.credit_sample(&sample, false));
    }
    assert_eq!(track.accumulated.as_secs(), 15);

    track.last_tick = Instant::now() - TICK;
    sample.position_us = 90_000_000;
    assert!(!track.credit_sample(&sample, false));
    assert_eq!(track.accumulated.as_secs(), 15);

    track.last_tick = Instant::now() - TICK;
    sample.position_us = 95_000_000;
    sample.rate = Some(1.0);
    assert!(track.credit_sample(&sample, false));
    assert_eq!(track.accumulated.as_secs(), 20);
}

#[tokio::test]
async fn playback_without_a_timeline_can_still_offer_a_timed_prompt() {
    for positions in [[None; 4], [Some(30), None, Some(90), None]] {
        let f = Fixture::new();
        TrackingConfig {
            prompt_seconds: 15,
            ..original("prompt")
        }
        .save(&f.core.state().db)
        .unwrap();
        let work = PlaybackWork::default();
        let mut active: Option<ActiveTrack> = None;
        let mut sample = f.sample();
        for (index, position) in positions.into_iter().enumerate() {
            if let Some(track) = &mut active {
                track.last_tick = Instant::now() - TICK;
            }
            sample.length_us = if position.is_some() { 100_000_000 } else { 0 };
            sample.position_us = position.unwrap_or_default() * 1_000_000;
            f.tick_sample(&work, &mut active, Some(sample.clone()))
                .await
                .unwrap();
            assert_eq!(
                f.core.state().retained_tracking_prompt().is_some(),
                index + 1 == positions.len()
            );
        }
    }
}

#[tokio::test]
async fn inflight_auto_push_suppresses_auto_ask() {
    let f = Fixture::new();
    let state = f.core.state();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (mut api, mut requests) = crate::anilist::mock_api_gated(
        vec![
            (
                200,
                json!({"data":{"Media":{
                    "id":1,"episodes":12,
                    "mediaListEntry":{
                        "id":22,"mediaId":1,"status":"CURRENT","progress":1,"repeat":0,"score":0
                    }
                }}}),
            ),
            (
                200,
                json!({"data":{"SaveMediaListEntry":{
                    "id":22,"mediaId":1,"status":"CURRENT","progress":2,"repeat":0,"score":0
                }}}),
            ),
        ],
        Some(gate.clone()),
    )
    .await;
    api.record_viewer(7);
    *state.anilist.lock() = api;
    TrackingConfig {
        mode: "auto".into(),
        auto_percent: 80,
        auto_ask: true,
        discord_enabled: false,
        ..TrackingConfig::default()
    }
    .save(&state.db)
    .unwrap();
    let mut short = f.sample();
    short.length_us = 20_000_000;
    short.position_us = 18_000_000;
    let mut events = f.core.subscribe();
    let work = PlaybackWork::default();
    let mut active = None;
    f.tick_sample(&work, &mut active, Some(short.clone()))
        .await
        .unwrap();
    active.as_mut().unwrap().accumulated = Duration::from_secs(6);
    f.tick_sample(&work, &mut active, Some(short.clone()))
        .await
        .unwrap();
    assert!(active.as_ref().unwrap().push.is_some());
    let _ = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    active.as_mut().unwrap().accumulated = Duration::from_secs(20);
    f.tick_sample(&work, &mut active, Some(short))
        .await
        .unwrap();
    assert!(
        tracking_events(&mut events).is_empty(),
        "auto_ask must not fire while an automatic progress push is in flight"
    );
    assert!(state.retained_tracking_prompt().is_none());

    gate.add_permits(2);
    drop(active);
    tokio::time::timeout(Duration::from_secs(5), work.join_retired(false))
        .await
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(second["query"]
        .as_str()
        .unwrap()
        .contains("SaveMediaListEntry"));
    assert_eq!(second["variables"]["progress"], 2);
    assert!(state.db.pending(7).unwrap().is_empty());
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
}
