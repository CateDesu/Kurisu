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
            #[cfg(target_os = "linux")]
            paired: None,
            media_id: Some(1),
            matched_title: Some("Controlled series".into()),
            episode: Some(2),
        }
    }

    fn file_sample(&self, path: &Path) -> TickInfo {
        let state = self.core.state();
        let matchers = state.matchers.lock().clone();
        let mut cache = RecognitionCache::default();
        let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
        let mut sample = self.sample();
        sample.location = reqwest::Url::from_file_path(path).unwrap().into();
        sample.title = path.file_stem().unwrap().to_str().unwrap().into();
        let (matched, binding) = matches
            .match_playing(&sample.title, &sample.location)
            .unwrap()
            .unwrap();
        sample.media_id = Some(matched.media_id);
        sample.matched_title = Some(matched.display.clone());
        sample.episode =
            playing_episode(matched, &sample.title, &basename(&sample.location), binding);
        sample
    }

    fn folder_fallback(&self) -> TickInfo {
        let state = self.core.state();
        let path = self.profile.0.join("Episode 13.mkv");
        std::fs::write(&path, []).unwrap();
        state
            .db
            .upsert_media(&Media {
                id: 2,
                title_english: Some("Actual series".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        library::bind_path(&state.db, self.profile.0.to_str().unwrap(), 1, -11).unwrap();
        library::bind_path(&state.db, path.to_str().unwrap(), 2, -10).unwrap();
        let old = self.file_sample(&path);
        assert_eq!((old.media_id, old.episode), (Some(1), Some(2)));
        old
    }

    fn activate_file_owner(&self) {
        let state = self.core.state();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(23),
                media_id: 2,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        state.refresh_matchers();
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

fn progress_responses(id: i64) -> Vec<(u16, Value)> {
    let remote = |progress| json!({"id":id,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0});
    vec![
        (
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":remote(1)}}}),
        ),
        (200, json!({"data":{"SaveMediaListEntry":remote(2)}})),
    ]
}

async fn qualify(f: &Fixture, work: &PlaybackWork, sample: TickInfo) -> Option<ActiveTrack> {
    let mut active = None;
    f.tick_sample(work, &mut active, Some(sample.clone()))
        .await
        .unwrap();
    active.as_mut().unwrap().accumulated = Duration::from_secs(60);
    f.tick_sample(work, &mut active, Some(sample))
        .await
        .unwrap();
    active
}

async fn request(requests: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap()
}

fn sync_responses(id: i64, progress: i64) -> Vec<(u16, Value)> {
    vec![
        (
            200,
            json!({"data":{"MediaListCollection":{"user":{"id":7},"hasNextChunk":false,"lists":[{"entries":[{
                "id":id,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0
            }]}]}}}),
        ),
        (200, json!({"data":{"Viewer":{"id":7,"name":"Fixture"}}})),
    ]
}

#[tokio::test]
async fn automatic_update_waiting_for_list_sync_stays_with_original_entry() {
    for (id, progress) in [(23, 1), (22, 1), (23, 2), (22, 2)] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        std::fs::write(f.sample().location, []).unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut responses = sync_responses(id, progress);
        responses.extend(progress_responses(id));
        let (mut api, mut requests) =
            crate::anilist::mock_api_gated(responses, Some(gate.clone())).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let core = f.core.clone();
        let sync = tokio::spawn(async move { core.sync_my_list().await });
        assert!(request(&mut requests).await["query"]
            .as_str()
            .unwrap()
            .contains("MediaListCollection"));
        let work = PlaybackWork::default();
        let mut active = qualify(&f, &work, f.sample()).await;
        assert!(active.as_ref().unwrap().push.is_some());
        if progress == 2 {
            drop(active.take());
        }
        gate.add_permits(4);
        sync.await.unwrap().unwrap();
        work.wait_idle().await;
        assert!(request(&mut requests).await["query"]
            .as_str()
            .unwrap()
            .contains("Viewer"));
        let unchanged = id == 22;
        if progress == 1 {
            f.tick_sample(&work, &mut active, Some(f.sample()))
                .await
                .unwrap();
            work.wait_idle().await;
            assert_eq!(active.unwrap().incremented, unchanged);
        } else {
            work.join_retired(false).await;
        }
        assert_progress_requests(&mut requests, unchanged && progress == 1);
        let entry = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(
            (entry.id, entry.progress),
            (Some(id), if unchanged { 2 } else { progress })
        );
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(unchanged)
        );
    }
}

#[tokio::test]
async fn normal_quit_drains_automatic_preflight_and_dispatched_write() {
    for dispatched in [false, true] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        std::fs::write(f.sample().location, []).unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(usize::from(dispatched)));
        let (mut api, mut requests) =
            crate::anilist::mock_api_gated(progress_responses(22), Some(gate.clone())).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let work = PlaybackWork::default();
        let active = qualify(&f, &work, f.sample()).await;
        request(&mut requests).await;
        if dispatched {
            assert_eq!(request(&mut requests).await["variables"]["progress"], 2);
        }
        let origin = state.origin();
        f.core.begin_quit();
        assert!(state.origin_is_current(origin));
        assert!(f.core.login_with_token("other".into()).await.is_err());
        assert!(state.origin_is_current(origin));
        drop(active);
        let playback = PlaybackTask {
            cancel: tokio::sync::watch::channel(false).0,
            handle: None,
            work,
        };
        let drain = tokio::spawn(playback.shutdown());
        tokio::task::yield_now().await;
        assert!(!drain.is_finished());
        gate.add_permits(2);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 2);
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn detected_progress_captures_only_qualified_local_playback_before_stop() {
    for case in [
        "qualified",
        "offline",
        "rejected",
        "early",
        "stream",
        "manual",
        "stopped",
    ] {
        let f = Fixture::new();
        let state = f.core.state();
        original("off").save(&state.db).unwrap();
        let mut sample = f.sample();
        if case == "stream" {
            sample.location = "https://example.org/ep02.mkv".into();
        } else {
            std::fs::write(&sample.location, []).unwrap();
        }
        if case == "early" {
            sample.position_us = 20_000_000;
        }
        let mut responses = progress_responses(22);
        if case == "rejected" {
            responses[1] = (400, json!({"errors":[{"status":400,"message":"Rejected"}]}));
        } else if case == "offline" {
            responses[1] = (503, json!({"errors":[{"status":503,"message":"Offline"}]}));
        }
        let (mut api, mut requests) = crate::anilist::mock_api(responses).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let work = PlaybackWork::default();
        let mut active = qualify(&f, &work, sample).await;
        assert!(state.retained_tracking_prompt().is_none());
        let identity = crate::EntryIdentity::Remote(22);
        if case == "stopped" {
            f.tick_sample(&work, &mut active, None).await.unwrap();
        }
        let save = f
            .core
            .set_detected_progress(1, 2, 1, Some(7), identity.clone());
        f.tick_sample(&work, &mut active, None).await.unwrap();
        let result = if case == "manual" {
            f.core.set_list_progress(1, 2, 1, Some(7), identity).await
        } else {
            save.await
        };
        assert_eq!(result.is_ok(), case != "rejected", "{case}: {result:?}");
        assert_progress_requests(&mut requests, true);
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(matches!(case, "qualified" | "offline")),
            "{case}"
        );
    }
}

#[tokio::test]
async fn detected_progress_already_reached_records_only_the_original_entry() {
    for (sync, id, progress) in [
        (false, 22, 2),
        (true, 22, 3),
        (false, 23, 2),
        (false, 22, 0),
    ] {
        let f = Fixture::new();
        let state = f.core.state();
        original("off").save(&state.db).unwrap();
        std::fs::write(f.sample().location, []).unwrap();
        let responses = if sync {
            sync_responses(id, progress)
        } else {
            vec![(
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":{
                    "id":id,"mediaId":1,"status":"CURRENT","progress":progress,"repeat":0,"score":0
                }}}}),
            )]
        };
        let (mut api, mut requests) = crate::anilist::mock_api(responses).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let work = PlaybackWork::default();
        let mut active = qualify(&f, &work, f.sample()).await;
        let save = f
            .core
            .set_detected_progress(1, 2, 1, Some(7), crate::EntryIdentity::Remote(22));
        f.tick_sample(&work, &mut active, None).await.unwrap();
        if sync {
            f.core.sync_my_list().await.unwrap();
        }
        let ControlFlow::Break(entry) = save.await.unwrap() else {
            panic!("expected refreshed progress");
        };
        assert_eq!((entry.id, entry.progress), (Some(id), progress));
        for _ in 0..if sync { 2 } else { 1 } {
            let query = requests.try_recv().unwrap();
            assert!(!query["query"]
                .as_str()
                .unwrap()
                .contains("SaveMediaListEntry"));
        }
        assert!(requests.try_recv().is_err());
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(id == 22 && progress >= 2)
        );
    }
}

#[tokio::test]
async fn shared_title_blocks_a_contradictory_player_source_but_accepts_a_matching_alias() {
    let f = Fixture::new();
    let state = f.core.state();
    original("auto").save(&state.db).unwrap();
    let mut requests = mock_progress_advance(&f).await;
    let mut entry = state.db.get_entry(1).unwrap().unwrap();
    for (id, english, romaji) in [
        (1, "Controlled series", Some("Real name")),
        (2, "Controlled series", None),
        (3, "A much longer unrelated title", None),
    ] {
        state
            .db
            .upsert_media(&Media {
                id,
                title_english: Some(english.into()),
                title_romaji: romaji.map(String::from),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        entry.id = Some(21 + id);
        entry.media_id = id;
        state.db.upsert_entry(&entry).unwrap();
    }
    state.refresh_matchers();
    let work = PlaybackWork::default();
    let matchers = state.matchers.lock().clone();
    let mut cache = RecognitionCache::default();
    let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
    let shared = "Controlled series E02";
    let unrelated = "A much longer unrelated title E02";
    for (title, file, accepted) in [
        (shared, unrelated, false),
        (unrelated, shared, false),
        ("Real name E02", shared, true),
    ] {
        let mut info = f.sample();
        info.title = title.into();
        let filename = format!("{file}.mkv");
        info.location = f.profile.0.join(&filename).to_str().unwrap().into();
        std::fs::write(&info.location, []).unwrap();
        let result = matches.match_playing(title, &info.location);
        assert_eq!(result.is_err(), !accepted, "{title} / {file}");
        let matched = result.ok().flatten();
        info.media_id = matched.map(|(m, _)| m.media_id);
        info.episode = matched.and_then(|(m, b)| playing_episode(m, title, &filename, b));
        assert_eq!(info.media_id, accepted.then_some(1));
        let active = qualify(&f, &work, info).await;
        work.wait_idle().await;
        assert_eq!(active.unwrap().push.is_some(), accepted);
        assert_progress_requests(&mut requests, accepted);
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(accepted)
        );
        assert!(state.db.pending(7).unwrap().is_empty());
    }
}

#[tokio::test]
async fn shared_title_needs_a_binding_before_automatic_playback() {
    for other in [2, 3] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        let mut requests = mock_progress_advance(&f).await;
        let sample = f.sample();
        std::fs::write(&sample.location, []).unwrap();
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        if other == 3 {
            state.db.delete_entry(1).unwrap();
        }
        state
            .db
            .upsert_media(&Media {
                id: other,
                title_english: Some("Controlled series".into()),
                title_romaji: Some("Another name".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        entry.media_id = other;
        entry.id = Some(23);
        state.db.upsert_entry(&entry).unwrap();
        if other == 3 {
            entry.media_id = 1;
            entry.id = Some(22);
            state.db.upsert_entry(&entry).unwrap();
        }
        state.refresh_matchers();
        let work = PlaybackWork::default();
        let matchers = state.matchers.lock().clone();
        assert_eq!(
            recognize_title(&matchers, "Another name E02", "")
                .unwrap()
                .unwrap()
                .media_id,
            other
        );
        for bound in [false, true] {
            if bound {
                f.core
                    .bind_library_path(
                        sample.location.clone(),
                        1,
                        None,
                        library::LibraryBindingScope::File,
                    )
                    .await
                    .unwrap();
            }
            let mut cache = RecognitionCache::default();
            let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
            let mut info = sample.clone();
            let result = matches.match_playing(&info.title, &info.location);
            assert_eq!(result.is_err(), !bound);
            let matched = result.ok().flatten();
            info.media_id = matched.map(|(m, _)| m.media_id);
            info.episode =
                matched.and_then(|(m, b)| playing_episode(m, &info.title, "episode02.mkv", b));
            let active = qualify(&f, &work, info).await;
            work.wait_idle().await;
            assert_eq!(active.unwrap().push.is_some(), bound);
            assert_progress_requests(&mut requests, bound);
            assert_eq!(
                state.db.watch_history(7, 10, None).unwrap().len(),
                usize::from(bound)
            );
            assert_eq!(state.db.get_entry(other).unwrap().unwrap().progress, 1);
        }
    }
}

async fn mock_progress_advance(f: &Fixture) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
    let (mut api, requests) = crate::anilist::mock_api(progress_responses(22)).await;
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
async fn file_numbering_uses_the_saved_alias_for_scan_canonical_mpris_and_paired_ipc() {
    for (paired, legacy) in [(false, false), (true, false), (false, true)] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        let mut requests = mock_progress_advance(&f).await;
        let folder = f.profile.0.join("library");
        std::fs::create_dir(&folder).unwrap();
        let target = folder.join("Episode 15.mkv");
        let alias = f.profile.0.join("Episode 13.mkv");
        std::fs::write(&target, []).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        f.core
            .add_library_folder(folder.to_str().unwrap().into())
            .await
            .unwrap();
        if legacy {
            library::bind_path(&state.db, alias.to_str().unwrap(), 1, -12).unwrap();
        } else {
            f.core
                .bind_library_path(
                    alias.to_str().unwrap().into(),
                    1,
                    Some(-12),
                    library::LibraryBindingScope::File,
                )
                .await
                .unwrap();
        }
        let scan = f.core.scan_library().await.unwrap();
        assert_eq!(scan.files.len(), 1);
        assert_eq!(
            (scan.files[0].media_id, scan.files[0].episode),
            (Some(1), Some(1))
        );

        let mut sample = f.file_sample(&target);
        assert_eq!(sample.episode, Some(1));
        if paired {
            let matchers = state.matchers.lock().clone();
            let mut cache = RecognitionCache::default();
            let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
            sample.process_id = Some(8);
            let mut ipc = f.file_sample(&alias);
            ipc.location = alias.to_str().unwrap().into();
            ipc.process_id = sample.process_id;
            ipc.mpv_endpoint = Some("fixture-socket".into());
            sample = preferred_linux_source(vec![sample], vec![ipc], &matches, None).unwrap();
            assert_eq!(sample.episode, Some(1));
        }
        let work = PlaybackWork::default();
        let _active = qualify(&f, &work, sample).await;
        work.wait_idle().await;
        assert_progress_requests(&mut requests, false);
        let history = state.db.watch_history(7, 10, None).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!((history[0].media_id, history[0].episode), (1, 1));
    }
}

#[tokio::test]
async fn file_bindings_check_player_metadata_before_tracking() {
    for (filename, total, offset, title, expected) in [
        ("feature.mkv", 1, 0, "Controlled series Preview", None),
        ("feature.mkv", 1, 0, "Controlled series", Some(1)),
        ("feature.mkv", 1, 0, "Controlled series Episode 02", None),
        ("Controlled series - 01.mkv", 1, 0, "Episode 02", None),
        ("Controlled series - 01.mkv", 1, 0, "Episode 01", Some(1)),
        ("Controlled series - 02.mkv", 1, 0, "Episode 01", None),
        ("clip.mkv", 12, -12, "Controlled series Episode 14", Some(2)),
        ("Episode 14.mkv", 12, -12, "Controlled series Preview", None),
        ("Preview.mkv", 12, 0, "Controlled series Episode 02", None),
    ] {
        let f = Fixture::new();
        let state = f.core.state();
        state
            .db
            .upsert_media(&Media {
                id: 1,
                title_english: Some("Controlled series".into()),
                episodes: Some(total),
                ..Default::default()
            })
            .unwrap();
        state.refresh_matchers();
        let path = f.profile.0.join(filename);
        std::fs::write(&path, []).unwrap();
        f.core
            .bind_library_path(
                path.to_str().unwrap().into(),
                1,
                Some(offset),
                library::LibraryBindingScope::File,
            )
            .await
            .unwrap();
        let mut cache = RecognitionCache::default();
        let matchers = state.matchers.lock().clone();
        let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let (matched, binding) = matches.match_playing(title, url.as_str()).unwrap().unwrap();
        let episode = playing_episode(matched, title, &basename(url.as_str()), binding);
        assert_eq!(episode, expected, "{filename} / {title}");
        if expected.is_none() {
            let mut entry = state.db.get_entry(1).unwrap().unwrap();
            entry.progress = 0;
            state.db.upsert_entry(&entry).unwrap();
            original("auto").save(&state.db).unwrap();
            let mut requests = mock_progress_advance(&f).await;
            let work = PlaybackWork::default();
            let info = TickInfo {
                location: url.into(),
                title: title.into(),
                episode,
                ..f.sample()
            };
            let active = qualify(&f, &work, info).await.unwrap();
            work.wait_idle().await;
            assert!(active.push.is_none());
            assert_progress_requests(&mut requests, false);
            assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 0);
        }
    }
}

#[tokio::test]
async fn corrected_numbering_invalidates_a_probe_and_an_automatic_preflight() {
    use library::LibraryBindingScope::File;

    for preflight in [None, Some(200), Some(503)] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        let path = f.profile.0.join("Episode 13.mkv");
        std::fs::write(&path, []).unwrap();
        let bind = |offset| {
            f.core
                .bind_library_path(path.to_str().unwrap().into(), 1, Some(offset), File)
        };
        bind(-10).await.unwrap();
        let old = f.file_sample(&path);
        assert_eq!(old.episode, Some(3));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut responses = progress_responses(22);
        if preflight == Some(503) {
            responses[0] = (503, json!({"errors":[{"status":503,"message":"Offline"}]}));
        }
        let (mut api, mut requests) =
            crate::anilist::mock_api_gated(responses, Some(gate.clone())).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let work = PlaybackWork::default();
        let mut active = None;
        f.tick_sample(&work, &mut active, Some(old.clone()))
            .await
            .unwrap();
        active.as_mut().unwrap().accumulated = Duration::from_secs(60);
        let probe = f.tick_sample(&work, &mut active, Some(old));
        if preflight.is_some() {
            probe.await.unwrap();
            assert_eq!(request(&mut requests).await["variables"]["mediaId"], 1);
            bind(-12).await.unwrap();
        } else {
            // Queue the edit first, then start probing before either can take entry_lock.
            let guard = state.entry_lock.lock().await;
            let (edited, ticked, ()) =
                tokio::join!(biased; bind(-12), probe, async { drop(guard) });
            edited.unwrap();
            ticked.unwrap();
            assert!(active.is_none());
        }
        gate.add_permits(2);
        tokio::time::timeout(Duration::from_secs(5), work.wait_idle())
            .await
            .unwrap();
        assert_progress_requests(&mut requests, false);
        assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 1);
        let corrected = f.file_sample(&path);
        assert_eq!(corrected.episode, Some(1));
        f.tick_sample(&work, &mut active, Some(corrected))
            .await
            .unwrap();
        assert_eq!(active.unwrap().key.episode, Some(1));
    }
}

#[tokio::test]
async fn reactivated_owner_invalidates_an_inflight_playback_probe() {
    let f = Fixture::new();
    let state = f.core.state();
    let old = f.folder_fallback();
    let work = PlaybackWork::default();
    let mut active = None;
    let guard = state.entry_lock.lock().await;
    let (ticked, ()) = tokio::join!(biased; f.tick_sample(&work, &mut active, Some(old)), async {
        f.activate_file_owner();
        drop(guard);
    });
    ticked.unwrap();
    assert!(active.is_none());
}

#[tokio::test]
async fn sync_reactivating_a_file_owner_rejects_a_qualified_folder_match() {
    let f = Fixture::new();
    let state = f.core.state();
    original("auto").save(&state.db).unwrap();
    let old = f.folder_fallback();
    let path = video_path(&old.location).unwrap();
    let revision = library::binding_revision(&state.db).unwrap();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let mut responses = sync_responses(22, 1);
    responses[0].1["data"]["MediaListCollection"]["lists"][0]["entries"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id":23, "mediaId":2,"status":"CURRENT","progress":1,"repeat":0,"score":0
        }));
    responses.extend(progress_responses(22));
    let (mut api, mut requests) =
        crate::anilist::mock_api_gated(responses, Some(gate.clone())).await;
    api.record_viewer(7);
    *state.anilist.lock() = api;
    let core = f.core.clone();
    let sync = tokio::spawn(async move { core.sync_my_list().await });
    assert!(request(&mut requests).await["query"]
        .as_str()
        .unwrap()
        .contains("MediaListCollection"));
    let work = PlaybackWork::default();
    let mut active = qualify(&f, &work, old).await;
    assert!(active.as_ref().unwrap().push.is_some());
    f.tick_sample(&work, &mut active, None).await.unwrap();
    gate.add_permits(4);
    sync.await.unwrap().unwrap();
    work.join_retired(false).await;
    assert!(request(&mut requests).await["query"]
        .as_str()
        .unwrap()
        .contains("Viewer"));
    assert_eq!(library::binding_revision(&state.db).unwrap(), revision);
    let fresh = f.file_sample(&path);
    assert_eq!((fresh.media_id, fresh.episode), (Some(2), Some(3)));
    assert_progress_requests(&mut requests, false);
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 1);
    assert!(state.db.pending(7).unwrap().is_empty());
    assert!(state.db.watch_history(7, 10, None).unwrap().is_empty());
}

#[tokio::test]
async fn stopped_playback_rechecks_only_the_affected_match_during_preflight() {
    for unrelated in [true, false] {
        let f = Fixture::new();
        let state = f.core.state();
        original("auto").save(&state.db).unwrap();
        let old = f.folder_fallback();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (mut api, mut requests) =
            crate::anilist::mock_api_gated(progress_responses(22), Some(gate.clone())).await;
        api.record_viewer(7);
        *state.anilist.lock() = api;
        let work = PlaybackWork::default();
        let mut active = qualify(&f, &work, old).await;
        assert_eq!(request(&mut requests).await["variables"]["mediaId"], 1);
        f.tick_sample(&work, &mut active, None).await.unwrap();
        if unrelated {
            let other = f.profile.0.join("Episode 14.mkv");
            std::fs::write(&other, []).unwrap();
            f.core
                .bind_library_path(
                    other.to_str().unwrap().into(),
                    1,
                    Some(-12),
                    library::LibraryBindingScope::File,
                )
                .await
                .unwrap();
        } else {
            let _write = state.entry_lock.lock().await;
            f.activate_file_owner();
        }
        gate.add_permits(2);
        work.join_retired(false).await;
        if unrelated {
            let write = requests
                .try_recv()
                .expect("unrelated edit must preserve the qualified write");
            assert_eq!(write["variables"]["id"], 22);
            assert_eq!(write["variables"]["progress"], 2);
        }
        assert!(requests.try_recv().is_err());
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().progress,
            if unrelated { 2 } else { 1 }
        );
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(unrelated)
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unrelated_edit_preserves_paired_evidence_after_the_player_stops() {
    let f = Fixture::new();
    let state = f.core.state();
    original("auto").save(&state.db).unwrap();
    let mut requests = mock_progress_advance(&f).await;
    let mut session = f.sample();
    session.title = "Controlled series".into();
    session.location.clear();
    session.episode = None;
    session.process_id = Some(8);
    let mut ipc = f.sample();
    ipc.location = f.profile.0.join("clip.mkv").to_str().unwrap().into();
    std::fs::write(&ipc.location, []).unwrap();
    ipc.process_id = session.process_id;
    ipc.title = "Episode 02".into();
    ipc.media_id = None;
    ipc.episode = None;
    ipc.matched_title = None;
    let matchers = state.matchers.lock().clone();
    let mut cache = RecognitionCache::default();
    let matches = PlaybackMatches::new(&state.db, &matchers, &mut cache);
    let selected = preferred_linux_source(vec![session], vec![ipc], &matches, None).unwrap();
    assert_eq!((selected.media_id, selected.episode), (Some(1), Some(2)));
    let remote = state.remote_lock.lock().await;
    let work = PlaybackWork::default();
    let mut active = qualify(&f, &work, selected).await;
    f.tick_sample(&work, &mut active, None).await.unwrap();
    let other = f.profile.0.join("Episode 14.mkv");
    std::fs::write(&other, []).unwrap();
    f.core
        .bind_library_path(
            other.to_str().unwrap().into(),
            1,
            Some(-12),
            library::LibraryBindingScope::File,
        )
        .await
        .unwrap();
    drop(remote);
    work.join_retired(false).await;
    assert_progress_requests(&mut requests, true);
    assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn paired_exact_titles_must_agree_unless_manually_bound() {
    let controlled = "Controlled series - Episode 02";
    let other = "Actual series - Episode 02";
    for has_url in [false, true] {
        for (mpris, ipc, id) in [(controlled, other, 2), (other, controlled, 1)] {
            check_paired_mpris_recognition(
                mpris,
                &[(
                    "Episode 02.mkv",
                    ipc,
                    has_url,
                    (Some(id), false),
                    (None, None),
                )],
                false,
            )
            .await;
        }
        check_paired_mpris_recognition(
            controlled,
            &[
                (
                    "Episode 02.mkv",
                    other,
                    has_url,
                    (Some(1), false),
                    (Some(1), Some(2)),
                ),
                (
                    "clip.mkv",
                    controlled,
                    has_url,
                    (Some(1), false),
                    (Some(1), Some(2)),
                ),
            ],
            true,
        )
        .await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn paired_mpris_distinguishes_excluded_episodes_from_a_plain_title() {
    for (title, episode) in [
        ("Controlled series - NCOP 01", None),
        ("Controlled series - NCED 01", None),
        ("Controlled series - Special 01", None),
        ("Controlled series - Episode 01 and Episode 03", None),
        ("Controlled series", Some(2)),
    ] {
        for has_url in [false, true] {
            check_paired_mpris_recognition(
                title,
                &[(
                    "clip.mkv",
                    "Controlled series - Episode 02",
                    has_url,
                    (Some(1), false),
                    (Some(1), episode),
                )],
                false,
            )
            .await;
        }
    }
    check_paired_mpris_recognition(
        "Controlled series Preview",
        &[(
            "Episode 02.mkv",
            "Controlled series - Episode 02",
            false,
            (Some(1), false),
            (Some(1), None),
        )],
        true,
    )
    .await;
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
async fn check_paired_mpris_recognition(
    mpris_title: &str,
    cases: &[PairedSample<'_>],
    bound: bool,
) {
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
        if bound {
            f.core
                .bind_library_path(
                    path.to_str().unwrap().into(),
                    1,
                    None,
                    library::LibraryBindingScope::File,
                )
                .await
                .unwrap();
        }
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
                    path: path.to_str().unwrap().into(),
                    media_title: ipc_title.into(),
                    filename: filename.into(),
                    duration_us: 100_000_000,
                    position_us: position * 1_000_000,
                    rate: Some(1.0),
                },
            );
            assert_eq!((ipc.media_id, ipc.recognition_conflict), ipc_match);
            let mut alias = ipc.clone();
            alias.mpv_endpoint = Some("default-socket".into());
            let selected =
                preferred_linux_source(vec![session], vec![ipc, alias], &matches, None).unwrap();
            assert_eq!(selected.position_us, position * 1_000_000);
            assert_eq!(selected.recognition_conflict, expected.0.is_none());
            f.tick_sample(&work, &mut active, Some(selected))
                .await
                .unwrap();
        }
        assert_eq!(
            cache.recognitions,
            if bound {
                usize::from(!session_has_url)
            } else {
                3
            }
        );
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
