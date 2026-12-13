use super::*;

fn original() -> TrackingConfig {
    TrackingConfig {
        mode: "auto".into(),
        prompt_seconds: 91,
        auto_percent: 77,
        auto_ask: false,
        discord_enabled: false,
        mpv_ipc_socket: "/controlled-only.sock".into(),
    }
}

fn open_failed_read(f: &Fixture, w: &Entity<Workspace>, cx: &mut VisualTestContext) {
    original().save(&f.db).unwrap();
    f.db.0
        .lock()
        .execute_batch("UPDATE settings SET value=X'00' WHERE key='tracking_prompt_seconds'")
        .unwrap();
    assert!(
        f.db.get_settings_batch(&["tracking_prompt_seconds"])
            .is_err()
    );
    w.update_in(cx, |w, win, cx| {
        w.route = Route::Settings;
        w.enter_settings(win, cx);
        cx.notify();
    });
    f.wait(w, cx, "tracking read failure", |w| {
        !w.settings.cfg_loading && !w.restoring_session && w.preferences_loaded
    });
    w.read_with(cx, |w, _| {
        assert!(!w.settings.cfg_loaded, "failed read was marked loaded");
        assert!(w.settings.cfg_error.contains("Invalid column type Blob"));
        assert!(w.settings.save_error.is_empty() && w.settings.submitted.is_none());
        assert_eq!(w.active_writes, 0);
    });
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.update(|win, app| win.draw(app).clear(app));
    let bounds = cx
        .debug_bounds(selector)
        .expect("tracking control must render");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
}

#[gpui::test]
fn quit_aborted_settings_reads_do_not_populate_errors(tc: &mut TestAppContext) {
    let f = Fixture::new(tc);
    let (view, cx) = tc.add_window_view(|win, cx| Workspace::new(f.core.clone(), win, cx));
    view.update_in(cx, |w, win, cx| {
        w.route = Route::Settings;
        w.enter_settings(win, cx);
        w.check_settings_update(win, cx);
        assert!(w.settings.cfg_loading);
        assert!(w.settings.close_to_tray.loading);
        assert!(w.settings.auto_update.loading);
        assert!(w.settings.update_checking);
        w.cancel_reads_for_quit();
    });
    for _ in 0..8 {
        cx.run_until_parked();
        f.runtime.block_on(async { tokio::task::yield_now().await });
        cx.run_until_parked();
    }
    view.read_with(cx, |w, _| {
        assert!(w.stopping);
        assert!(w.settings.cfg_error.is_empty());
        assert!(w.settings.close_to_tray.load_error.is_empty());
        assert!(w.settings.auto_update.load_error.is_empty());
        assert!(w.settings.update_error.is_empty());
    });
}

#[gpui::test]
fn fenced_settings_retry_and_check_buttons_admit_no_reads(tc: &mut TestAppContext) {
    let f = Fixture::new(tc);
    let (view, cx) = tc.add_window_view(|win, cx| Workspace::new(f.core.clone(), win, cx));
    cx.simulate_resize(gpui::size(px(1100.), px(1500.)));
    open_failed_read(&f, &view, cx);
    view.update_in(cx, |w, win, cx| {
        w.settings.close_to_tray.loaded = false;
        w.settings.close_to_tray.load_error = "storage read failed".into();
        w.settings.auto_update.loaded = false;
        w.settings.auto_update.load_error = "storage read failed".into();
        w.request_close(CloseIntent::Window, win, cx);
        assert!(w.close_ready);
        cx.notify();
    });
    cx.update(|win, app| win.draw(app).clear(app));
    assert!(published_control(cx, "Check for updates").is_disabled());
    click(cx, "settings-retry-tracking");
    view.update_in(cx, |w, win, cx| {
        w.load_tracking_settings(win, cx);
        w.load_app_toggle(SettingKey::CloseToTray, win, cx);
        w.load_app_toggle(SettingKey::AutoUpdate, win, cx);
        w.check_settings_update(win, cx);
    });
    view.read_with(cx, |w, _| {
        assert!(!w.settings.cfg_loading);
        assert!(!w.settings.close_to_tray.loading);
        assert!(!w.settings.auto_update.loading);
        assert!(!w.settings.update_checking);
    });
}
