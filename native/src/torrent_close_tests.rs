use super::*;
use kurisu_core::models::TorrentItem;

fn release() -> TorrentItem {
    TorrentItem {
        title: "Controlled release".into(),
        guid: "controlled-release-guid".into(),
        link: "https://example.invalid/release".into(),
        ..Default::default()
    }
}

#[gpui::test]
fn escape_dismisses_each_torrent_filter_before_navigating(tc: &mut TestAppContext) {
    tc.update(bind_keys);
    let fixture = Fixture::new(tc);
    fixture.db.set_setting("rss_feeds", "[]").unwrap();
    let instance = Arc::new(InstanceGuard::acquire(&fixture.profile.path).unwrap());
    let (shell, cx) = tc.add_window_view(|win, cx| {
        Shell::new(
            fixture.core.clone(),
            Arc::new(Mutex::new(None)),
            instance,
            win,
            cx,
        )
    });
    let workspace = fixture.load(&shell, cx);
    workspace.update(cx, |w, cx| w.close_test_list(cx));
    shell.update_in(cx, |s, win, cx| s.navigate(Route::Torrents, win, cx));
    let menus =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.test_torrent_filter_menus());
    fixture.wait(cx, |cx| menus(cx).is_some());
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.take_accessibility_tree_update().unwrap();
    let control = |role, label| {
        tree.nodes
            .iter()
            .find_map(|(id, node)| {
                (node.role() == role && node.label() == Some(label)).then_some(*id)
            })
            .unwrap_or_else(|| panic!("missing {label} control"))
    };
    let act = |cx: &mut VisualTestContext, id, action| {
        cx.simulate_accessibility_action(gpui::accesskit::ActionRequest {
            action,
            target_tree: gpui::accesskit::TreeId::ROOT,
            target_node: id,
            data: None,
        });
    };
    let focus = |cx: &mut VisualTestContext, id| {
        act(cx, id, gpui::AccessibleAction::Focus);
        draw(cx);
        assert_eq!(cx.take_accessibility_tree_update().unwrap().focus, id);
    };
    let held_escape = |cx: &mut VisualTestContext| {
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("escape").unwrap(),
            is_held: true,
            prefer_character_input: false,
        });
    };
    let sidebar = control(Role::Button, "Settings");
    for (label, open) in [
        ("All languages", (true, false)),
        ("All releases", (false, true)),
    ] {
        let filter = control(Role::ComboBox, label);
        act(cx, filter, gpui::AccessibleAction::Click);
        focus(cx, filter);
        assert_eq!(menus(cx), Some(open));
        cx.simulate_keystrokes("ctrl-escape");
        assert_eq!(menus(cx), Some(open));
        held_escape(cx);
        assert_eq!(menus(cx), Some(open));

        focus(cx, sidebar);
        cx.simulate_keystrokes("escape");
        assert_eq!(menus(cx), Some((false, false)));
        assert_eq!(shell.read_with(cx, |s, _| s.route.clone()), Route::Torrents);
        held_escape(cx);
        assert_eq!(shell.read_with(cx, |s, _| s.route.clone()), Route::Torrents);
    }
    cx.simulate_keystrokes("escape");
    assert_eq!(shell.read_with(cx, |s, _| s.route.clone()), Route::MyList);
}

#[gpui::test]
fn accepted_opener_keeps_close_owned_through_seen_persistence(tc: &mut TestAppContext) {
    let f = Fixture::new(tc);
    let instance = Arc::new(InstanceGuard::acquire(&f.profile.path).unwrap());
    let (shell, cx) = tc.add_window_view(|win, cx| {
        Shell::new(
            f.core.clone(),
            Arc::new(Mutex::new(None)),
            instance,
            win,
            cx,
        )
    });
    let workspace = f.load(&shell, cx);
    workspace.update(cx, |w, cx| w.close_test_list(cx));
    let open = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, win, cx| {
            w.test_open_torrent(Some(release()), win, cx)
        })
    };
    let writes =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.close_test_state().1);
    let seen = || {
        f.db.rss_seen_set()
            .unwrap()
            .contains("controlled-release-guid")
    };
    let opener = open(cx);
    assert_eq!(writes(cx), 1);
    let (quit, gate) = tokio::sync::oneshot::channel();
    shell.update(cx, |s, _| {
        s.close_test_gate = Some(gate);
        s.tray = None;
    });
    assert!(!cx.simulate_close());
    cx.run_until_parked();
    assert!(!shell.read_with(cx, |s, _| s.stopping));
    assert!(open(cx).is_closed());
    assert_eq!(writes(cx), 1);
    opener.send(Ok(())).unwrap();
    // Poll the opener while leaving the database write queued.
    f.runtime.block_on(async { tokio::task::yield_now().await });
    cx.run_until_parked();
    assert_eq!(writes(cx), 1);
    assert!(!seen());
    assert!(!shell.read_with(cx, |s, _| s.stopping));
    f.wait(cx, |cx| writes(cx) == 0);
    assert!(seen());
    workspace.read_with(cx, |w, _| assert!(w.test_torrent_error().is_empty()));
    f.wait(cx, |cx| shell.read_with(cx, |s, _| s.stopping));
    assert!(open(cx).is_closed());
    assert_eq!(writes(cx), 0);
    quit.send(()).unwrap();
    f.wait(cx, |cx| shell.read_with(cx, |s, _| s.close_test_quit));
    assert!(seen());
}

#[gpui::test]
fn rss_enter_respects_final_close_and_cancel(tc: &mut TestAppContext) {
    tc.update(bind_keys);
    let f = Fixture::new(tc);
    f.db.set_setting("rss_feeds", "[]").unwrap();
    let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/feed", endpoint.local_addr().unwrap());
    let instance = Arc::new(InstanceGuard::acquire(&f.profile.path).unwrap());
    let (shell, cx) = tc.add_window_view(|win, cx| {
        Shell::new(
            f.core.clone(),
            Arc::new(Mutex::new(None)),
            instance,
            win,
            cx,
        )
    });
    let workspace = f.load(&shell, cx);
    workspace.update(cx, |w, cx| w.close_test_list(cx));
    shell.update_in(cx, |s, win, cx| s.navigate(Route::Torrents, win, cx));
    let input = workspace.read_with(cx, |w, _| w.test_feed_input());
    let focus = input.update(cx, |field, cx| {
        field.set_value(&url, cx);
        field.focus_handle(cx)
    });
    let submit = |cx: &mut VisualTestContext| {
        cx.update(|win, app| win.focus(&focus, app));
        assert!(cx.update(|win, _| focus.is_focused(win)));
        cx.simulate_keystrokes("enter");
    };
    let writes =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.close_test_state().1);
    let (quit, gate) = tokio::sync::oneshot::channel();
    shell.update(cx, |s, _| {
        s.close_test_gate = Some(gate);
        s.tray = None;
    });

    f.db.0.lock().execute_batch("CREATE TRIGGER reject_feed BEFORE INSERT ON settings WHEN NEW.key='rss_feeds' BEGIN SELECT RAISE(ABORT, 'controlled feed failure'); END;").unwrap();
    submit(cx);
    assert_eq!(writes(cx), 1);
    assert!(!cx.simulate_close());
    assert!(!shell.read_with(cx, |s, _| s.stopping));
    workspace.update_in(cx, |w, win, cx| w.test_cancel_torrent_close(win, cx));
    f.wait(cx, |cx| writes(cx) == 0);
    assert!(!shell.read_with(cx, |s, _| s.closing));
    assert!(workspace.read_with(cx, |w, _| {
        w.test_torrent_error().contains("controlled feed failure")
    }));
    assert_eq!(
        f.db.get_setting("rss_feeds").unwrap().as_deref(),
        Some("[]")
    );

    f.db.0
        .lock()
        .execute_batch("DROP TRIGGER reject_feed")
        .unwrap();
    f.db.0
        .lock()
        .execute_batch(
            "CREATE TRIGGER reject_pref BEFORE INSERT ON settings
         WHEN NEW.key='native_preference:kurisu.list.dir'
         BEGIN SELECT RAISE(ABORT, 'controlled pref failure'); END;",
        )
        .unwrap();
    workspace.update_in(cx, |w, win, cx| w.close_test_preference(win, cx));
    assert!(!cx.simulate_close());
    f.wait(cx, |cx| {
        shell.read_with(cx, |s, _| s.modal_layer == Some(ModalLayer::BarrierError))
    });
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let barrier_tree = cx.take_accessibility_tree_update().unwrap();
    let (barrier_field_id, _) = barrier_tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == Role::TextInput && node.value() == Some(&url))
        .expect("RSS field in the barrier accessibility tree");
    let barrier_field_id = *barrier_field_id;
    cx.simulate_accessibility_action(gpui::accesskit::ActionRequest {
        action: gpui::AccessibleAction::Focus,
        target_tree: gpui::accesskit::TreeId::ROOT,
        target_node: barrier_field_id,
        data: None,
    });
    cx.simulate_keystrokes("enter");
    workspace.update_in(cx, |w, win, cx| w.test_remove_torrent_feed(win, cx));
    assert_eq!(writes(cx), 0, "barrier admitted a torrent feed write");
    assert_eq!(
        f.db.get_setting("rss_feeds").unwrap().as_deref(),
        Some("[]")
    );
    click(cx, "cancel-failed-barrier");
    f.wait(cx, |cx| shell.read_with(cx, |s, _| !s.closing));
    f.db.0
        .lock()
        .execute_batch("DROP TRIGGER reject_pref")
        .unwrap();
    click(cx, "retry-preferences");
    f.wait(cx, |cx| {
        workspace.read_with(cx, |w, _| !w.close_test_preference_work())
    });

    submit(cx);
    assert_eq!(writes(cx), 1);
    assert!(!cx.simulate_close());
    assert!(!shell.read_with(cx, |s, _| s.stopping));
    f.wait(cx, |cx| shell.read_with(cx, |s, _| s.stopping));
    let saved = vec![url.clone()];
    assert_eq!(f.runtime.block_on(f.core.get_rss_feeds()).unwrap(), saved);

    let late = format!("{url}/late");
    input.update(cx, |field, cx| field.set_value(&late, cx));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.take_accessibility_tree_update().unwrap();
    assert!(
        tree.nodes.iter().any(|(_, node)| {
            node.role() == Role::Dialog && node.label() == Some("Closing Kurisu")
        }),
        "closing dialog missing from the accessibility tree"
    );
    let (field_id, field) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == Role::TextInput && node.value() == Some(&late))
        .expect("RSS field in the closing accessibility tree");
    let field_id = *field_id;
    assert!(field.supports_action(gpui::AccessibleAction::Focus));
    assert!(!field.is_disabled());
    assert!(workspace.read_with(cx, |w, _| w.close_test_state().0));
    cx.simulate_keystrokes("enter");
    assert_eq!(writes(cx), 0);
    cx.simulate_accessibility_action(gpui::accesskit::ActionRequest {
        action: gpui::AccessibleAction::Focus,
        target_tree: gpui::accesskit::TreeId::ROOT,
        target_node: field_id,
        data: None,
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(writes(cx), 0, "late RSS submission admitted a write");
    quit.send(()).unwrap();
    f.wait(cx, |cx| shell.read_with(cx, |s, _| s.close_test_quit));
    assert_eq!(f.runtime.block_on(f.core.get_rss_feeds()).unwrap(), saved);
}
