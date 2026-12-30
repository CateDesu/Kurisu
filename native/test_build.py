from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.util
import io
import json
import os
import select
import shutil
from pathlib import Path
import sys
import tempfile
import tarfile
import textwrap
import threading
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("native_build", Path(__file__).with_name("build.py"))
BUILD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BUILD)


class BuildVersionTests(unittest.TestCase):
    def test_discovery_uses_highest_published_stable_numeric_tag(self):
        releases = [
            {"tagName": "v1.0.0.9", "isDraft": False, "isPrerelease": False},
            {"tagName": "v1.0.0.77", "isDraft": False, "isPrerelease": False},
            {"tagName": "v2.0.0", "isDraft": True, "isPrerelease": False},
            {"tagName": "v3.0.0", "isDraft": False, "isPrerelease": True},
            {"tagName": "v4.0.0-beta", "isDraft": False, "isPrerelease": False},
            {"tagName": "6.0.0", "isDraft": False, "isPrerelease": False},
            {"tagName": "v65536.0.0", "isDraft": False, "isPrerelease": False},
            {"tagName": "v5.0.0"},
        ]
        self.assertEqual(BUILD.latest_stable(releases), "1.0.0.77")

    def test_latest_stable_compares_zero_padded_versions(self):
        equal = [
            {"tagName": "v1.1.0", "isDraft": False, "isPrerelease": False},
            {"tagName": "v1.1.0.0", "isDraft": False, "isPrerelease": False},
        ]
        self.assertEqual(BUILD.latest_stable(equal), "1.1.0")
        newer = [
            {"tagName": "v1.1.0", "isDraft": False, "isPrerelease": False},
            {"tagName": "v1.1.0.1", "isDraft": False, "isPrerelease": False},
        ]
        self.assertEqual(BUILD.latest_stable(newer), "1.1.0.1")
        major = [
            {"tagName": "v1.0.9.9", "isDraft": False, "isPrerelease": False},
            {"tagName": "v1.1.0", "isDraft": False, "isPrerelease": False},
        ]
        self.assertEqual(BUILD.latest_stable(major), "1.1.0")

    def test_missing_release_never_falls_back_to_package_version(self):
        for releases in ([], [{"tag_name": "6.0.0", "draft": False, "prerelease": False}]):
            with self.subTest(releases=releases), self.assertRaises(ValueError):
                BUILD.latest_stable(releases)

    def test_invalid_stamp_is_rejected(self):
        for value in ["", "v1.0.0", "1.0", "1.0.0.0.1", "1.0.0\n", "1.0.65536", "1.0.0-beta"]:
            with self.subTest(value=value), self.assertRaises(ValueError):
                BUILD.validate_version(value)

    def test_offline_build_requires_explicit_version_without_network(self):
        with patch.object(BUILD.subprocess, "run", side_effect=AssertionError("No subprocess expected")):
            with self.assertRaises(ValueError):
                BUILD.resolve_version(None, True)
            self.assertEqual(BUILD.resolve_version("1.0.0.77", True), "1.0.0.77")

    def test_paginated_discovery_uses_upstream_in_forks_and_allows_staging(self):
        page1 = [{"tag_name": f"v1.0.0.{i}", "draft": True, "prerelease": False} for i in range(100)]
        page2 = [{"tag_name": "v1.4.2", "draft": False, "prerelease": False}]
        response = BUILD.subprocess.CompletedProcess([], 0, stdout=json.dumps([page1, page2]))
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "Fork/Kurisu"}, clear=True), \
                patch.object(BUILD.subprocess, "run", return_value=response) as run:
            self.assertEqual(BUILD.resolve_version(None, False), "1.4.2")
            self.assertEqual(
                run.call_args.args[0],
                ["gh", "api", "--paginate", "--slurp", "repos/CateDesu/Kurisu/releases?per_page=100"],
            )
            with patch.dict(os.environ, {"KURISU_RELEASE_REPOSITORY": "Staging/Kurisu"}):
                self.assertEqual(BUILD.resolve_version(None, False), "1.4.2")
            self.assertEqual(
                run.call_args.args[0],
                ["gh", "api", "--paginate", "--slurp", "repos/Staging/Kurisu/releases?per_page=100"],
            )

    def test_sidecar_matches_artifact_and_existing_updater_format(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "kurisu-native"
            binary.write_bytes(b"abc")
            BUILD.write_sidecar(binary)
            self.assertEqual(
                binary.with_name("kurisu-native.sha256").read_text(),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  kurisu-native\n",
            )


class PackagingTests(unittest.TestCase):
    @unittest.skipUnless(os.name == "posix", "File link fixtures")
    def test_artifacts_and_notices_replace_links_without_touching_their_targets(self):
        for kind in ("symlink", "hardlink", "dangling"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                release = root / "release"
                release.mkdir()
                target = root / "unrelated"
                if kind != "dangling":
                    target.write_bytes(b"untouched")
                for name in ("binary", "binary.sha256", "LICENSE", "THIRD_PARTY_NOTICES.txt"):
                    link = release / name
                    if kind == "hardlink":
                        link.hardlink_to(target)
                    else:
                        link.symlink_to(target)
                inputs = [root / "LICENSE", root / "THIRD_PARTY_NOTICES.txt"]
                for source in inputs:
                    source.write_bytes(b"new companion")
                with BUILD.stage_artifact(release / "binary", inputs) as staged:
                    staged.write_bytes(b"new binary")
                if kind == "dangling":
                    self.assertFalse(target.exists())
                else:
                    self.assertEqual(target.read_bytes(), b"untouched")
                for output in release.iterdir():
                    self.assertFalse(output.is_symlink())
                    self.assertEqual(output.stat().st_nlink, 1)
                for source in inputs:
                    self.assertEqual((release / source.name).read_bytes(), b"new companion")

    def test_second_companion_failure_preserves_complete_previous_set(self):
        for operation in ("copy", "replace", "interrupt", "failed restore"):
            with self.subTest(operation=operation), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                release = root / "release"
                release.mkdir()
                inputs = [root / "LICENSE", root / "THIRD_PARTY_NOTICES.txt"]
                for source in inputs:
                    source.write_bytes(f"new {source.name}".encode())
                    (release / source.name).write_bytes(f"old {source.name}".encode())
                binary = release / "binary"
                binary.write_bytes(b"old binary")
                BUILD.write_sidecar(binary)
                original = {p.name: p.read_bytes() for p in release.iterdir()}
                copy, replace = shutil.copyfile, Path.replace

                def fail_copy(source, destination, **kwargs):
                    if source == inputs[1] and operation == "copy":
                        destination.write_bytes(b"partial")
                        raise OSError("fixture failure")
                    return copy(source, destination, **kwargs)

                def fail_replace(source, destination):
                    if source.name == inputs[1].name and operation == "replace":
                        raise OSError("fixture failure")
                    if source.name == "previous-2" and operation == "failed restore":
                        raise PermissionError("locked license")
                    result = replace(source, destination)
                    if source.name == inputs[0].name and operation in ("interrupt", "failed restore"):
                        raise KeyboardInterrupt("fixture failure")
                    return result

                error = KeyboardInterrupt if operation == "interrupt" else OSError
                message = "Recovery files are in" if operation == "failed restore" else "fixture failure"
                with patch.object(shutil, "copyfile", fail_copy), patch.object(Path, "replace", fail_replace):
                    with self.assertRaisesRegex(error, message):
                        with BUILD.stage_artifact(binary, inputs) as staged:
                            staged.write_bytes(b"new binary")
                if operation == "failed restore":
                    self.assertEqual((staged.parent / "previous-2").read_bytes(), original.pop("LICENSE"))
                    self.assertEqual((release / "LICENSE").read_bytes(), b"new LICENSE")
                    for name, content in original.items():
                        self.assertEqual((release / name).read_bytes(), content)
                else:
                    self.assertEqual({p.name: p.read_bytes() for p in release.iterdir()}, original)

    @unittest.skipUnless(sys.platform == "linux", "Linux bundle fixture")
    def test_interleaved_versions_keep_private_notices_and_matching_bundles(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "packaging").mkdir()
            for name in ("kurisu.png", "kurisu.desktop"):
                (root / "packaging" / name).write_text(name)
            package = BUILD.package_linux
            first_ready, second_started, second_entered = (threading.Event() for _ in range(3))
            current = threading.local()
            stages = []

            def notices(destination, offline, target):
                stages.append(destination)
                if current.version == "2.0.0":
                    second_entered.set()
                for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                    (destination / name).write_text(current.version)

            def run(command, **options):
                if command[0] == "cargo":
                    compiled = root / "target/fixture/release/kurisu-native"
                    compiled.parent.mkdir(parents=True, exist_ok=True)
                    compiled.write_text(options["env"]["KURISU_BUILD_VERSION"])
                    return
                version = Path(command[0]).read_text()
                stdout = version.encode() if command[1] == "--notices" else f"kurisu-native {version}"
                return BUILD.subprocess.CompletedProcess(command, 0, stdout=stdout)

            def package_with_gate(version, binary, release):
                if version == "1.0.0":
                    first_ready.set()
                    self.assertTrue(second_started.wait(3))
                    self.assertFalse(second_entered.wait(0.2))
                return package(version, binary, release)

            def build(version):
                current.version = version
                if version == "2.0.0":
                    self.assertTrue(first_ready.wait(3))
                    second_started.set()
                return BUILD.main(["--offline", "--build-version", version])

            versions = ["1.0.0", "2.0.0"]
            with (patch.object(BUILD, "ROOT", root), patch.object(BUILD, "build_target", return_value="fixture"),
                  patch.object(BUILD, "write_notices", notices), patch.object(BUILD.subprocess, "run", run),
                  patch.object(BUILD, "package_linux", package_with_gate), ThreadPoolExecutor(2) as pool):
                self.assertEqual(list(pool.map(build, versions)), [0, 0])
            self.assertEqual(len(set(stages)), 2)
            self.assertFalse(any(stage.exists() for stage in stages))
            for version in versions:
                with tarfile.open(root / f"target/release/bundle/Kurisu_{version}_linux-x64.tar.gz") as bundle:
                    for name in ("kurisu", "LICENSE", "THIRD_PARTY_NOTICES.txt"):
                        self.assertEqual(bundle.extractfile("Kurisu/" + name).read(), version.encode())

    def test_cleanup_failure_preserves_promotion_result(self):
        for promote in (False, True):
            with self.subTest(promote=promote), tempfile.TemporaryDirectory() as directory:
                bundle = Path(directory) / "bundle.tar.gz"
                bundle.write_bytes(b"previous archive")
                checksum = BUILD.write_sidecar(bundle)
                original = checksum.read_text()
                stderr = io.StringIO()

                with patch.object(BUILD.shutil, "rmtree", side_effect=OSError("fixture cleanup failure")), \
                        patch.object(BUILD.sys, "stderr", stderr):
                    if promote:
                        with BUILD.stage_artifact(bundle) as staged:
                            staged.write_bytes(b"new archive")
                    else:
                        with self.assertRaisesRegex(OSError, "fixture write failure"):
                            with BUILD.stage_artifact(bundle) as staged:
                                staged.write_bytes(b"partial archive")
                                raise OSError("fixture write failure")

                self.assertIn("fixture cleanup failure", stderr.getvalue())
                if promote:
                    self.assertEqual(bundle.read_bytes(), b"new archive")
                    digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
                    self.assertEqual(checksum.read_text(), f"{digest}  {bundle.name}\n")
                else:
                    self.assertEqual(bundle.read_bytes(), b"previous archive")
                    self.assertEqual(checksum.read_text(), original)

    def test_linux_packaging_failure_preserves_existing_bundle(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native"
            binary.write_bytes(b"new executable")
            archive = root / "target/release/bundle/Kurisu_1.2.3_linux-x64.tar.gz"
            archive.parent.mkdir(parents=True)
            archive.write_bytes(b"previous archive")
            BUILD.write_sidecar(archive)
            original = {path.name: path.read_bytes() for path in archive.parent.iterdir()}

            with patch.object(BUILD, "ROOT", root), self.assertRaises(FileNotFoundError):
                BUILD.package_linux("1.2.3", binary)

            self.assertEqual({path.name: path.read_bytes() for path in archive.parent.iterdir()}, original)

    @unittest.skipUnless(sys.platform == "linux", "Linux bundle fixture")
    def test_same_version_bundle_failure_preserves_the_entire_release(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            release = root / "target/release"
            (release / "bundle").mkdir(parents=True)
            archive = release / "bundle/Kurisu_1.2.3_linux-x64.tar.gz"
            binary = release / "kurisu-native"
            for artifact in (binary, archive):
                artifact.write_bytes(f"previous {artifact.name}".encode())
                BUILD.write_sidecar(artifact)
            for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                (release / name).write_bytes(f"previous {name}".encode())

            def snapshot():
                return {path: path.read_bytes() for path in release.rglob("*") if path.is_file()}

            def notices(destination, offline, target):
                for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                    (destination / name).write_bytes(f"new {name}".encode())

            def run(command, **options):
                if command[0] == "cargo":
                    compiled = root / "target/fixture/release/kurisu-native"
                    compiled.parent.mkdir(parents=True, exist_ok=True)
                    compiled.write_bytes(b"new executable")
                    return
                stdout = b"new THIRD_PARTY_NOTICES.txt" if command[1] == "--notices" else "kurisu-native 1.2.3\n"
                return BUILD.subprocess.CompletedProcess(command, 0, stdout=stdout)

            original = snapshot()
            replace = Path.replace

            def fail_archive(source, destination):
                if destination == blocked and source.name == blocked.name:
                    raise PermissionError("fixture archive promotion failure")
                return replace(source, destination)

            args = ["--offline", "--build-version", "1.2.3"]
            with (patch.object(BUILD, "ROOT", root), patch.object(BUILD, "build_target", return_value="fixture"),
                  patch.object(BUILD, "write_notices", notices), patch.object(BUILD.subprocess, "run", run)):
                # Missing packaging inputs fail before any output is replaced.
                with (patch.object(Path, "replace", side_effect=AssertionError("premature promotion")),
                      patch.object(BUILD.sys, "stderr", io.StringIO()) as stderr):
                    self.assertEqual(BUILD.main(args), 1)
                self.assertIn("kurisu.png", stderr.getvalue())
                self.assertEqual(snapshot(), original)
                (root / "packaging").mkdir()
                for name in ("kurisu.png", "kurisu.desktop"):
                    (root / "packaging" / name).write_text(name)
                for blocked in (archive, archive.with_name(archive.name + ".sha256")):
                    with self.subTest(blocked=blocked.name), patch.object(Path, "replace", fail_archive):
                        with patch.object(BUILD.sys, "stderr", io.StringIO()) as stderr:
                            self.assertEqual(BUILD.main(args), 1)
                        self.assertIn("fixture archive promotion failure", stderr.getvalue())
                        self.assertEqual(snapshot(), original)
                        self.assertFalse(list(release.glob(".packaging-*")))

    def test_windows_packaging_failure_preserves_existing_bundle(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native.exe"
            binary.write_bytes(b"new executable")
            installer = root / "target/release/bundle/Kurisu-Native_1.2.3_x64-install.exe"
            installer.parent.mkdir(parents=True)
            installer.write_bytes(b"previous installer")
            BUILD.write_sidecar(installer)
            original = {path.name: path.read_bytes() for path in installer.parent.iterdir()}

            def fail_compiler(command, **_):
                output = next(value.removeprefix("/DOUTPUT=") for value in command if value.startswith("/DOUTPUT="))
                Path(output).write_bytes(b"partial installer")
                raise BUILD.subprocess.CalledProcessError(1, command)

            with patch.object(BUILD, "ROOT", root), patch.object(BUILD.shutil, "which", return_value="makensis"), \
                    patch.object(BUILD.subprocess, "run", side_effect=fail_compiler), \
                    self.assertRaises(BUILD.subprocess.CalledProcessError):
                BUILD.package_windows("1.2.3", binary)

            self.assertEqual({path.name: path.read_bytes() for path in installer.parent.iterdir()}, original)

    def test_checksum_write_failure_preserves_existing_bundle(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "bundle.tar.gz"
            archive.write_bytes(b"previous archive")
            checksum = BUILD.write_sidecar(archive)
            old_checksum = checksum.read_bytes()

            def fail_checksum(staged):
                staged.with_name(checksum.name).write_bytes(b"partial checksum")
                raise OSError("fixture write failure")

            with patch.object(BUILD, "write_sidecar", side_effect=fail_checksum), self.assertRaises(OSError):
                with BUILD.stage_artifact(archive) as staged:
                    staged.write_bytes(b"new archive")

            self.assertEqual(archive.read_bytes(), b"previous archive")
            self.assertEqual(checksum.read_bytes(), old_checksum)
            self.assertEqual(set(archive.parent.iterdir()), {archive, checksum})

    def test_checksum_promotion_failure_restores_previous_bundle(self):
        for previous in (False, True):
            with self.subTest(previous=previous), tempfile.TemporaryDirectory() as directory:
                bundle = Path(directory) / "bundle.tar.gz"
                checksum = bundle.with_name(bundle.name + ".sha256")
                if previous:
                    bundle.write_bytes(b"previous archive")
                    BUILD.write_sidecar(bundle)
                original = {path.name: path.read_bytes() for path in bundle.parent.iterdir()}
                replace = Path.replace

                def fail_checksum(source, destination, checksum=checksum, replace=replace):
                    if destination == checksum:
                        raise PermissionError("fixture checksum promotion failure")
                    return replace(source, destination)

                with patch.object(Path, "replace", fail_checksum), self.assertRaises(PermissionError):
                    with BUILD.stage_artifact(bundle) as staged:
                        staged.write_bytes(b"new archive")

                self.assertEqual({path.name: path.read_bytes() for path in bundle.parent.iterdir()}, original)
                with BUILD.stage_artifact(bundle) as staged:
                    staged.write_bytes(b"new archive")
                digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
                self.assertEqual(checksum.read_text(), f"{digest}  {bundle.name}\n")

    def test_failed_bundle_restore_retains_recovery_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            bundle = Path(directory) / "bundle.tar.gz"
            bundle.write_bytes(b"previous archive")
            checksum = BUILD.write_sidecar(bundle)
            previous_checksum = checksum.read_bytes()
            replace = Path.replace

            def fail_restore_and_checksum(source, destination):
                if source.name != bundle.name:
                    raise PermissionError("fixture destination locked")
                return replace(source, destination)

            with patch.object(Path, "replace", fail_restore_and_checksum), \
                    self.assertRaisesRegex(OSError, "Recovery files are in"):
                with BUILD.stage_artifact(bundle) as staged:
                    staged.write_bytes(b"new archive")

            self.assertEqual((staged.parent / "previous").read_bytes(), b"previous archive")
            self.assertEqual(checksum.read_bytes(), previous_checksum)

    def test_linux_packaging_rejects_an_empty_payload(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native"
            (root / "packaging").mkdir()
            for path in (root / "LICENSE", root / "THIRD_PARTY_NOTICES.txt",
                         root / "packaging/kurisu.png", root / "packaging/kurisu.desktop"):
                path.write_text("fixture", encoding="utf-8")
            binary.touch()
            with patch.object(BUILD, "ROOT", root), self.assertRaisesRegex(ValueError, "kurisu-native"):
                BUILD.package_linux("1.2.3", binary)
            self.assertEqual(list((root / "target/release/bundle").iterdir()), [])

    def test_windows_packaging_rejects_an_empty_installer(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native.exe"
            binary.write_bytes(b"fixture executable")

            def empty_installer(command, **_):
                output = next(value.removeprefix("/DOUTPUT=") for value in command if value.startswith("/DOUTPUT="))
                Path(output).touch()

            with patch.object(BUILD, "ROOT", root), patch.object(BUILD.shutil, "which", return_value="makensis"), \
                    patch.object(BUILD.subprocess, "run", side_effect=empty_installer), \
                    self.assertRaisesRegex(ValueError, "install.exe"):
                BUILD.package_windows("1.2.3", binary)
            self.assertEqual(list((root / "target/release/bundle").iterdir()), [])

    def test_linux_archive_reproduces_bytes_after_input_mtime_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native"
            (root / "packaging").mkdir()
            files = [binary, root / "LICENSE", root / "THIRD_PARTY_NOTICES.txt",
                     root / "packaging/kurisu.png", root / "packaging/kurisu.desktop"]
            for path in files:
                path.write_text(path.name, encoding="utf-8")
                os.utime(path, (100, 100))
            with patch.object(BUILD, "ROOT", root):
                archive = BUILD.package_linux("1.2.3", binary)
                checksum = archive.with_name(archive.name + ".sha256")
                original = (archive.read_bytes(), checksum.read_bytes())
                for path in files:
                    os.utime(path, (200, 200))
                BUILD.package_linux("1.2.3", binary)
            self.assertEqual((archive.read_bytes(), checksum.read_bytes()), original)
            self.assertEqual(original[0][4:8], bytes(4))
            with tarfile.open(archive) as bundle:
                self.assertTrue(all(entry.mtime == entry.uid == entry.gid == 0 for entry in bundle))
                self.assertEqual(bundle.getmember("Kurisu/kurisu").mode, 0o755)

    @unittest.skipUnless(sys.platform == "linux", "Linux Cargo fixture")
    def test_forced_cargo_version_or_notices_preserve_existing_release_artifacts(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "src").mkdir()
            (root / ".cargo").mkdir()
            (root / "Cargo.toml").write_text('[package]\nname="kurisu-native"\nversion="1.2.3"\nedition="2024"\n')
            (root / ".cargo/config.toml").write_text(
                '[env]\nKURISU_BUILD_VERSION = { value = "9.9.9", force = true }\n')
            (root / "src/main.rs").write_text(
                'fn main() { if std::env::args().any(|arg| arg == "--notices") {'
                'print!("{}", include_str!(env!("KURISU_BUNDLED_NOTICES")));'
                '} else { println!("kurisu-native {}", env!("KURISU_BUILD_VERSION")); } }')
            (root / "packaging").mkdir()
            for name in ("kurisu.png", "kurisu.desktop"):
                (root / "packaging" / name).write_text("fixture")
            BUILD.subprocess.run(["cargo", "generate-lockfile", "--offline"], check=True, cwd=root)
            binary = root / "target/release/kurisu-native"
            binary.parent.mkdir(parents=True)
            archive = binary.parent / "bundle/Kurisu_1.2.3_linux-x64.tar.gz"
            archive.parent.mkdir()
            good = b'#!/bin/sh\nprintf "kurisu-native 1.2.3\\n"\n'
            binary.write_bytes(good)
            binary.chmod(0o755)
            archive.write_bytes(b"earlier bundle")
            for artifact in (binary, archive):
                BUILD.write_sidecar(artifact)
            for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                (binary.parent / name).write_text("earlier companion")
            existing = {path: path.read_bytes() for path in binary.parent.rglob("*") if path.is_file()}
            run = BUILD.subprocess.run

            def run_from_fixture(command, **options):
                return run(command, cwd=root, **options)

            def notices(destination, offline, target=None):
                for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                    (destination / name).write_text("current companion")

            with patch.object(BUILD, "ROOT", root), patch.object(BUILD, "write_notices", side_effect=notices), \
                    patch.object(BUILD.subprocess, "run", side_effect=run_from_fixture):
                args = ["--offline", "--build-version", "1.2.3"]
                self.assertEqual(BUILD.main(args), 1)
                compiled = root / "target" / BUILD.build_target() / "release/kurisu-native"
                self.assertEqual(run([compiled, "--version"], check=True, capture_output=True).stdout,
                                 b"kurisu-native 9.9.9\n")
                self.assertEqual({path: path.read_bytes() for path in existing}, existing)
                self.assertFalse(list(binary.parent.glob(".packaging-*")))
                stale = root / "stale-notices"
                stale.write_bytes(b"current companion\n")
                (root / ".cargo/config.toml").write_text(
                    '[env]\nKURISU_BUNDLED_NOTICES = { value = "' + str(stale) + '", force = true }\n')
                with patch.object(BUILD.sys, "stderr", io.StringIO()) as stderr:
                    self.assertEqual(BUILD.main(args), 1)
                self.assertIn("generated notices", stderr.getvalue())
                self.assertEqual(run([compiled, "--version"], check=True, capture_output=True).stdout,
                                 b"kurisu-native 1.2.3\n")
                self.assertEqual(run([compiled, "--notices"], check=True, capture_output=True).stdout, stale.read_bytes())
                self.assertEqual({path: path.read_bytes() for path in existing}, existing)
                self.assertFalse(list(binary.parent.glob(".packaging-*")))
                (root / ".cargo/config.toml").unlink()
                self.assertEqual(BUILD.main(args), 0)
            self.assertEqual(run([binary, "--version"], check=True, capture_output=True).stdout,
                             b"kurisu-native 1.2.3\n")
            with tarfile.open(archive) as bundle:
                self.assertEqual(bundle.extractfile("Kurisu/kurisu").read(), binary.read_bytes())
            for artifact in (binary, archive):
                digest = hashlib.sha256(artifact.read_bytes()).hexdigest()
                self.assertEqual(artifact.with_name(artifact.name + ".sha256").read_text(),
                                 f"{digest}  {artifact.name}\n")
            self.assertFalse(list(binary.parent.glob(f".{binary.name}-*")))

    def test_windows_release_embeds_runtime_and_stages_the_target_binary(self):
        for flags in ({"RUSTFLAGS": "-C opt-level=2"},
                      {"CARGO_ENCODED_RUSTFLAGS": "-C\x1fopt-level=2"},
                      {"CARGO_ENCODED_RUSTFLAGS": ""}):
            with self.subTest(flags=flags), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)

                def build(command, flags=flags, root=root, **options):
                    if command[0] == "cargo":
                        target = command[command.index("--target") + 1]
                        self.assertEqual(target, "x86_64-pc-windows-msvc")
                        environment = options["env"]
                        key = next(iter(flags))
                        self.assertTrue(environment[key].startswith(flags[key]))
                        self.assertTrue(environment[key].endswith("target-feature=+crt-static"))
                        compiled = root / "target" / target / "release/kurisu-native.exe"
                        compiled.parent.mkdir(parents=True)
                        compiled.write_bytes(b"standalone Windows executable")
                    elif command[0] == "makensis":
                        defines = dict(arg[2:].split("=", 1) for arg in command if arg.startswith("/D"))
                        self.assertFalse((root / "target/release/kurisu-native.exe").exists())
                        self.assertEqual(Path(defines["BINARY"]).read_bytes(), b"standalone Windows executable")
                        self.assertEqual(Path(defines["NOTICES"]).read_bytes(), b"THIRD_PARTY_NOTICES.txt")
                        Path(defines["OUTPUT"]).write_bytes(b"installer")
                        return
                    else:
                        self.assertEqual(Path(command[0]).read_bytes(), b"standalone Windows executable")
                    stdout = b"THIRD_PARTY_NOTICES.txt" if command[1] == "--notices" else "kurisu-native 1.1.0\n"
                    return BUILD.subprocess.CompletedProcess(command, 0, stdout=stdout)

                def notices(destination, offline, target=None):
                    self.assertEqual(target, "x86_64-pc-windows-msvc")
                    for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
                        (destination / name).write_text(name)

                installer = root / "target/release/bundle/Kurisu-Native_1.1.0_x64-install.exe"
                args = ["--offline", "--build-version", "1.1.0"]
                if "RUSTFLAGS" in flags:
                    args.append("--installer")
                with patch.object(BUILD, "ROOT", root), patch.object(BUILD.sys, "platform", "win32"), \
                        patch.dict(os.environ, flags, clear=True), \
                        patch.object(BUILD.shutil, "which", return_value="makensis"), \
                        patch.object(BUILD.subprocess, "run", side_effect=build), \
                        patch.object(BUILD, "write_notices", side_effect=notices):
                    self.assertEqual(BUILD.main(args), 0)
                if "--installer" in args:
                    self.assertEqual(installer.read_bytes(), b"installer")
                    self.assertTrue(installer.with_name(installer.name + ".sha256").is_file())
                staged = root / "target/release/kurisu-native.exe"
                self.assertEqual(staged.read_bytes(), b"standalone Windows executable")
                self.assertTrue(staged.with_name(staged.name + ".sha256").is_file())

    @unittest.skipUnless(sys.platform == "linux", "Linux release artifact")
    def test_linux_build_overrides_configured_target_and_embeds_current_notices(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "native"
            (root / "src").mkdir(parents=True)
            (root / "packaging").mkdir()
            (root / "Cargo.toml").write_text('[package]\nname="kurisu-native"\nversion="1.2.3"\nedition="2024"\n')
            for name in ("kurisu.png", "kurisu.desktop"):
                (root / "packaging" / name).write_text("fixture")
            environment = os.environ.copy()
            for name in ("CARGO_BUILD_TARGET", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "KURISU_BUNDLED_NOTICES"):
                environment.pop(name, None)
            target = BUILD.build_target()
            source = root / "src/main.rs"
            source.write_text('fn main() { if std::env::args().any(|s|s=="--version") { println!("kurisu-native 1.2.3"); } else { println!("old"); std::thread::sleep(std::time::Duration::from_secs(60)); } }')
            BUILD.subprocess.run(["cargo", "build", "--offline", "--release", "--target", target,
                                  "--manifest-path", str(root / "Cargo.toml"), "--target-dir", str(root / "target")],
                                 check=True, cwd=root, env=environment, capture_output=True, timeout=60)
            binary = root / "target/release/kurisu-native"
            binary.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(root / "target" / target / "release/kurisu-native", binary)
            shutil.copyfile(BUILD.ROOT / "build.rs", root / "build.rs")
            shutil.copyfile(BUILD.ROOT / "src/notices.rs", root / "src/notices.rs")
            license_text = (BUILD.ROOT.parent / "LICENSE").read_text()
            (root.parent / "LICENSE").write_text(license_text)
            shutil.copyfile(BUILD.ROOT / "src/main.rs", source)
            # Exercise the real entry point without opening a window or loading a user profile.
            (root / "src/lib.rs").write_text(textwrap.dedent('''\
                pub mod notices;

                pub fn run(profile: Option<std::path::PathBuf>) -> Result<(), String> {
                    let profile = profile.ok_or("test requires an explicit profile")?;
                    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
                    let directory = executable.parent().unwrap();
                    let installed = format!("{}:{}",
                        directory.join("kurisu.LICENSE").is_file(),
                        directory.join("kurisu.THIRD_PARTY_NOTICES.txt").is_file());
                    let capture = kurisu_core::updater::NOTICES_AT_CAPTURE.get();
                    std::fs::create_dir_all(&profile).map_err(|error| error.to_string())?;
                    std::fs::write(profile.join("started"), format!("{capture:?} -> {installed}"))
                        .map_err(|error| error.to_string())
                }
            '''))
            version_provider = root / "fixture-core"
            (version_provider / "src").mkdir(parents=True)
            (version_provider / "Cargo.toml").write_text(
                '[package]\nname="kurisu-core"\nversion="1.0.0"\nedition="2024"\n')
            (version_provider / "src/lib.rs").write_text(textwrap.dedent('''\
                pub mod updater {
                    pub static NOTICES_AT_CAPTURE: std::sync::OnceLock<(bool, bool)> =
                        std::sync::OnceLock::new();

                    pub fn current_version() -> &'static str {
                        env!("KURISU_BUILD_VERSION")
                    }

                    pub fn init_install_path() -> Result<(), String> {
                        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
                        let directory = executable.parent().unwrap();
                        NOTICES_AT_CAPTURE.set((
                            directory.join("kurisu.LICENSE").exists(),
                            directory.join("kurisu.THIRD_PARTY_NOTICES.txt").exists(),
                        )).unwrap();
                        if std::env::var_os("KURISU_FIXTURE_CAPTURE_ERROR").is_some() {
                            return Err("fixture capture error".into());
                        }
                        Ok(())
                    }
                }
            '''))
            with (root / "Cargo.toml").open("a") as manifest:
                manifest.write('[dependencies]\nlog="0.4"\nenv_logger="0.11"\n'
                               'kurisu-core={path="fixture-core"}\n')
            # Keep locked versions when resolving the smaller fixture offline.
            shutil.copyfile(BUILD.ROOT / "Cargo.lock", root / "Cargo.lock")
            BUILD.subprocess.run(["cargo", "metadata", "--offline", "--format-version", "1",
                                  "--filter-platform", target, "--manifest-path", str(root / "Cargo.toml")],
                                 check=True, env=environment, stdout=BUILD.subprocess.DEVNULL, timeout=60)
            def notices(destination, offline, selected=None):
                self.assertEqual(selected, target)
                (destination / "LICENSE").write_text(license_text)
                (destination / "THIRD_PARTY_NOTICES.txt").write_text("current embedded dependency texts")
            environment["CARGO_BUILD_TARGET"] = "unsupported-environment-target"
            running = BUILD.subprocess.Popen([binary], stdout=BUILD.subprocess.PIPE, text=True)
            try:
                self.assertTrue(select.select([running.stdout], [], [], 5)[0], "old binary did not start")
                self.assertEqual(running.stdout.readline(), "old\n")
                with patch.object(BUILD, "ROOT", root), patch.object(BUILD, "write_notices", side_effect=notices), \
                        patch.dict(os.environ, environment, clear=True):
                    self.assertEqual(BUILD.main(["--offline", "--build-version", "1.2.3"]), 0)
                self.assertIsNone(running.poll())
            finally:
                running.terminate()
                running.wait(timeout=5)
                running.stdout.close()
            embedded = BUILD.subprocess.run([binary, "--notices"], check=True, capture_output=True).stdout
            self.assertEqual(embedded, (binary.parent / "THIRD_PARTY_NOTICES.txt").read_bytes())
            with tarfile.open(root / "target/release/bundle/Kurisu_1.2.3_linux-x64.tar.gz") as archive:
                self.assertEqual(archive.extractfile("Kurisu/kurisu").read(), binary.read_bytes())
                self.assertEqual(archive.extractfile("Kurisu/THIRD_PARTY_NOTICES.txt").read(), embedded)
            installed = root / "bare-install"
            installed.mkdir()
            payload = installed / "kurisu"
            shutil.copy2(binary, payload)
            profile = root / "disposable-profile"

            def launch(*arguments, status=0, capture_error=False):
                launch_env = dict(environment, RUST_LOG="warn")
                launch_env.pop("KURISU_FIXTURE_CAPTURE_ERROR", None)
                if capture_error:
                    launch_env["KURISU_FIXTURE_CAPTURE_ERROR"] = "1"
                result = BUILD.subprocess.run([payload, *arguments], capture_output=True,
                                              text=True, env=launch_env, timeout=5)
                self.assertEqual(result.returncode, status, result.stderr)
                return result

            for option, expected in (("--license", license_text),
                                     ("--notices", "current embedded dependency texts"),
                                     ("--version", "kurisu-native 1.2.3\n")):
                with self.subTest(option=option):
                    result = launch("--data-dir", profile, option, capture_error=True)
                    self.assertEqual(result.stdout, expected)
                    self.assertEqual(result.stderr, "")
            help_result = launch("--help", capture_error=True)
            self.assertEqual(help_result.stderr, "")
            for option in ("--license", "--notices", "--version", "--data-dir"):
                self.assertIn(option, help_result.stdout)
            self.assertIn("--data-dir requires a path", launch("--data-dir", status=2).stderr)
            self.assertIn("Unknown option", launch("--unknown", status=2).stderr)
            self.assertFalse(profile.exists())
            self.assertEqual({path.name for path in installed.iterdir()}, {"kurisu"})
            originals = {}
            for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt", ".kurisu-notices-unrelated"):
                (installed / name).write_text(f"user text for {name}")
                originals[name] = (installed / name).stat().st_ino
            self.assertEqual(launch("--data-dir", profile).stderr, "")
            self.assertEqual((profile / "started").read_text(), "Some((false, false)) -> true:true")
            self.assertEqual((installed / "kurisu.LICENSE").read_text(), license_text)
            self.assertEqual((installed / "kurisu.THIRD_PARTY_NOTICES.txt").read_text(), "current embedded dependency texts")
            (installed / "kurisu.THIRD_PARTY_NOTICES.txt").write_text("user edited companion")
            companion_inode = (installed / "kurisu.THIRD_PARTY_NOTICES.txt").stat().st_ino
            (profile / "started").unlink()
            result = launch("--data-dir", profile, capture_error=True)
            self.assertIn("Could not capture the install path: fixture capture error", result.stderr)
            self.assertEqual((profile / "started").read_text(), "Some((true, true)) -> true:true")
            self.assertEqual((installed / "kurisu.THIRD_PARTY_NOTICES.txt").read_text(), "user edited companion")
            self.assertEqual((installed / "kurisu.THIRD_PARTY_NOTICES.txt").stat().st_ino, companion_inode)
            self.assertEqual(launch("--notices").stdout, "current embedded dependency texts")
            for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt", ".kurisu-notices-unrelated"):
                self.assertEqual((installed / name).read_text(), f"user text for {name}")
                self.assertEqual((installed / name).stat().st_ino, originals[name])
            self.assertEqual({path.name for path in installed.iterdir()}, {
                "kurisu", "LICENSE", "THIRD_PARTY_NOTICES.txt", ".kurisu-notices-unrelated",
                "kurisu.LICENSE", "kurisu.THIRD_PARTY_NOTICES.txt",
            })
            if os.geteuid() != 0:
                (installed / "kurisu.LICENSE").unlink()
                (installed / "kurisu.THIRD_PARTY_NOTICES.txt").unlink()
                (profile / "started").unlink()
                installed.chmod(0o555)
                try:
                    self.assertEqual(launch("--license").stdout, license_text)
                    self.assertEqual(launch("--notices").stdout, "current embedded dependency texts")
                    self.assertFalse((profile / "started").exists())
                    self.assertIn("Could not create companion notices", launch("--data-dir", profile).stderr)
                    self.assertEqual((profile / "started").read_text(), "Some((false, false)) -> false:false")
                    self.assertFalse((installed / "kurisu.LICENSE").exists())
                    self.assertFalse((installed / "kurisu.THIRD_PARTY_NOTICES.txt").exists())
                finally:
                    installed.chmod(0o755)

    @unittest.skipUnless(sys.platform == "linux", "Standalone Linux build script")
    def test_companion_notices_preserve_shared_directory_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "THIRD_PARTY_NOTICES.txt").write_text("fixture dependency texts")
            harness = root / "notices-tests"
            BUILD.subprocess.run(["rustc", "--edition=2024", "--test", str(BUILD.ROOT / "src/notices.rs"),
                                  "-o", str(harness)], check=True, env=dict(os.environ, OUT_DIR=str(root)))
            BUILD.subprocess.run([harness], check=True)

    @unittest.skipUnless(sys.platform == "linux", "Standalone Linux build script")
    def test_release_build_script_requires_nonempty_embedded_notices(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = root / "build-script"
            BUILD.subprocess.run(["rustc", str(BUILD.ROOT / "build.rs"), "-o", str(script)], check=True)
            environment = dict(os.environ, OUT_DIR=str(root), PROFILE="release")
            environment.pop("KURISU_BUNDLED_NOTICES", None)
            result = BUILD.subprocess.run([script], env=environment, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Release builds require dependency notices", result.stderr)
            source = root / "source-notices"
            source.write_text("")
            environment["KURISU_BUNDLED_NOTICES"] = str(source)
            result = BUILD.subprocess.run([script], env=environment, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("dependency notices are empty", result.stderr)
            source.write_text("current dependency notices")
            BUILD.subprocess.run([script], env=environment, check=True, capture_output=True)
            self.assertEqual((root / "THIRD_PARTY_NOTICES.txt").read_text(), "current dependency notices")

    def test_linux_packaging_refuses_an_arm_host_before_building(self):
        response = BUILD.subprocess.CompletedProcess([], 0, stdout="host: aarch64-unknown-linux-gnu\n")
        with patch.object(BUILD.sys, "platform", "linux"), \
                patch.object(BUILD.subprocess, "run", return_value=response) as run:
            with self.assertRaisesRegex(ValueError, "x86_64 Linux host"):
                BUILD.build_target()
            self.assertEqual(run.call_count, 1)

    def test_windows_installer_uses_expected_name(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "kurisu-native.exe"
            binary.write_bytes(b"native")
            def compile_installer(command, **_):
                output = next(value.removeprefix("/DOUTPUT=") for value in command if value.startswith("/DOUTPUT="))
                Path(output).write_bytes(b"installer")
            with patch.object(BUILD, "ROOT", root), patch.object(BUILD.shutil, "which", return_value="makensis"), \
                    patch.object(BUILD.subprocess, "run", side_effect=compile_installer) as run:
                BUILD.package_windows("1.1.0", binary)
            installer = root / "target/release/bundle/Kurisu-Native_1.1.0_x64-install.exe"
            self.assertTrue(installer.is_file())
            self.assertTrue(installer.with_name(installer.name + ".sha256").is_file())
            self.assertIn("/DWINDOWS_VERSION=1.1.0.0", run.call_args.args[0])

    def test_linux_fresh_bundle_has_normal_launcher_notices_icon_and_no_python(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "packaging").mkdir()
            binary = root / "kurisu-native"
            for name in ("kurisu-native", "LICENSE", "THIRD_PARTY_NOTICES.txt"):
                (root / name).write_text(name)
            binary.chmod(0o755)
            for name in ("kurisu.png", "kurisu.desktop"):
                (root / "packaging" / name).write_text(name)
            with patch.object(BUILD, "ROOT", root):
                path = BUILD.package_linux("1.1.0", binary)
            with tarfile.open(path) as archive:
                self.assertEqual(set(archive.getnames()), {
                    "Kurisu/kurisu", "Kurisu/LICENSE", "Kurisu/THIRD_PARTY_NOTICES.txt",
                    "Kurisu/kurisu.png", "Kurisu/kurisu.desktop",
                })
                self.assertEqual(archive.extractfile("Kurisu/kurisu").read(), b"kurisu-native")
                self.assertTrue(archive.getmember("Kurisu/kurisu").mode & 0o111)
            self.assertTrue(path.with_name(path.name + ".sha256").exists())

    def test_installer_retains_normal_identity_and_never_deletes_profile_trees(self):
        script = "\n".join(
            (BUILD.ROOT / "packaging" / name).read_text()
            for name in ("windows.nsi", "windows-registration.nsh")
        )
        for contract in ['Name "Kurisu"', 'InstallDir "$LOCALAPPDATA\\Kurisu"',
                         'Software\\CateDesu\\Kurisu', 'Uninstall\\Kurisu"',
                         'File /oname=kurisu.exe', 'Call EnsureStopped', 'Call un.EnsureStopped',
                         'CreateShortcut "$SMPROGRAMS\\Kurisu.lnk"', 'MUI_FINISHPAGE_RUN "$INSTDIR\\kurisu.exe"',
                         'Process32FirstW', 'kurisu-native.exe', 'THIRD_PARTY_NOTICES.txt', 'kurisu.ico']:
            self.assertIn(contract, script)
        self.assertNotIn('RMDir /r', script)
        self.assertNotIn('TerminateProcess', script)
        self.assertNotIn('taskkill', script)
        self.assertNotIn('Delete "$LOCALAPPDATA', script)
        self.assertNotIn('Delete "$APPDATA', script)
        self.assertIn('$CandidateDir == "$LOCALAPPDATA\\Programs\\Kurisu Native"', script)

    def test_installer_registration_ownership_and_partial_restore_contracts(self):
        windows_nsi = (BUILD.ROOT / "packaging/windows.nsi").read_text()
        registration_nsh = (BUILD.ROOT / "packaging/windows-registration.nsh").read_text()
        proof_ps1 = (BUILD.ROOT.parent / ".github/test-native-installer.ps1").read_text()

        self.assertIn("Var KeyOwned", windows_nsi)
        check_owner = windows_nsi.split("Function un.CheckRegistrationOwner", 1)[1].split("FunctionEnd", 1)[0]
        self.assertEqual(check_owner.count("StrCpy $KeyOwned 0"), 2)
        self.assertNotIn("$OwnsRegistration == -1", check_owner)
        finish_check = windows_nsi.split("Function un.FinishRegistrationCheck", 1)[1].split("FunctionEnd", 1)[0]
        self.assertIn("${AndIf} $KeyOwned == 0", finish_check)
        self.assertIn("StrCpy $RegFailed 1", finish_check)
        self.assertNotIn("StrCpy $OwnsRegistration -1", finish_check)

        self.assertIn("Var RegKeyBlocked", registration_nsh)
        restore_key = registration_nsh.split("!macro RestoreRegistrationKey", 1)[1].split("!macroend", 1)[0]
        self.assertIn("StrCpy $RegKeyBlocked 0", restore_key)
        self.assertIn("StrCpy $RegKeyBlocked 1", restore_key)
        self.assertIn("${AndIf} $RegKeyBlocked == 0", restore_key)
        delete_key_block = registration_nsh.split('DeleteRegKey /ifempty HKCU "${Path}"', 1)[1].split("${EndIf}", 1)[0]
        self.assertIn("StrCpy $RestoreFailed 1", delete_key_block)
        self.assertNotIn("StrCpy $RegFailed 1", delete_key_block)
        restore_value = registration_nsh.split("Function ${Prefix}RestoreRegistrationValue", 1)[1].split("FunctionEnd", 1)[0]
        self.assertIn("${If} $RegKeyBlocked != 0", restore_value)
        read_error_block = restore_value.split("Call ${Prefix}ReadRegistrationValue", 1)[1].split("${EndIf}", 1)[0]
        self.assertIn("StrCpy $RegFailed 0", read_error_block)
        self.assertIn("StrCpy $RestoreFailed 1", read_error_block)
        write_error_block = restore_value.rsplit("${If} $0 != 0", 1)[1].split("${EndIf}", 1)[0]
        self.assertIn("StrCpy $RestoreFailed 1", write_error_block)
        self.assertNotIn("StrCpy $RegFailed 1", write_error_block)
        shortcut_block = registration_nsh.split('Delete "$SMPROGRAMS\\Kurisu.lnk"', 1)[1].split("${EndIf}", 1)[0]
        self.assertIn('${OrIf} ${FileExists} "$SMPROGRAMS\\Kurisu.lnk"', shortcut_block)
        self.assertIn("StrCpy $RestoreFailed 1", shortcut_block)
        self.assertNotIn("StrCpy $RegFailed 1", shortcut_block)
        shortcut_ownership = registration_nsh.split("!macro ShortcutOwnership Prefix", 1)[1].split("!macroend", 1)[0]
        self.assertIn("Function ${Prefix}SplitPath", shortcut_ownership)
        self.assertEqual(shortcut_ownership.count("Call ${Prefix}SplitPath"), 2)
        self.assertEqual(shortcut_ownership.count("kernel32::GetShortPathNameW"), 4)
        self.assertNotIn("GetFullPathName /SHORT", shortcut_ownership)
        directory_identity = windows_nsi.split("!macro DirectoryIdentity Path Result", 1)[1].split("!macroend", 1)[0]
        self.assertIn("${If} $3 != 0", directory_identity)
        self.assertIn("${OrIf} $4 != 0", directory_identity)
        self.assertIn("${If} $3 != -1", directory_identity)
        self.assertIn("${OrIf} $4 != -1", directory_identity)
        self.assertIn("Goto candidate_identity_unavailable", windows_nsi)

        for mode in ("product-owned-arp-no-location", "arp-owned-product-no-location"):
            self.assertIn(mode, proof_ps1)
        self.assertIn("Shortcut or ARP write failure skipped restoring the product key", proof_ps1)
        self.assertIn("Locked shortcut delete failure skipped restoring registry keys", proof_ps1)
        self.assertNotIn("(Get-Item $key)", proof_ps1)


class InstallerVersionTests(unittest.TestCase):
    def run_installed_check(self, output, exit_code=0, version="7.8.9"):
        script = (BUILD.ROOT.parent / ".github/test-native-installer.ps1").read_text()
        before, invocation, _ = script.partition("\n'@ | python - $binary ($installer[0].Name)\n")
        self.assertTrue(invocation, "Installer proof must pass the binary path and installer filename")
        code = before.rsplit("@'\n", 1)[1]
        original_run = BUILD.subprocess.run

        def version_process(command, **options):
            self.assertEqual(command, ["/fixture/kurisu.exe", "--version"])
            return original_run(
                [sys.executable, "-c",
                 f"import sys; sys.stdout.write({output!r}); sys.exit({exit_code})"],
                **options,
            )

        with patch.object(sys, "argv", ["-", "/fixture/kurisu.exe", f"Kurisu-Native_{version}_x64-install.exe"]), \
                patch.object(BUILD.subprocess, "run", side_effect=version_process):
            exec(compile(code, "installer-version-check", "exec"), {"__name__": "__main__"})

    def test_installed_version_accepts_completed_native_output(self):
        for version in ("7.8.9", "1.2.3.4"):
            with self.subTest(version=version):
                self.run_installed_check(f"kurisu-native {version}\n", version=version)

    def test_installed_version_rejects_failed_process_even_with_valid_output(self):
        with self.assertRaises(BUILD.subprocess.CalledProcessError) as error:
            self.run_installed_check("kurisu-native 7.8.9\n", 7)
        self.assertEqual(error.exception.returncode, 7)
        self.assertEqual(error.exception.stdout, "kurisu-native 7.8.9\n")

    def test_installed_version_rejects_empty_or_wrong_output(self):
        for output in ("", "kurisu 7.8.9\n", "kurisu-native 7.8.9\nunexpected\n",
                       "kurisu-native 7.8.8\n", "kurisu-native ...\n"):
            with self.subTest(output=output), self.assertRaisesRegex(
                    SystemExit, "Installed executable version differs from the installer filename"):
                self.run_installed_check(output)


class DependencyNoticeTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.supplements = self.root / "supplements"
        self.supplements.mkdir()
        (self.supplements / "index.json").write_text("{}", encoding="utf-8")

    def package(self, name, text="Permission notice\n"):
        root = self.root / name
        root.mkdir()
        if text is not None:
            (root / "LICENSE").write_text(text, encoding="utf-8")
        return {"id": name, "name": name, "version": "1.0.0", "license": "MIT",
                "manifest_path": str(root / "Cargo.toml"), "repository": "https://example.org/" + name,
                "homepage": None, "authors": ["Example author"], "license_file": None}

    @staticmethod
    def metadata(packages, dependencies):
        return {"packages": packages, "resolve": {"root": packages[0]["id"], "nodes": [
            {"id": package["id"], "deps": [
                {"pkg": name, "dep_kinds": [{"kind": kind}]}
                for name, kind in dependencies.get(package["id"], [])
            ]} for package in packages
        ]}}

    def test_transitive_build_dependencies_included_and_dev_only_excluded(self):
        packages = [self.package(name) for name in ("app", "normal", "build", "transitive", "dev")]
        metadata = self.metadata(packages, {
            "app": [("normal", None), ("build", "build"), ("dev", "dev")],
            "normal": [("transitive", None)], "transitive": [("normal", None)],
        })
        self.assertEqual([p["name"] for p in BUILD.dependency_packages(metadata)],
                         ["app", "build", "normal", "transitive"])
        notices = BUILD.collect_notices(metadata, self.supplements)
        self.assertNotIn("dev@1.0.0", notices)
        self.assertIn("transitive@1.0.0: LICENSE", notices)
        self.assertIn("build@1.0.0: LICENSE", notices)
        self.assertEqual(notices.count("Permission notice\n"), 1)

    def test_missing_text_stops_packaging(self):
        metadata = self.metadata([self.package("missing", None)], {})
        (self.root / "missing/AUTHORS").write_text("Example author\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Missing license text for missing@1.0.0"):
            BUILD.collect_notices(metadata, self.supplements)

    def test_supplement_keeps_provenance_and_rejects_changed_declaration(self):
        metadata = self.metadata([self.package("missing", None)], {})
        (self.supplements / "permission.txt").write_text("Preserved upstream text\n", encoding="utf-8")
        (self.supplements / "index.json").write_text(json.dumps({"missing@1.0.0": {
            "license": "MIT", "provenance": "Published revision abc", "files": [
                {"path": "permission.txt", "name": "LICENSE", "source": "https://example.org/abc/LICENSE"}
            ]}}), encoding="utf-8")
        notices = BUILD.collect_notices(metadata, self.supplements)
        self.assertIn("Published revision abc", notices)
        self.assertIn("Preserved upstream text\n", notices)
        self.assertIn("Source: https://example.org/abc/LICENSE", notices)
        metadata["packages"][0]["license"] = "BSD-3-Clause"
        with self.assertRaisesRegex(ValueError, "License declaration changed"):
            BUILD.collect_notices(metadata, self.supplements)

    def test_nested_font_license_is_retained(self):
        package = self.package("with-font")
        font = self.root / "with-font/assets/font"
        font.mkdir(parents=True)
        (font / "license.txt").write_text("Font permission text\n", encoding="utf-8")
        notices = BUILD.collect_notices(self.metadata([package], {}), self.supplements)
        self.assertIn("with-font@1.0.0: assets/font/license.txt", notices)
        self.assertIn("Font permission text\n", notices)

    def test_windows_notices_use_binary_target_on_arm_host(self):
        metadata = self.metadata([self.package("app")], {})

        def tool_output(command, **options):
            if command[0] == "rustc":
                output = "host: aarch64-pc-windows-msvc\n"
            else:
                target = command[command.index("--filter-platform") + 1]
                self.assertEqual(target, "x86_64-pc-windows-msvc")
                output = json.dumps(metadata)
            return BUILD.subprocess.CompletedProcess(command, 0, stdout=output)

        with patch.object(BUILD.sys, "platform", "win32"), \
                patch.object(BUILD.subprocess, "run", side_effect=tool_output), \
                patch.object(BUILD, "collect_notices", return_value="notices"):
            BUILD.write_notices(self.root, offline=True)

    def test_metadata_preserves_unicode_under_windows_code_page(self):
        package = self.package("unicode", "Permission for Māori authors\n")
        package["authors"] = ["Māori author"]
        metadata = self.metadata([package], {})
        original_run = BUILD.subprocess.run
        original_notices = BUILD.collect_notices

        def tool_output(command, **options):
            if command[0] == "rustc":
                output = b"host: x86_64-pc-windows-msvc\n"
            else:
                self.assertEqual(command[:2], ["cargo", "metadata"])
                output = json.dumps(metadata, ensure_ascii=False).encode("utf-8")
            return original_run(
                [sys.executable, "-c", f"import sys; sys.stdout.buffer.write({output!r})"],
                **options,
            )

        with patch.object(BUILD.sys, "platform", "win32"), \
                patch.object(BUILD.subprocess, "run", side_effect=tool_output), \
                patch.object(BUILD.subprocess, "_text_encoding", return_value="cp1252"), \
                patch.object(BUILD, "collect_notices", side_effect=lambda value: original_notices(value, self.supplements)):
            BUILD.write_notices(self.root, offline=True)
        notices = (self.root / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        self.assertIn("Authors: Māori author", notices)
        self.assertIn("Permission for Māori authors", notices)


if __name__ == "__main__":
    unittest.main()
