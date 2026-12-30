use super::super::fixture_server::{child_gate, fixture_cases, serve};
use super::super::same_prompt;
use super::*;

#[path = "auth_recovery_tests.rs"]
mod auth_recovery_tests;

fn wait(
    cx: &mut TestAppContext,
    runtime: &tokio::runtime::Runtime,
    done: impl Fn(&mut TestAppContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "prompt restoration timed out");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
}

fn retained_prompt(core: &Core) -> Event {
    core.recovery_events()
        .into_iter()
        .find(|event| {
            matches!(
                event.kind,
                EventKind::TrackingPrompt(_) | EventKind::TrackingAsk(_)
            )
        })
        .unwrap()
}

fn restored_prompt(cx: &mut TestAppContext, mode: &str, child: &str) {
    let Some(gate) = serve_prompt(mode, child) else {
        return;
    };
    let (first, runtime, dir) = fixture();
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    db.replace_account(
        "synthetic-token",
        &User {
            id: 7,
            name: "Saved".into(),
            score_format: Some("POINT_5".into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.upsert_media(&Media {
        id: 9,
        episodes: Some(12),
        ..Default::default()
    })
    .unwrap();
    db.upsert_entry(&ListEntry {
        media_id: 9,
        status: "CURRENT".into(),
        progress: 3,
        ..Default::default()
    })
    .unwrap();
    drop(first);
    let core = dir.open_core(&runtime);
    let (workspace, cx) = cx.add_window_view(|win, cx| Workspace::new(core.clone(), win, cx));
    wait(cx, &runtime, |_| gate.with_extension("started").exists());
    assert!(workspace.read_with(cx, |w, _| w.restoring_session && w.profile.is_none()));
    core.emit(if mode == "prompt" {
        EventKind::TrackingPrompt(tracking_fixture(4))
    } else {
        EventKind::TrackingAsk(tracking_fixture(4))
    });
    let first = retained_prompt(&core);
    let expected = if mode == "takeover" {
        core.emit(EventKind::TrackingAsk(tracking_fixture(5)));
        let latest = retained_prompt(&core);
        assert_ne!(latest.prompt_id, first.prompt_id);
        assert!(!core.event_is_current(&first));
        latest
    } else {
        first
    };
    assert_eq!(expected.account_id, Some(7));
    assert!(expected.prompt_id.is_some());
    if mode == "acknowledged" {
        assert!(runtime.block_on(core.acknowledge_tracking_prompt(expected.clone())));
    }
    if mode == "idle" {
        let idle = core
            .recovery_events()
            .into_iter()
            .find(|e| matches!(&e.kind, EventKind::NowPlaying(now) if !now.active))
            .unwrap();
        core.emit(idle.kind);
    }
    core.emit(EventKind::UpdateFailed("subscription consumed".into()));
    wait(cx, &runtime, |cx| {
        workspace.read_with(cx, |w, _| w.update_failed == "subscription consumed")
    });
    workspace.update(cx, |w, cx| {
        w.update_failed.clear();
        cx.notify();
    });
    assert!(workspace.read_with(cx, |w, _| w.prompt.is_none() && w.restoring_session));
    std::fs::write(&gate, "release").unwrap();
    let recovers_prompt = matches!(mode, "ask" | "prompt" | "takeover");
    wait(cx, &runtime, |cx| {
        workspace.read_with(cx, |w, _| {
            !w.restoring_session
                && !w.recovery_prompts_loading
                && (!recovers_prompt
                    || w.prompt_event.as_ref().and_then(|event| event.prompt_id)
                        == expected.prompt_id)
        })
    });
    if recovers_prompt {
        assert!(core.event_is_current(&expected));
        assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 3);
        workspace.update_in(cx, |w, win, cx| {
            assert_eq!(w.profile.as_ref().map(|u| u.id), Some(7));
            assert_eq!(
                w.route,
                if mode == "prompt" {
                    Route::MyList
                } else {
                    Route::Now
                }
            );
            assert!(same_prompt(
                w.prompt_event.as_ref().expect("retained prompt was lost"),
                &expected
            ));
            let revision = w.prompt_revision;
            w.handle_event(expected.clone(), win, cx);
            assert_eq!(w.prompt_revision, revision);
            assert!(same_prompt(w.prompt_event.as_ref().unwrap(), &expected));
            w.dismiss_prompt(w.prompt_revision, cx);
            w.restore_session(win, cx);
        });
        wait(cx, &runtime, |cx| {
            workspace.read_with(cx, |w, _| {
                !w.restoring_session && !w.recovery_prompts_loading
            }) && !core.event_is_current(&expected)
        });
        assert!(workspace.read_with(cx, |w, _| w.prompt.is_none()));
    } else {
        assert!(!core.event_is_current(&expected));
        assert!(workspace.read_with(cx, |w, _| w.prompt_event.is_none()));
    }
    cx.update(|win, _| win.remove_window());
    settle(cx, &runtime);
}

pub(in crate::screens) fn fixture_server(mode: &str) -> Option<PathBuf> {
    serve_prompt(mode, "KURISU_PROMPT_RESTORE_GATE")
}

fn serve_prompt(mode: &str, child_flag: &str) -> Option<PathBuf> {
    if let Some(gate) = child_gate(child_flag) {
        return Some(gate);
    }
    let thread = std::thread::current();
    let test_name = thread.name().expect("named test thread");
    let mut progress = match mode {
        "progress-review" => 6,
        _ => 2,
    };
    let episodes = if mode == "progress-short" { 3 } else { 12 };
    let mut progress_status = "CURRENT".to_string();
    serve(
        test_name,
        child_flag,
        "KURISU_FIXTURE_GRAPHQL",
        |mut http, child| {
            let request = http.json();
            let rejected_login = http
                .authorization
                .eq_ignore_ascii_case("Bearer rejected-fixture-token");
            let replacement_login = http
                .authorization
                .eq_ignore_ascii_case("Bearer replacement-fixture-token");
            let query = request["query"].as_str().unwrap();
            let viewer = query.contains("Viewer") && !query.contains("unreadNotificationCount");
            let offline = viewer && mode == "reconnect" && !child.gate.exists();
            let body = if offline {
                serde_json::json!({"errors":[{"message":"Unavailable","status":503}]})
            } else if viewer {
                if !matches!(mode, "route" | "calendar-range" | "reconnect")
                    && !mode.starts_with("progress")
                {
                    std::fs::write(child.gate.with_extension("started"), "started").unwrap();
                    child.wait_for_gate();
                }
                if mode == "expired" || rejected_login {
                    serde_json::json!({"errors":[{"message":"Invalid token", "status":401}]})
                } else {
                    serde_json::json!({"data":{"Viewer":{"id":if replacement_login || mode == "other_account" {9} else {7},"name":"Saved","mediaListOptions":{"scoreFormat":"POINT_5"}}}})
                }
            } else if matches!(mode, "route" | "calendar-range") {
                let media = serde_json::json!({
                    "id":42,"isAdult":false,"idMal":null,"title":{"romaji":"Fixture show","english":null,"native":null},
                    "coverImage":null,"episodes":null,"format":null,"status":null,"averageScore":null,
                    "season":null,"seasonYear":null,"description":null,"nextAiringEpisode":null
                });
                let at = request["variables"]["startExclusive"].as_i64().unwrap_or(0) + 1;
                let response = (mode == "calendar-range" && query.contains("airingSchedules"))
                    .then(|| std::fs::read_to_string(child.gate.with_extension("calendar")).ok())
                    .flatten();
                let page = if response.is_some() {
                    request["variables"]["page"].as_i64().unwrap()
                } else {
                    1
                };
                let more = page == 1 && matches!(response.as_deref(), Some("overlap" | "repeated"));
                let row = serde_json::json!({"airingAt":at,"episode":3,"media":media});
                let schedules = match response.as_deref() {
                    Some("unavailable") => serde_json::Value::Null,
                    Some("empty") => serde_json::json!([]),
                    Some("overlap") if page == 2 => serde_json::json!([
                        row, {"airingAt":at + 60,"episode":4,"media":media}
                    ]),
                    Some("repeated") => serde_json::json!([
                        {"airingAt":at + 120,"episode":5,"media":media}
                    ]),
                    _ => serde_json::json!([row]),
                };
                serde_json::json!({"data":{"Page":{"pageInfo":{"currentPage":page,"hasNextPage":more},
                    "airingSchedules":schedules,"media":[media],
                    "notifications":[]},"Viewer":{"unreadNotificationCount":0},"MediaListCollection":{"lists":[]}}})
            } else if mode.starts_with("progress")
                && query.contains("mediaListEntry")
                && request["variables"]["mediaId"] == 9
            {
                serde_json::json!({"data":{"Media":{"id":9,"episodes":episodes,"mediaListEntry":{
                    "id":90,"mediaId":9,"status":progress_status,"progress":progress,
                    "score":0.0,"repeat":0,"updatedAt":1
                }}}})
            } else if query.contains("SaveMediaListEntry") {
                if let Some(value) = request["variables"]["progress"].as_i64() {
                    progress = value;
                }
                if let Some(value) = request["variables"]["status"].as_str() {
                    progress_status = value.into();
                }
                serde_json::json!({"data":{"SaveMediaListEntry":{
                    "id": 90,
                    "mediaId": 9,
                    "status": progress_status,
                    "progress": progress,
                    "score": 0.0,
                    "repeat": 0,
                    "updatedAt": 1
                }}})
            } else {
                serde_json::json!({"data":{"Page":{"pageInfo":{"currentPage":1,"hasNextPage":false},"media":[],"airingSchedules":[],"notifications":[]},"MediaListCollection":{"lists":[]},"Viewer":{"unreadNotificationCount":0}}})
            };
            let status = if offline {
                503
            } else if viewer && (mode == "expired" || rejected_login) {
                401
            } else {
                200
            };
            http.reply_json(status, body).unwrap_or_else(|error| {
                if !viewer
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    )
                {
                    return;
                }
                let phase = if viewer { "Viewer" } else { "background" };
                panic!("writing {phase} response: {error}");
            });
            if viewer {
                std::fs::write(child.gate.with_extension("responded"), "responded").unwrap();
            }
        },
    );
    None
}

#[gpui::test]
fn restore_recovers_only_the_latest_active_offer(cx: &mut TestAppContext) {
    fixture_cases(&["ask", "prompt", "takeover"], |mode, child| {
        restored_prompt(cx, mode, child)
    });
}

#[gpui::test]
fn restore_rejects_stale_or_foreign_offers(cx: &mut TestAppContext) {
    fixture_cases(
        &["acknowledged", "idle", "expired", "other_account"],
        |mode, child| restored_prompt(cx, mode, child),
    );
}

pub(in crate::screens) fn signed_in_fixture(
    entry: Option<&ListEntry>,
) -> (Core, tokio::runtime::Runtime, User) {
    let db = kurisu_core::Db::open(Path::new(":memory:")).unwrap();
    let user = User {
        id: 7,
        offline: true,
        ..Default::default()
    };
    db.replace_account("synthetic-token", &user).unwrap();
    if let Some(entry) = entry {
        db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(entry).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let core = Core::from_db(
        db,
        std::env::temp_dir(),
        runtime.handle().clone(),
        Arc::new(TestPlatform),
    );
    (core, runtime, user)
}

fn pending_editor_fixture() -> (
    Core,
    tokio::runtime::Runtime,
    FixtureDir,
    kurisu_core::Db,
    User,
    ListEntry,
) {
    let (dir, runtime, db) = database_fixture();
    let user = User {
        id: 7,
        offline: true,
        ..Default::default()
    };
    let entry = ListEntry {
        id: Some(90),
        media_id: 9,
        status: "CURRENT".into(),
        progress: 2,
        media: Some(Media {
            id: 9,
            episodes: Some(12),
            ..Default::default()
        }),
        ..Default::default()
    };
    db.replace_account("synthetic-token", &user).unwrap();
    db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
    db.upsert_entry(&entry).unwrap();
    let core = dir.open_core(&runtime);
    (core, runtime, dir, db, user, entry)
}

#[gpui::test]
fn queued_accessibility_clicks_cannot_act_on_replacement_tracking_prompt(tc: &mut TestAppContext) {
    use gpui::accesskit::{Action, ActionRequest, TreeId, TreeUpdate};

    if fixture_server("progress-short").is_none() {
        return;
    }
    let (core, runtime, _dir, db, user, entry) = pending_editor_fixture();
    let (view, cx) = tc.add_window_view(|win, cx| {
        Workspace::new_with_session_restore(core.clone(), win, cx, false)
    });
    core.emit(EventKind::TrackingPrompt(tracking_fixture(4)));
    let first = retained_prompt(&core);
    let first_revision = view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.list.replace(vec![entry], 0);
        w.handle_event(first, win, cx);
        w.prompt_revision
    });
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let button = |tree: &TreeUpdate, label| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label))
            .unwrap()
            .0
    };
    let click = |target_node| ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node,
        data: None,
    };
    let tree = cx.take_accessibility_tree_update().unwrap();
    let confirm = button(&tree, "Set progress to Ep 4");
    let skip = button(&tree, "Skip");
    cx.queue_accessibility_action(click(confirm));
    cx.queue_accessibility_action(click(skip));
    core.emit(EventKind::TrackingPrompt(tracking_fixture(4)));
    let replacement = retained_prompt(&core);
    view.update_in(cx, |w, win, cx| {
        w.handle_event(replacement.clone(), win, cx);
        w.confirm_prompt(first_revision, 4, win, cx);
        w.dismiss_prompt(first_revision, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |w, _| {
        assert!(same_prompt(w.prompt_event.as_ref().unwrap(), &replacement));
        assert!(!w.prompt_busy);
        assert_eq!(w.active_writes, 0);
    });
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 2);
    assert!(core.event_is_current(&replacement));
    let tree = cx.take_accessibility_tree_update().unwrap();
    let replacement_confirm = button(&tree, "Set progress to Ep 4");
    assert_ne!(replacement_confirm, confirm);
    assert_ne!(button(&tree, "Skip"), skip);
    let gate = runtime.block_on(core.hold_remote_lock_for_test());
    cx.simulate_accessibility_action(click(replacement_confirm));
    settle(cx, &runtime);
    assert!(view.read_with(cx, |w, _| w.prompt_busy && w.active_writes == 1));

    core.emit(EventKind::TrackingPrompt(tracking_fixture(4)));
    let latest = retained_prompt(&core);
    view.update_in(cx, |w, win, cx| w.handle_event(latest.clone(), win, cx));
    drop(gate);
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.read_with(cx, |w, _| {
        assert!(same_prompt(w.prompt_event.as_ref().unwrap(), &latest));
        assert!(!w.prompt_busy && w.prompt_error.is_empty());
    });
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 2);
    let tree = cx.take_accessibility_tree_update().unwrap();
    let gate = runtime.block_on(core.hold_remote_lock_for_test());
    cx.simulate_accessibility_action(click(button(&tree, "Set progress to Ep 4")));
    settle(cx, &runtime);
    assert!(view.read_with(cx, |w, _| w.prompt_busy));
    db.upsert_media(&Media {
        id: 9,
        episodes: Some(3),
        ..Default::default()
    })
    .unwrap();
    drop(gate);
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| !w.prompt_busy && !w.prompt_error.is_empty())
    });
    assert!(core.event_is_current(&latest));
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 2);
    cx.executor().advance_clock(Duration::from_secs(1));
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| {
            w.prompt_target(w.prompt.as_ref().unwrap()) == Some(3)
        })
    });
    let tree = cx.take_accessibility_tree_update().unwrap();
    cx.simulate_accessibility_action(click(button(&tree, "Set progress to Ep 3")));
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.prompt.is_none())
    });
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 3);
}

#[gpui::test]
fn pending_editor_retries_failed_writes_and_covering_reads(tc: &mut TestAppContext) {
    if fixture_server("progress").is_none() {
        return;
    }
    let (core, runtime, _dir, db, user, entry) = pending_editor_fixture();
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    let rename = |from, to| {
        db.0.lock()
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    };
    rename("list_entry", "held_entries");
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.list.replace(vec![entry.clone()], 0);
        w.step_progress(9, 1, win, cx);
        w.open_editor(9, win, cx);
        assert_eq!(w.active_writes, 1);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.pending_editor_error(9).is_some())
    });
    rename("held_entries", "list_entry");
    view.update_in(cx, |w, win, cx| {
        let edit = w.progress.edit(w.generation, 9).unwrap();
        assert_eq!((edit.saved, edit.pending), (2, 3));
        w.open_editor(9, win, cx);
        w.open_editor(9, win, cx);
        assert_eq!(w.active_writes, 1);
        assert!(w.editor.is_none());
        let mut refreshed = entry.clone();
        refreshed.updated_at = Some(2);
        w.list.apply_one(refreshed, 0);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| {
            w.active_writes == 0
                && w.pending_editor.as_ref().is_some_and(|pending| {
                    matches!(pending.wait, super::super::PendingEditorWait::Refresh)
                })
        })
    });
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 3);
    view.read_with(cx, |w, _| {
        assert_eq!(w.list.entry(9).unwrap().updated_at, Some(2))
    });
    settle(cx, &runtime);
    for scope in [Some(vec![10]), Some(vec![9]), None] {
        rename("list_entry", "held_entries");
        view.update_in(cx, |w, win, cx| {
            let account = w.profile.as_ref().unwrap().id;
            if let Some(ids) = scope.clone() {
                w.refresh_scoped(ids, account, win, cx);
            } else {
                w.load_list(win, cx);
            }
        });
        wait(cx, &runtime, |cx| {
            view.read_with(cx, |w, _| w.list_read.is_none())
        });
        view.read_with(cx, |w, _| {
            assert!(w.editor.is_none());
            assert_eq!(w.pending_editor_error(9).is_some(), scope != Some(vec![10]));
        });
        rename("held_entries", "list_entry");
    }
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.take_accessibility_tree_update().unwrap();
    let (id, _) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some("Retry edit") && !node.is_disabled())
        .expect("pending editor retry action");
    cx.simulate_accessibility_action(gpui::accesskit::ActionRequest {
        action: gpui::AccessibleAction::Click,
        target_tree: gpui::accesskit::TreeId::ROOT,
        target_node: *id,
        data: None,
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.editor.is_some())
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.editor.as_ref().unwrap().progress, 3);
        assert!(w.pending_editor.is_none());
        assert_eq!(w.active_writes, 0);
    });
}

fn restore_route_after_tray_close(cx: &mut TestAppContext, route: Route, child: &str) {
    if serve_prompt("route", child).is_none() {
        return;
    }
    let (core, runtime, user) = signed_in_fixture(None);
    let (workspace, cx) =
        cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    let calendar = route == Route::Calendar;
    workspace.update_in(cx, |w, win, cx| {
        w.route = route;
        w.request_close(CloseIntent::Window, win, cx);
        assert!(w.close_ready);
        w.set_profile(Some(user), win, cx);
        assert!(!w.calendar.loading && !w.seasons.loading);
        w.resume_after_close_visibility(true, win, cx);
    });
    wait(cx, &runtime, |cx| {
        workspace.read_with(cx, |w, _| {
            if calendar {
                w.calendar.loaded_once && w.calendar.preference_loaded
            } else {
                w.seasons.loaded_once || !w.seasons.error.is_empty()
            }
        })
    });
    workspace.read_with(cx, |w, _| {
        if calendar {
            assert!(w.calendar.error.is_empty(), "{}", w.calendar.error);
            let items = &w.calendar.items;
            assert_eq!(items.len(), 1);
            assert_eq!((items[0].media.id, items[0].episode), (42, 3));
        } else {
            assert!(w.seasons.error.is_empty(), "{}", w.seasons.error);
            assert_eq!(w.seasons.media.len(), 1);
            assert_eq!(w.seasons.media[0].id, 42);
        }
    });
}

#[gpui::test]
fn discovery_routes_load_after_tray_close(cx: &mut TestAppContext) {
    fixture_cases(&[Route::Calendar, Route::Seasons], |route, child| {
        restore_route_after_tray_close(cx, route, child)
    });
}

#[gpui::test]
fn overlapping_stepper_saves_accept_each_entry_before_delayed_refresh(tc: &mut TestAppContext) {
    fixture_cases(&[false, true], |editor, child| {
        overlapping_saves(tc, editor, child)
    });
}

fn overlapping_saves(tc: &mut TestAppContext, editor: bool, child: &str) {
    use serde_json::json;

    if child_gate(child).is_none() {
        let mut progress = std::collections::HashMap::from([(9, 2), (10, 3)]);
        let mut writes = Vec::new();
        serve(
            std::thread::current().name().unwrap(),
            child,
            "KURISU_FIXTURE_GRAPHQL",
            |mut http, _| {
                let request = http.json();
                let query = request["query"].as_str().unwrap();
                let save = query.contains("SaveMediaListEntry");
                if !save && !query.contains("mediaListEntry") {
                    assert!(query.contains("Viewer"), "Unexpected query: {query}");
                    http.reply_json(
                        200,
                        json!({"data":{"Page":{"notifications":[]},
                            "Viewer":{"id":7,"name":"Saved","unreadNotificationCount":0,
                                "mediaListOptions":{"scoreFormat":"POINT_5"}}}}),
                    )
                    .unwrap();
                    return;
                }
                let vars = &request["variables"];
                let id = vars["mediaId"]
                    .as_i64()
                    .unwrap_or_else(|| vars["id"].as_i64().unwrap() / 10);
                let value = progress.get_mut(&id).unwrap();
                if save {
                    *value = vars["progress"].as_i64().unwrap();
                    writes.push((id, *value));
                }
                let entry = json!({"id":id*10, "mediaId":id, "progress":*value,
                    "status":"CURRENT", "score":0, "repeat":0, "updatedAt":1});
                let data = if save {
                    json!({"SaveMediaListEntry":entry})
                } else {
                    json!({"Media":{"id":id, "episodes":12, "mediaListEntry":entry}})
                };
                http.reply_json(200, json!({"data":data})).unwrap();
            },
        );
        writes.sort_unstable();
        assert_eq!(writes, [(9, 3), (10, 4), (10, 5)]);
        return;
    }
    let (core, runtime, _dir, db, user, entry) = pending_editor_fixture();
    let mut other = entry.clone();
    other.id = Some(100);
    other.media_id = 10;
    other.progress = 3;
    other.media.as_mut().unwrap().id = 10;
    db.upsert_media(other.media.as_ref().unwrap()).unwrap();
    db.upsert_entry(&other).unwrap();
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    let release = editor.then(super::super::editor::hold_editor_acknowledgement);
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.list.replace(vec![entry, other], 0);
        w.reset_list_widget();
        // Hold both notifications behind a single refresh.
        w.stop_event_subscription();
        w.step_progress(9, 1, win, cx);
        w.save_progress(9, win, cx);
        if editor {
            w.open_editor(10, win, cx);
            w.cancel_reads("editor-recs");
            w.editor_inputs
                .as_ref()
                .unwrap()
                .progress
                .update(cx, |field, cx| field.set_value("4", cx));
            w.save_editor(win, cx);
        } else {
            w.step_progress(10, 1, win, cx);
            w.save_progress(10, win, cx);
        }
        assert_eq!(w.active_writes, 2);
        if !editor {
            let mut refreshed = w.list.entry(10).unwrap().clone();
            refreshed.updated_at = Some(42);
            refreshed.media.as_mut().unwrap().title_english = Some("Updated title".into());
            w.list.apply_one(refreshed, 0);
        }
        w.queue_list_refresh(Some(vec![9, 10]), win, cx);
    });
    if let Some(release) = release {
        wait(cx, &runtime, |cx| {
            view.read_with(cx, |w, _| {
                w.active_writes == 1 && w.list.entry(9).unwrap().progress == 3
            })
        });
        release.send(()).unwrap();
    }
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.read_with(cx, |w, _| {
        assert!(w.list_refresh_queued);
        assert_eq!(w.list.entry(9).unwrap().progress, 3);
        let refreshed = w.list.entry(10).unwrap();
        if !editor {
            assert_eq!(refreshed.updated_at, Some(42));
            assert_eq!(
                refreshed.media.as_ref().unwrap().title_english.as_deref(),
                Some("Updated title")
            );
        }
        assert!(w.editor.is_none());
        assert_eq!(refreshed.progress, 4);
    });
    let bounds = cx.debug_bounds("stepper-10").unwrap();
    cx.simulate_click(
        gpui::point(bounds.right() - gpui::px(12.), bounds.center().y),
        gpui::Modifiers::default(),
    );
    view.read_with(cx, |w, _| {
        assert_eq!(w.progress.edit(w.generation, 10).unwrap().pending, 5)
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(350));
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| !w.list_refresh_queued && w.list_read.is_none())
    });
    view.read_with(cx, |w, _| {
        let edit = w.progress.edit(w.generation, 10).unwrap();
        assert_eq!((edit.saved, edit.pending), (4, 5));
    });
    cx.executor().advance_clock(Duration::from_secs(3));
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    assert_eq!(db.get_entry(10).unwrap().unwrap().progress, 5);
}

#[gpui::test]
fn close_retry_submits_failed_progress_while_another_entry_needs_review(tc: &mut TestAppContext) {
    if fixture_server("progress").is_none() {
        return;
    }
    let (core, runtime, _dir, db, user, entry) = pending_editor_fixture();
    let mut other = entry.clone();
    other.id = Some(80);
    other.media_id = 8;
    other.media.as_mut().unwrap().id = 8;
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        let failed = w.progress.entry(w.generation, &entry);
        assert!(failed.step(1, Instant::now()));
        assert!(failed.begin_save().is_some());
        failed.finish_save(Err("Save failed".into()));
        let review = w.progress.entry(w.generation, &other);
        assert!(review.step(1, Instant::now()));
        other.progress = 5;
        w.list.replace(vec![other, entry], 0);
        w.progress.reconcile_entries(w.generation, &w.list);
        w.request_close(CloseIntent::Window, win, cx);
        assert!(w.barrier_can_retry);
    });
    cx.run_until_parked();
    let retry = cx.debug_bounds("retry-barrier").unwrap();
    cx.simulate_click(retry.center(), gpui::Modifiers::default());
    view.read_with(cx, |w, _| {
        assert!(w.progress.busy(w.generation, 9));
        assert!(!w.barrier_can_retry && !w.close_ready);
    });
    assert!(cx.debug_bounds("retry-barrier").is_none());
    let cancel = cx.debug_bounds("cancel-failed-barrier").unwrap();
    cx.simulate_click(cancel.center(), gpui::Modifiers::default());
    view.update_in(cx, |w, win, cx| {
        assert!(w.barrier.is_none());
        let review = w.progress.review(w.generation, 8).unwrap();
        w.resolve_progress_review(&review, false, win, cx);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.read_with(cx, |w, _| {
        assert!(w.progress.dirty_ids(w.generation).is_empty());
        assert!(w.list.step_error.is_empty());
        assert_eq!(w.list.entry(9).unwrap().progress, 3);
    });
    assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 3);
}

#[gpui::test]
fn remote_progress_review_saves_the_buffered_edit_before_opening_editor(tc: &mut TestAppContext) {
    if fixture_server("progress-review").is_none() {
        return;
    }
    let (core, runtime, _dir, db, user, mut entry) = pending_editor_fixture();
    entry.progress = 5;
    db.upsert_entry(&entry).unwrap();
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.list.replace(vec![entry], 0);
        w.step_progress(9, 1, win, cx);
        w.step_progress(9, 1, win, cx);
        w.open_editor(9, win, cx);
        assert_eq!(w.active_writes, 1);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.update_in(cx, |w, win, cx| {
        assert!(w.editor.is_none() && w.pending_editor.is_some());
        let edit = w.progress.edit(w.generation, 9).unwrap();
        assert_eq!(
            (edit.saved, edit.pending, edit.remote_progress),
            (5, 7, Some(6))
        );
        assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 6);
        let review = w.progress.review(w.generation, 9).unwrap();
        w.resolve_progress_review(&review, true, win, cx);
        assert_eq!(w.active_writes, 1);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.read_with(cx, |w, _| {
        assert!(w.pending_editor.is_none());
        assert_eq!(w.editor.as_ref().unwrap().progress, 7);
        assert_eq!(db.get_entry(9).unwrap().unwrap().progress, 7);
    });
    cx.update(|win, _| win.remove_window());
}

#[derive(Clone, Copy)]
enum IdleProgressRecovery {
    Edit,
    Cancel,
    CancelWithModal,
}

fn resume_idle_progress(tc: &mut TestAppContext, recovery: IdleProgressRecovery) {
    use super::super::{CloseIntent, PendingEditor, PendingEditorWait};

    if fixture_server("progress").is_none() {
        return;
    }
    let explicit = matches!(recovery, IdleProgressRecovery::Edit);
    let modal = matches!(recovery, IdleProgressRecovery::CancelWithModal);
    let (core, runtime, _dir, _db, user, entry) = pending_editor_fixture();
    let (view, cx) =
        tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
    view.update_in(cx, |w, win, cx| {
        w.profile = Some(user);
        w.offline = true;
        w.list.replace(vec![entry.clone()], 0);
        w.step_progress(9, 1, win, cx);
        w.pending_editor = Some(PendingEditor {
            id: 9,
            route: w.route.clone(),
            wait: PendingEditorWait::Progress,
            auto_open: true,
        });
        w.query_error = "Earlier search save failed".into();
        w.request_close(CloseIntent::Window, win, cx);
        assert_eq!(w.active_writes, 0);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(4));
    cx.run_until_parked();
    view.update_in(cx, |w, win, cx| {
        let edit = w.progress.edit_mut(w.generation, 9).unwrap();
        assert!(edit.dirty() && !edit.busy() && edit.error.is_none());
        // The GPUI timer and the stored Instant use different clocks in tests.
        edit.due = (!explicit).then(Instant::now);
        w.logout_confirming = modal;
        w.cancel_barrier(win, cx);
        assert_eq!(w.query_error, "Earlier search save failed");
        assert!(!w.pending_editor.as_ref().unwrap().auto_open);
        if explicit {
            assert_eq!(w.active_writes, 0);
            w.open_editor(9, win, cx);
        } else if modal {
            assert_eq!(w.active_writes, 0);
            w.escape_active_modal(win, cx);
        }
        assert_eq!(w.active_writes, 1);
    });
    wait(cx, &runtime, |cx| {
        view.read_with(cx, |w, _| w.active_writes == 0)
    });
    view.update_in(cx, |w, win, cx| {
        assert_eq!(w.editor.is_some(), explicit);
        assert_eq!(w.list.entry(9).unwrap().progress, 3);
        if !explicit {
            w.open_editor(9, win, cx);
        }
        assert_eq!(w.editor.as_ref().unwrap().progress, 3);
    });
}

#[gpui::test]
fn explicit_edit_saves_idle_pending_progress(tc: &mut TestAppContext) {
    resume_idle_progress(tc, IdleProgressRecovery::Edit);
}

#[gpui::test]
fn cancel_barrier_saves_overdue_progress_without_opening_editor(tc: &mut TestAppContext) {
    resume_idle_progress(tc, IdleProgressRecovery::Cancel);
}

#[gpui::test]
fn cancel_barrier_leaves_overdue_progress_waiting_for_the_modal(tc: &mut TestAppContext) {
    resume_idle_progress(tc, IdleProgressRecovery::CancelWithModal);
}
