use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{
    AppContext, Context, Entity, FocusHandle, Render, Role, Window, div, prelude::*, px, rgb,
};
use kurisu_core::{Core, ProfileWait, Services, db_validate};

use crate::{
    components::{button, heading},
    platform::{self, InstanceError, InstanceGuard, NativePlatform},
    shell::{Quit, Shell, TabBackward, TabForward},
    theme::{BASE, DIM, ERROR, INK, sans_font},
};

#[cfg(all(test, target_os = "linux"))]
#[path = "../../core/tests/fixtures/recovery.rs"]
mod recovery;

struct DefaultPaths {
    native: PathBuf,
    previous_native: Option<PathBuf>,
}

fn default_paths() -> Result<DefaultPaths, String> {
    let native = directories::ProjectDirs::from("", "CateDesu", "kurisu-native")
        .ok_or("No user data directory available")?;
    let previous = native.data_dir().to_path_buf();
    let destination = native.data_local_dir().to_path_buf();
    Ok(DefaultPaths {
        previous_native: (previous != destination).then_some(previous),
        native: destination,
    })
}

fn prepare_profile_with(
    argument: Option<PathBuf>,
    wait: &ProfileWait,
    resolve_default: impl FnOnce() -> Result<DefaultPaths, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = argument {
        return platform::prepare_data_dir(Some(path), wait);
    }
    prepare_default(resolve_default()?, wait)
}

fn prepare_default(paths: DefaultPaths, wait: &ProfileWait) -> Result<PathBuf, String> {
    let current = platform::has_native_profile(&paths.native, wait)?;
    let previous = match paths.previous_native {
        Some(path) if platform::path_present(&path)? => {
            if !platform::has_native_profile(&path, wait)? {
                return Err(format!(
                    "An earlier native profile is incomplete at {}. Keep it for recovery before retrying.",
                    path.display()
                ));
            }
            Some(path)
        }
        _ => None,
    };
    if current && previous.is_some() {
        return Err("Two native profiles were found. Quit Kurisu and use --data-dir with the profile you want to keep.".into());
    }
    if let Some(path) = previous {
        return platform::prepare_data_dir(Some(path), wait);
    }
    platform::prepare_data_dir(Some(paths.native), wait)
}

struct Ready {
    core: Core,
    instance: Arc<InstanceGuard>,
}

enum OpenOutcome {
    Ready(Ready),
    Activated,
}

#[cfg(test)]
fn open_profile(
    argument: Option<PathBuf>,
    runtime: tokio::runtime::Handle,
) -> Result<OpenOutcome, String> {
    open_profile_with_wait(argument, runtime, &ProfileWait::new(Arc::default()))
}

fn open_profile_with_wait(
    argument: Option<PathBuf>,
    runtime: tokio::runtime::Handle,
    wait: &ProfileWait,
) -> Result<OpenOutcome, String> {
    let data_dir = prepare_profile_with(argument, wait, default_paths)?;
    let mut instance = match InstanceGuard::acquire_with_wait(&data_dir, wait) {
        Ok(instance) => instance,
        Err(InstanceError::Activated) => return Ok(OpenOutcome::Activated),
        Err(InstanceError::Declined) => {
            return Err(
                "This data profile is already open, and its window was minimized or hidden. Retry to bring it forward."
                    .into(),
            );
        }
        Err(InstanceError::Occupied) => {
            return Err(
                "This data profile is already open, but its window did not respond. Close the other instance or retry."
                    .into(),
            );
        }
        Err(InstanceError::Open(error)) => return Err(error),
    };
    db_validate::validate_database(&data_dir.join("kurisu.db")).map_err(|error| {
        format!(
            "The native profile could not be validated: {error:#}. Keep this profile and its sidecars for recovery before retrying. Profile: {}",
            data_dir.display()
        )
    })?;
    wait.check()?;
    let core = Core::open_with_wait(data_dir.clone(), runtime, Arc::new(NativePlatform), wait)?;
    if let Err(error) = instance.start_activation(&data_dir) {
        log::warn!("Could not enable profile window activation: {error}");
    }
    Ok(OpenOutcome::Ready(Ready {
        core,
        instance: Arc::new(instance),
    }))
}

pub(crate) struct Startup {
    argument: Option<PathBuf>,
    runtime: tokio::runtime::Handle,
    services: Arc<Mutex<Option<Services>>>,
    shell: Option<Entity<Shell>>,
    pending: bool,
    cancelled: Arc<AtomicBool>,
    error: String,
    focus: FocusHandle,
}

impl Drop for Startup {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Startup {
    pub(crate) fn new(
        argument: Option<PathBuf>,
        runtime: tokio::runtime::Handle,
        services: Arc<Mutex<Option<Services>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        window.on_window_should_close(cx, |_, cx| {
            cx.quit();
            true
        });
        cx.on_app_quit(|this, _| {
            this.cancelled.store(true, Ordering::Release);
            async {}
        })
        .detach();
        let mut startup = Self {
            argument,
            runtime,
            services,
            shell: None,
            pending: false,
            cancelled: Arc::default(),
            error: String::new(),
            focus,
        };
        startup.retry(window, cx);
        startup
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending || self.shell.is_some() {
            return;
        }
        self.pending = true;
        self.error.clear();
        let argument = self.argument.clone();
        let runtime = self.runtime.clone();
        let wait = ProfileWait::new(self.cancelled.clone());
        let job = self
            .runtime
            .spawn_blocking(move || open_profile_with_wait(argument, runtime, &wait));
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.cancelled.load(Ordering::Acquire) {
                    return;
                }
                this.pending = false;
                match result {
                    Ok(OpenOutcome::Ready(ready)) => {
                        *this.services.lock().unwrap() = Some(ready.core.start_services());
                        this.shell = Some(cx.new(|cx| {
                            Shell::new(
                                ready.core,
                                this.services.clone(),
                                ready.instance,
                                window,
                                cx,
                            )
                        }));
                    }
                    Ok(OpenOutcome::Activated) => cx.quit(),
                    Err(error) => {
                        log::error!("Kurisu startup: {error}");
                        this.error = error;
                        window.focus(&this.focus, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for Startup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(shell) = &self.shell {
            return shell.clone().into_any_element();
        }
        div()
            .id("kurisu-startup")
            .role(Role::Application)
            .aria_label("Kurisu")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .p(px(48.))
            .gap(px(18.))
            .bg(rgb(BASE))
            .text_color(rgb(INK))
            .font(sans_font())
            .text_size(px(15.))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .on_action(cx.listener(|_, _: &TabForward, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &TabBackward, window, cx| window.focus_prev(cx)))
            .child(heading(if self.pending {
                "Preparing Kurisu"
            } else {
                "Kurisu needs your attention"
            }))
            .child(if self.pending {
                div().text_color(rgb(DIM)).child(
                    "Opening your profile. A previous Kurisu process may need a moment to quit.",
                ).into_any_element()
            } else {
                div()
                    .id("startup-error")
                    .debug_selector(|| "startup-error".into())
                    .role(Role::Alert)
                    .aria_label(self.error.clone())
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .text_color(rgb(ERROR))
                    .child(self.error.clone())
                    .into_any_element()
            })
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .child(
                        button("startup-retry", "Retry", self.pending)
                            .debug_selector(|| "startup-retry".into())
                            .on_click(cx.listener(|this, _, window, cx| this.retry(window, cx))),
                    )
                    .child(
                        button("startup-quit", "Quit", false)
                            .debug_selector(|| "startup-quit".into())
                            .on_click(|_, _, cx| cx.quit()),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::platform::create_private_test_dir;
    use kurisu_core::Db;

    #[cfg(target_os = "linux")]
    #[test]
    fn prepared_validation_survives_process_death() {
        use recovery::{Process, Sandbox};
        use std::process::Command;

        const TEST: &str = "startup::tests::prepared_validation_survives_process_death";
        if let Some(profile) = std::env::var_os("KURISU_VALIDATION_PROFILE") {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            assert!(matches!(
                open_profile(Some(profile.into()), runtime.handle().clone())
                    .unwrap_or_else(|error| panic!("validation recovery failed: {error}")),
                OpenOutcome::Ready(_)
            ));
            return;
        }
        let sandbox = Sandbox::new("validation-crash");
        let shim = sandbox.shim();
        for recovery in [false, true] {
            let profile = sandbox.0.join(format!("profile-{recovery}"));
            let command = || {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", TEST, "--nocapture"])
                    .env("KURISU_VALIDATION_PROFILE", &profile);
                command
            };
            let arm = sandbox.0.join("arm");
            let gate = sandbox.0.join("gate");
            let ready = profile.join(".kurisu-native-init");
            if recovery {
                std::fs::write(&arm, []).unwrap();
                let mut child = Process(
                    command()
                        .env("LD_PRELOAD", &shim)
                        .env("KURISU_RECOVERY_OP", "renamed")
                        .env("KURISU_RECOVERY_MATCH", "/.kurisu-native-init")
                        .env("KURISU_RECOVERY_ARM", &arm)
                        .env("KURISU_RECOVERY_GATE", &gate)
                        .spawn()
                        .unwrap(),
                );
                child.gate(&gate);
                child.0.kill().unwrap();
                child.0.wait().unwrap();
                std::fs::remove_file(&gate).unwrap();
            }
            std::fs::write(&arm, []).unwrap();
            let mut child = Process(
                command()
                    .env("LD_PRELOAD", &shim)
                    .env("KURISU_RECOVERY_OP", "create")
                    .env("KURISU_RECOVERY_MATCH", "/.kurisu-validate-")
                    .env("KURISU_RECOVERY_AFTER", &ready)
                    .env("KURISU_RECOVERY_ARM", &arm)
                    .env("KURISU_RECOVERY_GATE", &gate)
                    .spawn()
                    .unwrap(),
            );
            child.gate(&gate);
            child.0.kill().unwrap();
            child.0.wait().unwrap();
            std::fs::remove_file(&arm).unwrap();
            std::fs::remove_file(&gate).unwrap();
            assert!(ready.join("kurisu.db").is_file());
            assert!(!profile.join("kurisu.db").exists());
            let unknown = ready.join("unrelated");
            std::fs::write(&unknown, b"preserve").unwrap();
            assert!(
                platform::data_dir(Some(profile.clone()))
                    .unwrap_err()
                    .contains("unexpected")
            );
            assert_eq!(std::fs::read(&unknown).unwrap(), b"preserve");
            std::fs::remove_file(unknown).unwrap();
            Process(command().spawn().unwrap()).success();
            Process(command().spawn().unwrap()).success();
            assert!(!ready.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fresh_profile_without_hard_links() {
        use recovery::{Process, Sandbox};
        use std::process::Command;

        const TEST: &str = "startup::tests::fresh_profile_without_hard_links";
        if let Some(profile) = std::env::var_os("KURISU_NO_LINK_PROFILE") {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let profile = PathBuf::from(profile);
            if std::env::var_os("KURISU_RECOVERY_COLLISION").is_some() {
                let error = open_profile(Some(profile), runtime.handle().clone())
                    .err()
                    .expect("the competing database should prevent publication");
                assert_eq!(
                    error,
                    std::io::Error::from_raw_os_error(libc::EEXIST).to_string()
                );
                return;
            }
            if let Ok(recovery) = std::env::var("KURISU_NO_LINK_RETRY") {
                let first_error = open_profile(Some(profile.clone()), runtime.handle().clone())
                    .err()
                    .expect("the requested storage fault was not exercised");
                if recovery == "record-directory" {
                    let ready = profile.join(".kurisu-native-init");
                    assert!(ready.join(".publish-by-move").is_file());
                    let error = open_profile(Some(profile.clone()), runtime.handle().clone())
                        .err()
                        .expect("retry should still wait for the move record sync");
                    assert_eq!(error, first_error);
                    assert!(ready.join("kurisu.db").is_file());
                    assert!(!profile.join("kurisu.db").exists());
                }
                std::fs::remove_file(std::env::var_os("KURISU_RECOVERY_ARM").unwrap()).unwrap();
                if recovery == "restart" {
                    return;
                }
            }
            assert!(matches!(
                open_profile(Some(profile), runtime.handle().clone())
                    .unwrap_or_else(|error| panic!("no-link recovery failed: {error}")),
                OpenOutcome::Ready(_)
            ));
            return;
        }
        let sandbox = Sandbox::new("no-links");
        let shim = sandbox.shim();
        let command = |profile: &std::path::Path| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .env("KURISU_NO_LINK_PROFILE", profile)
                .env("LD_PRELOAD", &shim)
                .env("KURISU_RECOVERY_NO_LINKS", "/.kurisu-native-init/");
            command
        };
        let profile = sandbox.0.join("fresh");
        create_private_test_dir(&profile);
        std::fs::write(profile.join("unrelated"), b"preserve").unwrap();
        Process(command(&profile).spawn().unwrap()).success();
        Process(command(&profile).spawn().unwrap()).success();
        assert_eq!(
            std::fs::read(profile.join("unrelated")).unwrap(),
            b"preserve"
        );
        assert!(!profile.join(".kurisu-native-init").exists());

        let profile = sandbox.0.join("eperm");
        Process(
            command(&profile)
                .env("KURISU_RECOVERY_LINK_ERRNO", "perm")
                .spawn()
                .unwrap(),
        )
        .success();
        Process(
            command(&profile)
                .env("KURISU_RECOVERY_LINK_ERRNO", "perm")
                .spawn()
                .unwrap(),
        )
        .success();

        let profile = sandbox.0.join("record-directory");
        let ready = profile.join(".kurisu-native-init");
        let arm = sandbox.0.join("arm");
        std::fs::write(&arm, []).unwrap();
        Process(
            command(&profile)
                .env("KURISU_NO_LINK_RETRY", "record-directory")
                .env("KURISU_RECOVERY_OP", "sync")
                .env("KURISU_RECOVERY_MATCH", &ready)
                .env("KURISU_RECOVERY_MATCH_EXACT", "1")
                .env("KURISU_RECOVERY_AFTER", ready.join(".publish-by-move"))
                .env("KURISU_RECOVERY_ARM", &arm)
                .spawn()
                .unwrap(),
        )
        .success();
        assert!(!ready.exists());

        for operation in ["create", "write", "sync"] {
            for recovery in ["retry", "restart"] {
                let profile = sandbox.0.join(format!("record-{operation}-{recovery}"));
                let arm = sandbox.0.join("arm");
                std::fs::write(&arm, []).unwrap();
                Process(
                    command(&profile)
                        .env("KURISU_NO_LINK_RETRY", recovery)
                        .env("KURISU_RECOVERY_OP", operation)
                        .env("KURISU_RECOVERY_MATCH", "/.publish-by-move")
                        .env("KURISU_RECOVERY_ARM", &arm)
                        .spawn()
                        .unwrap(),
                )
                .success();
                Process(command(&profile).spawn().unwrap()).success();
                assert!(!profile.join(".kurisu-native-init").exists());
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let profile = sandbox.0.join("partly-linked");
        let arm = sandbox.0.join("arm");
        let gate = sandbox.0.join("gate");
        std::fs::write(&arm, []).unwrap();
        let mut child = Process(
            command(&profile)
                .env_remove("KURISU_RECOVERY_NO_LINKS")
                .env("KURISU_RECOVERY_OP", "linked")
                .env("KURISU_RECOVERY_MATCH", "/kurisu.db")
                .env("KURISU_RECOVERY_ARM", &arm)
                .env("KURISU_RECOVERY_GATE", &gate)
                .spawn()
                .unwrap(),
        );
        child.gate(&gate);
        let started = std::time::Instant::now();
        let error = open_profile(Some(profile.clone()), runtime.handle().clone())
            .err()
            .unwrap();
        assert!(error.contains("initialization is busy"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let cancelled = Arc::new(AtomicBool::new(false));
        let wait = ProfileWait::new(cancelled.clone());
        std::thread::scope(|scope| {
            let contender = scope.spawn(|| {
                open_profile_with_wait(Some(profile.clone()), runtime.handle().clone(), &wait)
            });
            std::thread::sleep(std::time::Duration::from_millis(60));
            cancelled.store(true, Ordering::Release);
            let error = contender.join().unwrap().err().unwrap();
            assert!(error.contains("cancelled"), "{error}");
        });
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        std::fs::remove_file(&arm).unwrap();
        std::fs::remove_file(&gate).unwrap();
        Process(command(&profile).spawn().unwrap()).success();
        assert!(!profile.join(".kurisu-native-init").exists());

        for (index, (operation, name)) in [
            ("write", "/.publish-by-move"),
            ("sync", "/.publish-by-move"),
            ("renamed", "/.publish-by-move"),
            ("renamed", "/kurisu.db"),
            ("renamed", "/.kurisu-native-profile"),
        ]
        .into_iter()
        .enumerate()
        {
            let profile = sandbox.0.join(format!("interrupted-{index}"));
            let arm = sandbox.0.join("arm");
            let gate = sandbox.0.join("gate");
            std::fs::write(&arm, []).unwrap();
            let mut child = Process(
                command(&profile)
                    .env("KURISU_RECOVERY_OP", operation)
                    .env("KURISU_RECOVERY_MATCH", name)
                    .env("KURISU_RECOVERY_ARM", &arm)
                    .env("KURISU_RECOVERY_GATE", &gate)
                    .spawn()
                    .unwrap(),
            );
            child.gate(&gate);
            child.0.kill().unwrap();
            child.0.wait().unwrap();
            std::fs::remove_file(&arm).unwrap();
            std::fs::remove_file(&gate).unwrap();
            Process(command(&profile).spawn().unwrap()).success();
            Process(command(&profile).spawn().unwrap()).success();
            assert!(!profile.join(".kurisu-native-init").exists());
        }

        let profile = sandbox.0.join("collision");
        let arm = sandbox.0.join("arm");
        let gate = sandbox.0.join("gate");
        std::fs::write(&arm, []).unwrap();
        let mut child = Process(
            command(&profile)
                .env("KURISU_RECOVERY_OP", "renamed")
                .env("KURISU_RECOVERY_MATCH", "/.kurisu-native-init")
                .env("KURISU_RECOVERY_ARM", &arm)
                .env("KURISU_RECOVERY_GATE", &gate)
                .spawn()
                .unwrap(),
        );
        child.gate(&gate);
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        std::fs::remove_file(&arm).unwrap();
        std::fs::remove_file(&gate).unwrap();
        // The fixture creates the destination just before renameat2.
        Process(
            command(&profile)
                .env("KURISU_RECOVERY_COLLISION", profile.join("kurisu.db"))
                .spawn()
                .unwrap(),
        )
        .success();
        assert_eq!(
            std::fs::read(profile.join("kurisu.db")).unwrap(),
            b"preserve collision"
        );
        assert!(!profile.join(".kurisu-native-profile").exists());
        assert!(open_profile(Some(profile.clone()), runtime.handle().clone()).is_err());
        assert_eq!(
            std::fs::read(profile.join("kurisu.db")).unwrap(),
            b"preserve collision"
        );
    }

    struct TestPaths(PathBuf);

    impl TestPaths {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            #[cfg(windows)]
            let temporary =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA")).join("Temp");
            #[cfg(not(windows))]
            let temporary = std::env::temp_dir();
            std::fs::create_dir_all(&temporary).unwrap();
            let path = temporary.join(format!("kurisu-startup-{}-{nonce}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn defaults(&self) -> DefaultPaths {
            DefaultPaths {
                native: self.0.join("native"),
                previous_native: None,
            }
        }
    }

    impl Drop for TestPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn held_directory_lock_does_not_block_startup() {
        use std::time::{Duration, Instant};

        let paths = TestPaths::new();
        let lock = std::fs::File::open(&paths.0).unwrap();
        lock.try_lock().unwrap();
        let started = Instant::now();
        let error = platform::data_dir(Some(paths.0.clone())).unwrap_err();
        assert!(error.contains("lock profile directory"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let cancelled = Arc::new(AtomicBool::new(false));
        let wait = ProfileWait::new(cancelled.clone());
        std::thread::scope(|scope| {
            let contender =
                scope.spawn(|| platform::prepare_data_dir(Some(paths.0.clone()), &wait));
            std::thread::sleep(Duration::from_millis(60));
            cancelled.store(true, Ordering::Release);
            assert!(contender.join().unwrap().unwrap_err().contains("cancelled"));
        });
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                drop(lock);
            });
            platform::data_dir(Some(paths.0.clone())).unwrap();
        });
    }

    #[cfg(unix)]
    #[test]
    fn isolated_profile_is_private_and_rejects_linked_sidecars() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let paths = TestPaths::new();
        let native = platform::data_dir(Some(paths.0.join("isolated"))).unwrap();
        assert_eq!(
            std::fs::metadata(&native).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(native.join("kurisu.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let target = paths.0.join("unrelated");
        std::fs::write(&target, b"keep this file").unwrap();
        symlink(&target, native.join("kurisu.db-wal")).unwrap();
        let error = platform::data_dir(Some(native)).unwrap_err();
        assert!(error.contains("links"), "{error}");
        assert_eq!(std::fs::read(target).unwrap(), b"keep this file");
    }

    #[gpui::test]
    fn recovery_controls_remain_visible_with_long_errors(cx: &mut gpui::TestAppContext) {
        let paths = TestPaths::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (_startup, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            Startup {
                argument: Some(paths.0.join("isolated")),
                runtime: runtime.handle().clone(),
                services: Arc::new(Mutex::new(None)),
                shell: None,
                pending: false,
                cancelled: Arc::default(),
                error: "Keep your profile for recovery. ".repeat(200),
                focus,
            }
        });
        cx.run_until_parked();
        let error = cx.debug_bounds("startup-error").unwrap();
        let retry = cx.debug_bounds("startup-retry").unwrap();
        let quit = cx.debug_bounds("startup-quit").unwrap();
        assert!(error.size.height <= px(300.));
        assert!(retry.top() >= error.bottom());
        assert!(quit.top() >= error.bottom());
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(retry.bottom() <= viewport.height);
        assert!(quit.bottom() <= viewport.height);
    }

    #[test]
    fn damaged_native_wal_stops_before_open_and_preserves_pending_recovery() {
        let paths = TestPaths::new();
        let writer_path = paths.0.join("writer.db");
        let writer = Db::open(&writer_path).unwrap();
        writer
            .0
            .lock()
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint=0;
             INSERT INTO pending_change VALUES(42,7,'{\"progress\":6}');
             UPDATE pending_change SET payload='{\"progress\":7}' WHERE account_id=42 AND media_id=7;",
            )
            .unwrap();
        let native = platform::data_dir(Some(paths.defaults().native)).unwrap();
        let database = native.join("kurisu.db");
        let wal_path = native.join("kurisu.db-wal");
        std::fs::copy(&writer_path, &database).unwrap();
        let valid_wal = std::fs::read(paths.0.join("writer.db-wal")).unwrap();
        drop(writer);
        let mut damaged_wal = valid_wal.clone();
        let page_size = u32::from_be_bytes(valid_wal[8..12].try_into().unwrap()) as usize;
        let last_frame = valid_wal.len() - page_size - 24;
        assert_ne!(valid_wal[last_frame + 4..last_frame + 8], [0; 4]);
        damaged_wal[last_frame + 4..last_frame + 8].fill(0);
        std::fs::write(&wal_path, &damaged_wal).unwrap();
        let before = std::fs::read(&database).unwrap();
        let pending = |db: &Db| -> String {
            db.0.lock()
                .query_row(
                    "SELECT payload FROM pending_change WHERE account_id=42 AND media_id=7",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let control = paths.0.join("control.db");
        std::fs::copy(&database, &control).unwrap();
        std::fs::write(paths.0.join("control.db-wal"), &damaged_wal).unwrap();
        let db = Db::open(&control).unwrap();
        let integrity: String =
            db.0.lock()
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(pending(&db), r#"{"progress":6}"#);
        drop(db);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = match open_profile(Some(native.clone()), runtime.handle().clone()) {
            Err(error) => error,
            Ok(_) => panic!("Damaged WAL must stop startup"),
        };
        assert!(error.contains("WAL"), "{error}");
        assert_eq!(std::fs::read(&database).unwrap(), before);
        assert_eq!(std::fs::read(&wal_path).unwrap(), damaged_wal);
        assert!(!native.join("kurisu.db-shm").exists());

        std::fs::write(&wal_path, valid_wal).unwrap();
        let ready = open_profile(Some(native), runtime.handle().clone()).unwrap();
        assert!(matches!(ready, OpenOutcome::Ready(_)));
        drop(ready);
        let db = Db::open(&database).unwrap();
        assert_eq!(pending(&db), r#"{"progress":7}"#);
    }

    #[test]
    fn second_launch_activates_existing_profile_without_starting_services() {
        let paths = TestPaths::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let argument = Some(paths.0.join("isolated"));
        let first = open_profile(argument.clone(), runtime.handle().clone()).unwrap();
        let OpenOutcome::Ready(first) = first else {
            panic!("first launch must open the controlled profile")
        };
        std::thread::scope(|scope| {
            let contender = scope.spawn(|| open_profile(argument, runtime.handle().clone()));
            first.instance.wait_for_pending_activations(1);
            assert!(!contender.is_finished());
            first.instance.acknowledge_activations();
            assert!(matches!(
                contender.join().unwrap().unwrap(),
                OpenOutcome::Activated
            ));
        });
    }
}
