use super::*;

#[cfg(feature = "fixture-runtime")]
fn serve_viewer_for_auth_child(child_flag: &str, test_name: &str) {
    super::super::fixture_server::serve(
        test_name,
        child_flag,
        "KURISU_FIXTURE_GRAPHQL",
        |mut http, _| {
            let request = http.json();
            let auth = &http.authorization;
            let query = request["query"].as_str().unwrap();
            let viewer = query.contains("Viewer") && !query.contains("unreadNotificationCount");
            let id = if auth.contains("second-session") {
                72
            } else {
                71
            };
            let (status, body) = if viewer && auth.contains("offline-first") {
                (
                    503,
                    serde_json::json!({"errors":[{"message":"Unavailable","status":503}]}),
                )
            } else if viewer {
                (
                    200,
                    serde_json::json!({"data":{"Viewer":{"id":id,"name":format!("User {id}"),"mediaListOptions":{"scoreFormat":"POINT_100"}}}}),
                )
            } else {
                (
                    200,
                    serde_json::json!({"data":{"MediaListCollection":{"lists":[]},"Page":{"pageInfo":{"currentPage":1,"hasNextPage":false},"media":[],"notifications":[]},"Viewer":{"unreadNotificationCount":0}}}),
                )
            };
            let result = http.reply_json(status, body);
            if viewer {
                result.unwrap();
            }
        },
    );
}

#[gpui::test]
fn signed_out_restart_clears_list_preferences_for_replacement_and_blocks_logout_edits(
    cx: &mut TestAppContext,
) {
    #[cfg(feature = "fixture-runtime")]
    {
        const CHILD: &str = "KURISU_AUTH_SIGNED_OUT_RESTART_CHILD";
        if super::super::fixture_server::child_gate(CHILD).is_none() {
            serve_viewer_for_auth_child(
                CHILD,
                "screens::workspace_tests::auth_tests::signed_out_restart_clears_list_preferences_for_replacement_and_blocks_logout_edits",
            );
            return;
        }
    }
    let (seed_core, runtime, directory) = fixture();
    drop(seed_core);
    let path = directory.0.join("kurisu.db");
    let db = kurisu_core::Db::open(&path).unwrap();
    let first = User {
        id: 71,
        name: "User 71".into(),
        ..Default::default()
    };
    #[cfg(not(feature = "fixture-runtime"))]
    let second = User {
        id: 72,
        name: "User 72".into(),
        ..Default::default()
    };
    db.replace_account("offline-first", &first).unwrap();
    let core = Core::open(
        directory.0.clone(),
        runtime.handle().clone(),
        Arc::new(TestPlatform),
    )
    .unwrap();
    let (workspace, vcx) =
        cx.add_window_view(|window, cx| Workspace::new(core.clone(), window, cx));
    settle(vcx, &runtime);
    workspace.update_in(vcx, |w, window, cx| {
        w.profile = Some(first.clone());
        w.last_account = Some(71);
        w.stage_query(Some("private search".into()));
        w.save_query(window, cx);
        w.select_filter("DROPPED", window, cx);
        w.persist_preference("kurisu.list.synced", Some("1700000000".into()), window, cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while workspace.read_with(vcx, |w, _| w.active_writes > 0 || w.preference_has_work()) {
        assert!(Instant::now() < deadline);
        settle(vcx, &runtime);
    }
    workspace.update_in(vcx, |w, window, cx| {
        w.start_barrier(BarrierAction::Logout, window, cx);
        assert!(w.auth_busy);
        w.stage_query(Some("late logout search".into()));
        w.select_filter("PAUSED", window, cx);
        w.persist_preference("kurisu.list.synced", Some("999".into()), window, cx);
        assert!(w.query_pending.is_none());
        assert!(!w.preference_has_work());
        assert_eq!(w.list.filter, "DROPPED");
    });
    while workspace.read_with(vcx, |w, _| w.auth_busy || w.profile.is_some()) {
        assert!(Instant::now() < deadline);
        settle(vcx, &runtime);
    }
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    drop((workspace, db, core, runtime));

    let runtime2 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let core2 = Core::open(
        directory.0.clone(),
        runtime2.handle().clone(),
        Arc::new(TestPlatform),
    )
    .unwrap();
    let (workspace2, vcx2) =
        cx.add_window_view(|window, cx| Workspace::new(core2.clone(), window, cx));
    while workspace2.read_with(vcx2, |w, _| !w.preferences_loaded || w.restoring_session) {
        assert!(Instant::now() < deadline);
        settle(vcx2, &runtime2);
    }
    workspace2.update_in(vcx2, |w, window, cx| {
        assert_eq!(w.last_account, Some(71));
        assert!(w.profile.is_none());
        w.set_profile(
            Some(User {
                id: 71,
                offline: true,
                ..Default::default()
            }),
            window,
            cx,
        );
        assert_eq!(w.list.filter, "DROPPED");
        assert_eq!(w.list.query, "private search");
        assert_eq!(w.list.synced_at, Some(1700000000));
    });
    vcx2.update(|window, _| window.remove_window());
    vcx2.run_until_parked();
    drop((workspace2, core2, runtime2));

    let runtime3 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let core3 = Core::open(
        directory.0.clone(),
        runtime3.handle().clone(),
        Arc::new(TestPlatform),
    )
    .unwrap();
    let (workspace3, vcx3) =
        cx.add_window_view(|window, cx| Workspace::new(core3.clone(), window, cx));
    settle(vcx3, &runtime3);
    assert_eq!(workspace3.read_with(vcx3, |w, _| w.last_account), Some(71));
    let db3 = kurisu_core::Db::open(&path).unwrap();
    #[cfg(feature = "fixture-runtime")]
    {
        workspace3.update_in(vcx3, |w, window, cx| {
            w.login(false, Some("second-session".into()), window, cx);
            assert!(w.auth_busy);
        });
        while workspace3.read_with(vcx3, |w, _| {
            w.auth_busy
                || w.profile.as_ref().map(|u| u.id) != Some(72)
                || w.active_writes > 0
                || w.preference_has_work()
        }) {
            assert!(Instant::now() < deadline);
            settle(vcx3, &runtime3);
            runtime3.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    }
    #[cfg(not(feature = "fixture-runtime"))]
    {
        db3.replace_account("second-session", &second).unwrap();
        workspace3.update_in(vcx3, |w, window, cx| {
            w.set_profile(Some(second), window, cx);
        });
        while workspace3.read_with(vcx3, |w, _| w.active_writes > 0 || w.preference_has_work()) {
            assert!(Instant::now() < deadline);
            settle(vcx3, &runtime3);
        }
    }
    workspace3.read_with(vcx3, |w, app| {
        assert_eq!(w.last_account, Some(72));
        assert_eq!(w.list.filter, "CURRENT");
        assert!(w.list.query.is_empty());
        assert_eq!(w.list_query.read(app).value(), "");
        assert_eq!(w.list.synced_at, None);
    });
    #[cfg(feature = "fixture-runtime")]
    for key in ["kurisu.list.q", "kurisu.list.filter", "kurisu.list.synced"] {
        assert_eq!(
            db3.get_setting(&format!("native_preference:{key}"))
                .unwrap(),
            None,
            "{key}"
        );
    }
    vcx3.update(|window, _| window.remove_window());
    vcx3.run_until_parked();
    drop((workspace3, db3, core3, runtime3));
}
