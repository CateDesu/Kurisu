use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{EntityInputHandler, TestAppContext};
use kurisu_core::models::{ListEntry, Media, User};
use kurisu_core::{Core, Event, EventKind, Platform};

use super::my_list::MyListSlot;
use super::{BarrierAction, CloseIntent, Route, Workspace, now_seconds};

#[path = "auth_tests.rs"]
mod auth_tests;

#[cfg(feature = "fixture-runtime")]
#[path = "prompt_restore_tests.rs"]
pub(super) mod prompt_restore_tests;

#[gpui::test]
fn long_detail_keeps_banner_height(cx: &mut TestAppContext) {
    let (core, _runtime, _dir) = fixture();
    let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
    workspace.update_in(cx, |workspace, _, cx| {
        workspace.profile = Some(User {
            id: 47,
            ..Default::default()
        });
        workspace.route = Route::Anime(9);
        workspace.detail.detail = Some(kurisu_core::models::MediaDetail {
            media: Media {
                id: 9,
                title_english: Some("Synthetic detail".into()),
                banner_image: Some("https://example.invalid/banner.png".into()),
                description: Some("A long description.\n".repeat(100)),
                ..Default::default()
            },
            relations: vec![],
            characters: vec![],
            staff: vec![],
            cached_at: None,
            warning: None,
            unavailable_sections: vec![],
        });
        cx.notify();
    });
    cx.run_until_parked();
    let height = cx.update(|window, _| {
        if f32::from(window.viewport_size().width) <= 960. {
            160.
        } else {
            192.
        }
    });
    assert_eq!(
        cx.debug_bounds("detail-banner").unwrap().size.height,
        gpui::px(height)
    );
}

pub(super) struct TestPlatform;

impl Platform for TestPlatform {
    fn open_url(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn open_path(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
    fn reveal_path(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

pub(super) struct FixtureDir(pub(super) PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl FixtureDir {
    pub(super) fn open_core(&self, runtime: &tokio::runtime::Runtime) -> Core {
        Core::open(
            self.0.clone(),
            runtime.handle().clone(),
            Arc::new(TestPlatform),
        )
        .unwrap()
    }
}

fn profile_fixture() -> (tokio::runtime::Runtime, FixtureDir) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let dir = loop {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kurisu-native-workspace-{}-{sequence}",
            std::process::id()
        ));
        match builder.create(&path) {
            Ok(()) => break FixtureDir(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create workspace fixture: {error}"),
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    (runtime, dir)
}

pub(super) fn database_fixture() -> (FixtureDir, tokio::runtime::Runtime, kurisu_core::Db) {
    let (runtime, dir) = profile_fixture();
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    (dir, runtime, db)
}

pub(super) fn fixture() -> (Core, tokio::runtime::Runtime, FixtureDir) {
    fixture_with_platform(Arc::new(TestPlatform))
}

fn fixture_with_platform(
    platform: Arc<dyn Platform>,
) -> (Core, tokio::runtime::Runtime, FixtureDir) {
    let (runtime, dir) = profile_fixture();
    let core = Core::open(dir.0.clone(), runtime.handle().clone(), platform).unwrap();
    (core, runtime, dir)
}

pub(super) fn settle(cx: &mut TestAppContext, runtime: &tokio::runtime::Runtime) {
    for _ in 0..16 {
        cx.run_until_parked();
        runtime.block_on(async { tokio::task::yield_now().await });
    }
}

pub(super) fn accessible_button(
    cx: &gpui::VisualTestContext,
    label: &str,
) -> gpui::accesskit::NodeId {
    cx.run_until_parked();
    cx.take_accessibility_tree_update()
        .unwrap()
        .nodes
        .into_iter()
        .rev()
        .find_map(|(id, node)| {
            (node.label() == Some(label)
                && !node.is_hidden()
                && node.supports_action(gpui::AccessibleAction::Click))
            .then_some(id)
        })
        .unwrap_or_else(|| panic!("Missing {label}"))
}

pub(super) fn click_button(cx: &gpui::VisualTestContext, target_node: gpui::accesskit::NodeId) {
    cx.simulate_accessibility_action(gpui::accesskit::ActionRequest {
        action: gpui::AccessibleAction::Click,
        target_tree: gpui::accesskit::TreeId::ROOT,
        target_node,
        data: None,
    });
}

pub(super) fn update_fixture() -> kurisu_core::models::UpdateInfo {
    serde_json::from_value(serde_json::json!({
        "available": true,
        "can_install": true,
        "restart_pending": false,
        "version": "2.0.0",
        "tag": "v2.0.0",
        "current": "1.0.0.77",
        "html_url": "https://example.invalid/release",
        "body": "Synthetic release"
    }))
    .unwrap()
}

pub(super) fn tracking_fixture(episode: i64) -> kurisu_core::models::TrackingPrompt {
    kurisu_core::models::TrackingPrompt {
        media_id: 9,
        episode,
        title: "Synthetic".into(),
        raw_title: format!("Synthetic {episode}"),
        progress: 3,
    }
}

fn calendar_choice_survives_account_reset(cx: &mut TestAppContext, reject: bool) {
    let (core, runtime, dir) = fixture();
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    db.set_setting("native_preference:kurisu.cal.mine", "1")
        .unwrap();
    let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core.clone(), window, cx));
    let wait_for_preferences = |cx: &mut gpui::VisualTestContext| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while workspace.read_with(cx, |w, _| {
            w.preference_has_work() && w.preference_error().is_none()
        }) {
            assert!(
                Instant::now() < deadline,
                "Preference writes did not settle"
            );
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            cx.run_until_parked();
        }
    };
    settle(cx, &runtime);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.set_profile(
            Some(User {
                id: 47,
                ..Default::default()
            }),
            window,
            cx,
        );
        workspace.navigate(Route::Calendar, window, cx);
    });
    settle(cx, &runtime);
    if reject {
        db.0.lock()
            .execute_batch(
                "CREATE TRIGGER fail_calendar BEFORE INSERT ON settings
            WHEN NEW.key = 'native_preference:kurisu.cal.mine'
            BEGIN SELECT RAISE(FAIL, 'calendar storage failure'); END;",
            )
            .unwrap();
    }
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.set_calendar_filter(false, window, cx);
        assert!(workspace.preference_has_work());
    });
    if reject {
        wait_for_preferences(cx);
        workspace.read_with(cx, |workspace, _| {
            assert!(workspace.preference_error().is_some());
        });
    }
    workspace.update_in(cx, |workspace, window, cx| {
        workspace
            .calendar
            .items
            .push(kurisu_core::models::AiringItem {
                media: Media {
                    id: 9,
                    ..Default::default()
                },
                episode: 1,
                airing_at: now_seconds(),
            });
        workspace.refresh_calendar_visible();
        assert_eq!(workspace.calendar.visible.len(), 1);
        workspace.set_profile(
            Some(User {
                id: 48,
                ..Default::default()
            }),
            window,
            cx,
        );
        assert!(!workspace.calendar.watching_only);
        assert!(workspace.calendar.preference_loaded);
        assert!(workspace.calendar.items.is_empty());
        assert!(workspace.calendar.visible.is_empty());
        workspace.request_close(CloseIntent::Quit, window, cx);
        assert!(workspace.barrier.is_some());
        workspace.cancel_barrier(window, cx);
    });
    if reject {
        assert_eq!(
            db.get_setting("native_preference:kurisu.cal.mine")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        db.0.lock()
            .execute_batch("DROP TRIGGER fail_calendar;")
            .unwrap();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.retry_preferences(window, cx);
        });
    }
    wait_for_preferences(cx);
    workspace.update_in(cx, |workspace, window, cx| {
        assert!(
            !workspace.preference_has_work(),
            "Active preference: {:?}, save error: {:?}",
            workspace.preference_active,
            workspace.preference_error(),
        );
        assert!(workspace.preference_error().is_none());
        workspace.navigate(Route::MyList, window, cx);
        workspace.navigate(Route::Calendar, window, cx);
    });
    settle(cx, &runtime);
    workspace.read_with(cx, |workspace, _| {
        assert!(!workspace.calendar.watching_only);
    });
    assert_eq!(
        runtime
            .block_on(core.get_preference("kurisu.cal.mine".into()))
            .unwrap()
            .as_deref(),
        Some("0")
    );
}

#[gpui::test]
fn calendar_choice_survives_account_reset_and_retry(cx: &mut TestAppContext) {
    for reject in [false, true] {
        calendar_choice_survives_account_reset(cx, reject);
    }
}

#[gpui::test]
fn episode_event_reconciles_open_views_from_the_current_account_cache(cx: &mut TestAppContext) {
    let (first, runtime, dir) = fixture();
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    let user = User {
        id: 7,
        offline: true,
        ..Default::default()
    };
    db.replace_account("synthetic-token", &user).unwrap();
    let media = Media {
        id: 9,
        title_english: Some("Episode total fixture".into()),
        episodes: Some(12),
        ..Default::default()
    };
    let before = ListEntry {
        media_id: 9,
        status: "CURRENT".into(),
        progress: 3,
        media: Some(media.clone()),
        ..Default::default()
    };
    db.upsert_media(&Media {
        episodes: Some(14),
        ..media.clone()
    })
    .unwrap();
    db.upsert_entry(&ListEntry {
        progress: 14,
        status: "COMPLETED".into(),
        ..before.clone()
    })
    .unwrap();
    drop(first);
    let core = dir.open_core(&runtime);
    let (workspace, cx) = cx
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    workspace.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.restoring_session = false;
        w.list.replace(vec![before.clone()], 0);
        w.route = Route::Anime(9);
        w.detail.start(9);
        w.detail.detail = Some(kurisu_core::models::MediaDetail {
            media: Media {
                description: Some("Full synopsis".into()),
                ..media.clone()
            },
            characters: vec![],
            relations: vec![],
            staff: vec![],
            cached_at: None,
            warning: None,
            unavailable_sections: vec![],
        });
        w.search.results.push(media);
        w.open_editor(9, win, cx);
        w.cancel_reads("editor-recs");
        w.editor.as_mut().unwrap().choose_status("COMPLETED");
        let inputs = w.editor_inputs.as_ref().unwrap();
        inputs
            .progress
            .update(cx, |input, cx| input.set_value("12", cx));
        inputs
            .notes
            .update(cx, |input, cx| input.set_value("Keep this draft", cx));
        let mut event = Event {
            generation: w.generation,
            account_id: Some(8),
            prompt_id: None,
            kind: EventKind::EpisodeUpdated(before),
        };
        w.handle_event(event.clone(), win, cx);
        assert!(!w.list_refresh_queued);
        event.account_id = Some(7);
        w.handle_event(event, win, cx);
        assert!(w.list_refresh_queued);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    workspace.update_in(cx, |w, win, cx| {
        w.queue_list_refresh(Some(vec![17]), win, cx)
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    settle(cx, &runtime);
    workspace.read_with(cx, |w, app| {
        let detail = &w.detail.detail.as_ref().unwrap().media;
        assert_eq!(detail.episodes, Some(14));
        assert_eq!(detail.description.as_deref(), Some("Full synopsis"));
        assert_eq!(w.detail.entry.as_ref().unwrap().progress, 14);
        assert_eq!(
            w.entry_for_edit(9).unwrap().media.unwrap().episodes,
            Some(14)
        );
        assert_eq!(w.search.results[0].episodes, Some(14));
        assert_eq!(w.editor.as_ref().unwrap().total(), Some(14));
        let inputs = w.editor_inputs.as_ref().unwrap();
        assert_eq!(inputs.progress.read(app).value(), "14");
        assert_eq!(inputs.notes.read(app).value(), "Keep this draft");
        assert!(!w.read_aborts.contains_key("detail"));
    });
}

#[gpui::test]
fn my_list_navigation_restores_header_and_media_anchors(cx: &mut TestAppContext) {
    let (core, _runtime, _dir) = fixture();
    let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
    workspace.update_in(cx, |workspace, _, cx| {
        workspace.profile = Some(User {
            id: 47,
            ..Default::default()
        });
        workspace.list.replace(
            (1..=30)
                .map(|id| ListEntry {
                    media_id: id,
                    status: "CURRENT".into(),
                    media: Some(Media {
                        id,
                        title_english: Some(format!("Series {id:02}")),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .collect(),
            0,
        );
        workspace.list.synced_at = Some(now_seconds());
        workspace.reset_list_widget();
        cx.notify();
    });
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.list_widget.scroll_to(gpui::ListOffset {
            item_ix: 0,
            offset_in_item: gpui::px(35.),
        });
        workspace.navigate(Route::Search, window, cx);
        workspace.list_widget.scroll_to(gpui::ListOffset::default());
        workspace.back(window, cx);
        assert_eq!(workspace.list_widget.logical_scroll_top().item_ix, 0);
        assert_eq!(
            workspace.list_widget.logical_scroll_top().offset_in_item,
            gpui::px(35.)
        );

        workspace.list_widget.scroll_to(gpui::ListOffset {
            item_ix: MyListSlot::item_ix(12),
            offset_in_item: gpui::px(9.),
        });
        workspace.navigate(Route::Search, window, cx);
        workspace.list_widget.scroll_to(gpui::ListOffset::default());
        workspace.back(window, cx);
        let top = workspace.list_widget.logical_scroll_top();
        assert_eq!(workspace.list.visible()[top.item_ix - 1], 13);
        assert_eq!(top.offset_in_item, gpui::px(9.));
    });
}

#[gpui::test]
fn library_add_folder_and_watching_update_button_respect_busy_and_close_fences(
    cx: &mut TestAppContext,
) {
    let (core, runtime, dir) = fixture();
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    db.replace_account(
        "synthetic-token",
        &User {
            id: 7,
            name: "Saved".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.upsert_media(&Media {
        id: 9,
        title_english: Some("Steins;Gate".into()),
        episodes: Some(24),
        ..Default::default()
    })
    .unwrap();
    db.upsert_entry(&ListEntry {
        id: Some(90),
        media_id: 9,
        status: "CURRENT".into(),
        progress: 2,
        ..Default::default()
    })
    .unwrap();
    drop(core);
    let core = dir.open_core(&runtime);
    let folder = dir.0.join("anime");
    std::fs::create_dir(&folder).unwrap();
    let (workspace, cx) =
        cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(900.)));
    settle(cx, &runtime);

    workspace.update_in(cx, |w, win, cx| {
        w.restoring_session = false;
        w.set_profile(
            Some(User {
                id: 7,
                offline: true,
                ..Default::default()
            }),
            win,
            cx,
        );
        w.auth_busy = true;
        w.add_library_folder(folder.to_string_lossy().into_owned(), win, cx);
        assert_eq!(
            w.active_writes, 0,
            "add_library_folder admitted write during auth_busy"
        );
        w.auth_busy = false;
        w.update_busy = true;
        w.add_library_folder(folder.to_string_lossy().into_owned(), win, cx);
        assert_eq!(
            w.active_writes, 0,
            "add_library_folder admitted write during update_busy"
        );
        w.update_busy = false;

        w.now_playing = Some(kurisu_core::models::NowPlaying {
            active: true,
            player: "mpv".into(),
            title: "Steins;Gate".into(),
            matched: Some("Steins;Gate".into()),
            media_id: Some(9),
            episode: Some(3),
            position_us: 0,
            length_us: 1_000_000,
        });
        w.route = Route::Now;
        w.enter_watching(win, cx);
    });
    cx.simulate_accessibility_activation();
    let deadline = Instant::now() + Duration::from_secs(5);
    let open_btn = loop {
        settle(cx, &runtime);
        if let Some(tree) = cx.take_accessibility_tree_update()
            && let Some((_, button)) = tree.nodes.into_iter().find(|(_, node)| {
                node.role() == gpui::Role::Button && node.label() == Some("Update to Ep 3")
            })
        {
            break button;
        }
        assert!(
            Instant::now() < deadline,
            "watching update button before close"
        );
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    };
    assert!(!open_btn.is_disabled());

    workspace.update_in(cx, |w, win, cx| {
        w.request_close(CloseIntent::Quit, win, cx);
        assert!(w.close_ready);
    });
    cx.run_until_parked();
    let tree = cx.take_accessibility_tree_update().unwrap();
    assert!(
        tree.nodes
            .iter()
            .all(|(_, node)| node.label() != Some("Update to Ep 3") || node.is_hidden()),
        "watching update button stayed accessible during close"
    );
    cx.update(|win, _| win.remove_window());
    cx.run_until_parked();
    drop((workspace, runtime));
}

#[gpui::test]
fn cancel_failed_close_save_restores_editor_input(tc: &mut TestAppContext) {
    let (core, runtime, _dir) = fixture();
    let (view, cx) = tc.add_window_view(|win, cx| Workspace::new(core, win, cx));
    settle(cx, &runtime);
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(User {
            id: 7,
            offline: true,
            ..Default::default()
        });
        w.offline = true;
        w.list.replace(
            vec![ListEntry {
                media_id: 9,
                progress: 2,
                status: "CURRENT".into(),
                ..Default::default()
            }],
            0,
        );
        w.open_editor(9, win, cx);
        w.editor_inputs
            .as_ref()
            .unwrap()
            .progress
            .update(cx, |field, cx| {
                win.focus(&gpui::Focusable::focus_handle(field, cx), cx);
                field.replace_text_in_range(Some(0..1), "3", win, cx);
            });
        w.request_close(CloseIntent::Window, win, cx);
        assert_eq!(w.active_writes, 1);
    });
    settle(cx, &runtime);
    view.update_in(cx, |w, win, cx| {
        assert!(w.barrier_error.contains("Could not save entry"));
        w.cancel_barrier(win, cx);
        w.editor_inputs
            .as_ref()
            .unwrap()
            .progress
            .update(cx, |field, cx| {
                assert_eq!(field.value(), "3");
                win.focus(&gpui::Focusable::focus_handle(field, cx), cx);
                field.replace_text_in_range(Some(0..1), "4", win, cx);
                assert_eq!(field.value(), "4");
            });
    });
}

#[gpui::test]
fn quit_aborted_secondary_screen_reads_do_not_populate_errors(tc: &mut TestAppContext) {
    let (core, runtime, _dir) = fixture();
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(User {
            id: 7,
            offline: false,
            ..Default::default()
        });
        w.offline = false;
        w.enter_calendar(win, cx);
        w.enter_seasons(win, cx);
        w.search.resume = Some(("Steins".into(), false));
        w.enter_search(win, cx);
        w.enter_stats(win, cx);
        w.enter_notifications(win, cx);
        for group in [
            "calendar-preference",
            "calendar",
            "seasons",
            "search",
            "stats",
            "notifications-page",
        ] {
            assert!(
                w.read_aborts.contains_key(group),
                "expected active read group {group}"
            );
        }
        w.cancel_reads_for_quit();
        assert!(w.stopping && !w.writes_fenced());
        assert!(w.read_aborts.is_empty());
    });
    settle(cx, &runtime);
    view.read_with(cx, |w, _| {
        assert!(
            w.calendar.error.is_empty(),
            "calendar: {}",
            w.calendar.error
        );
        assert!(!w.calendar.preference_loaded);
        assert!(!w.calendar.loaded_once);
        assert!(w.seasons.error.is_empty(), "seasons: {}", w.seasons.error);
        assert!(w.search.error.is_empty(), "search: {}", w.search.error);
        assert!(w.stats.error.is_empty(), "stats: {}", w.stats.error);
        assert!(
            w.notifications.error.is_empty(),
            "notifications: {}",
            w.notifications.error
        );
    });
    view.update_in(cx, |w, win, cx| {
        w.calendar.preference_loading = false;
        w.calendar.loading = false;
        w.calendar.offset = 2;
        w.seasons.loading = false;
        w.seasons.selected_year = "invalid".into();
        let season_before = (w.seasons.season.clone(), w.seasons.year);
        w.search.searching = false;
        w.stats.loading = false;
        w.notifications.loading = false;
        w.notifications.unread = Some(3);
        w.enter_calendar(win, cx);
        w.shift_calendar(1, win, cx);
        w.reset_calendar_today(win, cx);
        w.enter_seasons(win, cx);
        w.shift_season(1, win, cx);
        w.jump_season(win, cx);
        w.search.resume = Some(("Steins".into(), false));
        w.enter_search(win, cx);
        w.enter_stats(win, cx);
        w.enter_notifications(win, cx);
        w.mark_notifications_read(win, cx);
        let year_input = w.seasons.year_input.clone().unwrap();
        let title_input = w.seasons.title_input.clone().unwrap();
        let search_input = w.search.input.clone().unwrap();
        year_input.update(cx, |input, cx| {
            input.set_value("2030", cx);
            cx.emit(crate::components::input::TextInputEvent::Changed(
                "2030".into(),
            ));
        });
        title_input.update(cx, |input, cx| {
            input.set_value("gate", cx);
            cx.emit(crate::components::input::TextInputEvent::Changed(
                "gate".into(),
            ));
        });
        search_input.update(cx, |input, cx| {
            input.set_value("clannad", cx);
            cx.emit(crate::components::input::TextInputEvent::Changed(
                "clannad".into(),
            ));
        });
        assert!(!w.calendar.preference_loading);
        assert!(!w.calendar.loading);
        assert_eq!(w.calendar.offset, 2);
        assert!(!w.seasons.loading);
        assert_eq!((w.seasons.season.clone(), w.seasons.year), season_before);
        assert!(w.seasons.error.is_empty());
        assert!(!w.search.searching);
        assert_eq!(w.search.resume, Some(("Steins".into(), false)));
        assert!(!w.stats.loading);
        assert!(!w.notifications.loading);
        assert!(!w.notifications.marking);
        assert_eq!(w.active_writes, 0);
        assert!(w.read_aborts.is_empty());
    });
    cx.run_until_parked();
    view.read_with(cx, |w, _| {
        assert_eq!(w.seasons.selected_year, "invalid");
        assert!(w.seasons.title_filter.is_empty());
        assert!(w.search.query.is_empty());
    });
}

#[gpui::test]
fn only_a_different_account_resets_navigation(cx: &mut TestAppContext) {
    let (core, _runtime, _dir) = fixture();
    let (view, cx) =
        cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    view.update_in(cx, |w, win, cx| {
        let user = |id| User {
            id,
            offline: true,
            ..Default::default()
        };
        w.set_profile(Some(user(7)), win, cx);
        w.navigate(Route::Anime(9), win, cx);
        w.navigate(Route::Anime(10), win, cx);
        w.set_profile(None, win, cx);
        w.set_profile(Some(user(7)), win, cx);
        assert_eq!(w.route, Route::Anime(10));
        w.back(win, cx);
        assert_eq!(w.route, Route::Anime(9));
        w.set_profile(None, win, cx);
        w.set_profile(Some(user(8)), win, cx);
        assert_eq!(w.route, Route::MyList);
        assert!(w.back_stack.is_empty());
        w.back(win, cx);
        assert_eq!(w.route, Route::MyList);
    });
}

#[gpui::test]
fn quit_aborts_reads_and_pending_login_without_changing_playback_generation(
    cx: &mut TestAppContext,
) {
    let (core, runtime, _dir) = fixture();
    let (view, cx) = cx.add_window_view(|win, cx| {
        Workspace::new_with_session_restore(core.clone(), win, cx, false)
    });
    let login = runtime.spawn(std::future::pending::<()>());
    let read = runtime.spawn(std::future::pending::<()>());
    let generation = core.generation();
    view.update(cx, |w, _| {
        w.auth_abort = Some(login.abort_handle());
        w.replace_reads("fixture", vec![read.abort_handle()]);
        w.cancel_reads_for_quit();
        assert!(w.stopping && w.auth_abort.is_none());
        assert_eq!(core.generation(), generation);
        assert_eq!(core.begin_login_intent(), generation);
    });
    assert!(runtime.block_on(login).unwrap_err().is_cancelled());
    assert!(runtime.block_on(read).unwrap_err().is_cancelled());
}
