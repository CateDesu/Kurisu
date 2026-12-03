pub const LICENSE: &str = include_str!("../../LICENSE");
pub const DEPENDENCIES: &str = include_str!(concat!(env!("OUT_DIR"), "/THIRD_PARTY_NOTICES.txt"));

#[cfg(target_os = "linux")]
pub fn install() -> std::io::Result<()> {
    if DEPENDENCIES.is_empty() {
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    install_in(
        executable
            .parent()
            .ok_or_else(|| std::io::Error::other("no install directory"))?,
        DEPENDENCIES,
    )
}

#[cfg(target_os = "linux")]
fn install_in(directory: &std::path::Path, dependencies: &str) -> std::io::Result<()> {
    install_in_with(directory, dependencies, std::time::SystemTime::now, |_| {})
}

#[cfg(target_os = "linux")]
fn install_in_with(
    directory: &std::path::Path,
    dependencies: &str,
    now: impl Fn() -> std::time::SystemTime,
    mut before_publish: impl FnMut(&std::path::Path),
) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};

    const MAX_STAGING_RETRIES: usize = 64;

    for (name, text) in [
        ("kurisu.LICENSE", LICENSE),
        ("kurisu.THIRD_PARTY_NOTICES.txt", dependencies),
    ] {
        let destination = directory.join(name);
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let nonce = now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_nanos();
        let staging_name = format!(".kurisu-notices-{}-{nonce}", std::process::id());
        let mut staging = directory.join(&staging_name);
        let mut attempt = 0;
        let mut file = loop {
            match std::fs::File::create_new(&staging) {
                Err(error)
                    if error.kind() == ErrorKind::AlreadyExists
                        && attempt < MAX_STAGING_RETRIES =>
                {
                    attempt += 1;
                    staging = directory.join(format!("{staging_name}-{attempt}"));
                }
                result => break result?,
            }
        };
        let mut staging_exists = true;
        let result = (|| {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            before_publish(&destination);
            // Publish complete text without replacing a concurrently created entry.
            let publish = std::fs::hard_link(&staging, &destination).or_else(|error| {
                if !links_unavailable(&error) {
                    return Err(error);
                }
                rename_new(&staging, &destination)?;
                staging_exists = false;
                Ok(())
            });
            match publish {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(()),
                Err(error) => return Err(error),
            }
            std::fs::File::open(directory)?.sync_all()
        })();
        drop(file);
        let cleanup = if staging_exists {
            std::fs::remove_file(staging)
        } else {
            Ok(())
        };
        result?;
        cleanup?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn links_unavailable(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported || error.raw_os_error() == Some(1)
}

#[cfg(target_os = "linux")]
fn rename_new(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    // RENAME_NOREPLACE keeps a concurrently created companion intact.
    #[cfg(any(
        all(target_arch = "x86_64", target_pointer_width = "64"),
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "loongarch64",
        target_arch = "x86",
        target_arch = "arm",
    ))]
    let result = {
        #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
        const SYS_RENAMEAT2: std::ffi::c_long = 316;
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "riscv32",
            target_arch = "loongarch64",
        ))]
        const SYS_RENAMEAT2: std::ffi::c_long = 276;
        #[cfg(target_arch = "x86")]
        const SYS_RENAMEAT2: std::ffi::c_long = 353;
        #[cfg(target_arch = "arm")]
        const SYS_RENAMEAT2: std::ffi::c_long = 382;
        const AT_FDCWD: std::ffi::c_long = -100;
        const RENAME_NOREPLACE: std::ffi::c_long = 1;
        unsafe extern "C" {
            fn syscall(number: std::ffi::c_long, ...) -> std::ffi::c_long;
        }
        unsafe {
            syscall(
                SYS_RENAMEAT2,
                AT_FDCWD,
                source.as_ptr(),
                AT_FDCWD,
                destination.as_ptr(),
                RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(not(any(
        all(target_arch = "x86_64", target_pointer_width = "64"),
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "loongarch64",
        target_arch = "x86",
        target_arch = "arm",
    )))]
    let result = {
        unsafe extern "C" {
            fn renameat2(
                old_dir: i32,
                old: *const std::ffi::c_char,
                new_dir: i32,
                new: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        unsafe { renameat2(-100, source.as_ptr(), -100, destination.as_ptr(), 1) }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

// Loaded directly because test_build.py compiles notices.rs standalone.
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code, clippy::duplicate_mod)]
#[path = "../../core/tests/fixtures/recovery.rs"]
mod recovery;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    struct TestDirectory(std::path::PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let directory = std::env::temp_dir().join(format!(
                "kurisu-notices-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_only_missing_kurisu_companions() {
        let directory = TestDirectory::new();
        install_in(&directory.0, "current dependency texts").unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.LICENSE")).unwrap(),
            LICENSE
        );
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt")).unwrap(),
            "current dependency texts"
        );
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 2);
        install_in(&directory.0, "updated dependency texts").unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt")).unwrap(),
            "current dependency texts"
        );
        std::fs::remove_file(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt")).unwrap();
        install_in(&directory.0, "updated dependency texts").unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt")).unwrap(),
            "updated dependency texts"
        );
    }

    #[test]
    fn preserves_unrelated_files_and_existing_companions() {
        use std::os::unix::fs::MetadataExt;

        let directory = TestDirectory::new();
        let names = [
            "LICENSE",
            "THIRD_PARTY_NOTICES.txt",
            "kurisu.LICENSE",
            "kurisu.THIRD_PARTY_NOTICES.txt",
            ".kurisu-notices-unrelated",
            ".kurisu-notices.lock",
        ];
        let originals: Vec<_> = names
            .iter()
            .map(|name| {
                let path = directory.0.join(name);
                std::fs::write(&path, format!("user text for {name}")).unwrap();
                (path.clone(), std::fs::metadata(path).unwrap().ino())
            })
            .collect();
        install_in(&directory.0, "new dependency texts").unwrap();
        for ((path, inode), name) in originals.iter().zip(names) {
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                format!("user text for {name}")
            );
            assert_eq!(std::fs::metadata(path).unwrap().ino(), *inode);
        }
        assert_eq!(
            std::fs::read_dir(&directory.0).unwrap().count(),
            names.len()
        );
    }

    #[test]
    fn preserves_symlinks_hardlinks_and_directories() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new();
        let license = directory.0.join("kurisu.LICENSE");
        let notices = directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt");
        let target = directory.0.join("user-text");
        symlink(&target, &license).unwrap();
        std::fs::create_dir(&notices).unwrap();
        install_in(&directory.0, "dependency texts").unwrap();
        assert_eq!(std::fs::read_link(&license).unwrap(), target);
        assert!(!target.exists());
        assert!(notices.is_dir());
        std::fs::remove_dir(&notices).unwrap();
        std::fs::write(&target, "user text").unwrap();
        std::fs::hard_link(&target, &notices).unwrap();
        install_in(&directory.0, "dependency texts").unwrap();
        assert_eq!(std::fs::read_link(license).unwrap(), target);
        assert_eq!(std::fs::read_to_string(target).unwrap(), "user text");
        assert_eq!(std::fs::read_to_string(notices).unwrap(), "user text");
    }

    #[test]
    fn preserves_user_files_created_before_publication() {
        use std::os::unix::fs::MetadataExt;

        let directory = TestDirectory::new();
        let mut originals = Vec::new();
        let before_publish = |destination: &std::path::Path| {
            assert!(!destination.exists());
            let text = format!("concurrent user text for {}", destination.display());
            let metadata = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        use std::io::Write;

                        let mut file = std::fs::File::create_new(destination).unwrap();
                        file.write_all(text.as_bytes()).unwrap();
                        file.metadata().unwrap()
                    })
                    .join()
                    .unwrap()
            });
            originals.push((destination.to_path_buf(), text, metadata));
        };
        install_in_with(
            &directory.0,
            "bundled dependency texts",
            std::time::SystemTime::now,
            before_publish,
        )
        .unwrap();
        assert_eq!(originals.len(), 2);
        for (path, text, original) in originals {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            let preserved = std::fs::metadata(path).unwrap();
            assert_eq!(preserved.dev(), original.dev());
            assert_eq!(preserved.ino(), original.ino());
        }
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 2);
    }

    #[test]
    fn retries_occupied_staging_names_without_touching_them() {
        use std::os::unix::fs::MetadataExt;

        let directory = TestDirectory::new();
        let prefix = format!(".kurisu-notices-{}-0", std::process::id());
        let occupied = ["", "-1"].map(|suffix| {
            let path = directory.0.join(format!("{prefix}{suffix}"));
            std::fs::write(&path, "another writer's text").unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();
            (path, inode)
        });

        install_in_with(
            &directory.0,
            "complete dependency texts",
            || std::time::UNIX_EPOCH,
            |_| {},
        )
        .expect("occupied staging names should not prevent companion publication");

        for (path, inode) in occupied {
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "another writer's text"
            );
            assert_eq!(std::fs::metadata(path).unwrap().ino(), inode);
        }
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.LICENSE")).unwrap(),
            LICENSE
        );
        assert_eq!(
            std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt")).unwrap(),
            "complete dependency texts"
        );
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 4);
    }

    #[test]
    fn concurrent_launches_publish_complete_companions() {
        let directory = TestDirectory::new();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    install_in(&directory.0, "complete dependency texts").unwrap();
                    assert_eq!(
                        std::fs::read_to_string(directory.0.join("kurisu.LICENSE")).unwrap(),
                        LICENSE
                    );
                    assert_eq!(
                        std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt"))
                            .unwrap(),
                        "complete dependency texts"
                    );
                });
            }
        });
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 2);
    }

    #[test]
    fn publishes_companions_without_hard_links() {
        use std::os::unix::fs::MetadataExt;

        if let Some(proof) = std::env::var_os("KURISU_NOTICES_NO_LINKS") {
            let probe_dir = TestDirectory::new();
            let probe = probe_dir.0.join(".kurisu-notices-probe");
            let probe_link = probe_dir.0.join("probe-destination");
            std::fs::write(&probe, b"probe").unwrap();
            let error = std::fs::hard_link(&probe, &probe_link)
                .expect_err("LD_PRELOAD shim must reject hard links");
            if std::env::var_os("KURISU_RECOVERY_LINK_ERRNO").as_deref()
                == Some(std::ffi::OsStr::new("perm"))
            {
                assert_eq!(error.raw_os_error(), Some(1), "expected EPERM, got {error}");
            } else {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported,
                    "expected EOPNOTSUPP, got {error}"
                );
            }
            std::fs::write(
                std::path::Path::new(&proof),
                b"verified hard_link fault before companion publication",
            )
            .unwrap();

            let directory = TestDirectory::new();
            install_in(&directory.0, "dependency texts").unwrap();
            assert_eq!(
                std::fs::read_to_string(directory.0.join("kurisu.LICENSE")).unwrap(),
                LICENSE
            );
            assert_eq!(
                std::fs::read_to_string(directory.0.join("kurisu.THIRD_PARTY_NOTICES.txt"))
                    .unwrap(),
                "dependency texts"
            );
            assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 2);

            let concurrent = TestDirectory::new();
            let mut originals = Vec::new();
            let before_publish = |destination: &std::path::Path| {
                let text = format!("concurrent user text for {}", destination.display());
                std::fs::write(destination, &text).unwrap();
                let metadata = std::fs::metadata(destination).unwrap();
                originals.push((destination.to_path_buf(), text, metadata));
            };
            install_in_with(
                &concurrent.0,
                "dependency texts",
                std::time::SystemTime::now,
                before_publish,
            )
            .unwrap();
            assert_eq!(originals.len(), 2);
            for (path, text, original) in originals {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
                let preserved = std::fs::metadata(path).unwrap();
                assert_eq!(preserved.dev(), original.dev());
                assert_eq!(preserved.ino(), original.ino());
            }
            assert_eq!(std::fs::read_dir(&concurrent.0).unwrap().count(), 2);
            return;
        }
        let test_name = match module_path!().split_once("::") {
            Some((_, rest)) => format!("{rest}::publishes_companions_without_hard_links"),
            None => "publishes_companions_without_hard_links".to_string(),
        };
        let sandbox = recovery::Sandbox::new("notices");
        let shim = sandbox.shim();
        for (label, errno) in [("opnotsupp", None), ("perm", Some("perm"))] {
            let proof = sandbox.0.join(format!("attempted-{label}"));
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", &test_name, "--nocapture"])
                .env("LD_PRELOAD", &shim)
                .env("KURISU_RECOVERY_NO_LINKS", "/.kurisu-notices-")
                .env("KURISU_NOTICES_NO_LINKS", &proof);
            if let Some(errno) = errno {
                command.env("KURISU_RECOVERY_LINK_ERRNO", errno);
            } else {
                command.env_remove("KURISU_RECOVERY_LINK_ERRNO");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(proof.is_file(), "{label}: child skipped proof");
        }
    }
}
