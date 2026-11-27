import hashlib
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest


ROOT = Path(__file__).resolve().parents[1]
INSTALLER = ROOT / "install-plugin.sh"


class PluginInstallTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_dir.cleanup)
        self.root = Path(self.temp_dir.name)
        self.home = self.root / "home"
        self.release = self.root / "release"
        self.bin_dir = self.root / "bin"
        self.tmp_dir = self.root / "tmp"
        self.module = self.root / "lince-dashboard"
        self.home.mkdir()
        self.release.mkdir()
        self.bin_dir.mkdir()
        self.tmp_dir.mkdir()
        (self.module / "plugin").mkdir(parents=True)
        (self.root / "sandbox").mkdir()
        shutil.copy2(ROOT / "lince-dashboard-guard", self.module)
        shutil.copy2(ROOT.parent / "sandbox/mount_masking.py", self.root / "sandbox")
        if INSTALLER.exists():
            shutil.copy2(INSTALLER, self.module / "install-plugin.sh")
        shutil.copy2(ROOT / "plugin/build.sh", self.module / "plugin/build.sh")
        self.command_log = self.root / "commands.log"

    def write_release(self, payload: bytes = b"release wasm", checksum: str | None = None) -> None:
        artifact = self.release / "lince-dashboard.wasm"
        artifact.write_bytes(payload)
        digest = checksum or hashlib.sha256(payload).hexdigest()
        (self.release / "SHA256SUMS").write_text(f"{digest}  lince-dashboard.wasm\n")

    def write_command(self, name: str, body: str) -> Path:
        command = self.bin_dir / name
        command.write_text("#!/usr/bin/env bash\nset -eu\n" + textwrap.dedent(body))
        command.chmod(0o755)
        return command

    def run_installer(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        installer = self.module / "install-plugin.sh"
        self.assertTrue(installer.exists(), f"missing installer: {installer}")
        return subprocess.run(
            ["/bin/bash", str(installer), *arguments],
            env={
                **os.environ,
                "HOME": str(self.home),
                "LINCE_RELEASE_BASE_URL": self.release.as_uri(),
                "LINCE_RELEASE_VERSION": "v2.0.0",
                "PATH": f"{self.bin_dir}:{os.environ['PATH']}",
                "COMMAND_LOG": str(self.command_log),
                "TMPDIR": str(self.tmp_dir),
            },
            capture_output=True,
            text=True,
            check=False,
        )

    @property
    def installed(self) -> Path:
        return self.home / ".config/zellij/plugins/lince-dashboard.wasm"

    @property
    def launch_dir(self) -> Path:
        return self.home / ".local/share/lince/dashboard-launch-v1"

    def assert_helper_installed(self) -> None:
        self.assertEqual((self.launch_dir / "mount_masking.py").read_bytes(),
                         (ROOT.parent / "sandbox/mount_masking.py").read_bytes())
        self.assertEqual(stat.S_IMODE((self.launch_dir / "lince-dashboard-guard").stat().st_mode), 0o755)
        self.assertEqual({entry.name for entry in self.launch_dir.iterdir()},
                         {"mount_masking.py", "lince-dashboard-guard"})

    def test_default_installs_verified_release_without_rust(self) -> None:
        self.write_release()
        for command in ("cargo", "rustc", "rustup"):
            self.write_command(command, f"echo {command} >> \"$COMMAND_LOG\"; exit 99\n")

        result = self.run_installer()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.installed.read_bytes(), b"release wasm")
        self.assert_helper_installed()
        self.assertFalse(self.command_log.exists(), self.command_log.read_text() if self.command_log.exists() else "")
        self.assertEqual(list(self.tmp_dir.iterdir()), [])
        self.assertEqual(
            (self.home / ".local/share/lince/release-version").read_text(),
            "v2.0.0\n",
        )

    def test_checksum_mismatch_keeps_existing_plugin(self) -> None:
        self.installed.parent.mkdir(parents=True)
        self.installed.write_bytes(b"known good")
        self.write_release(checksum="0" * 64)

        result = self.run_installer()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum", (result.stdout + result.stderr).lower())
        self.assertIn("--build-from-source", result.stdout + result.stderr)
        self.assertEqual(self.installed.read_bytes(), b"known good")
        self.assertEqual(list(self.installed.parent.glob(".lince-dashboard.wasm.new.*")), [])
        self.assertFalse(self.launch_dir.exists())

    def test_missing_helper_source_keeps_existing_plugin_and_release_version(self) -> None:
        self.installed.parent.mkdir(parents=True)
        self.installed.write_bytes(b"known good")
        self.write_release()
        (self.root / "sandbox/mount_masking.py").unlink()

        result = self.run_installer()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("mount_masking.py", result.stderr)
        self.assertEqual(self.installed.read_bytes(), b"known good")
        self.assertFalse((self.launch_dir.parent / "release-version").exists())
        self.assertEqual(list(self.launch_dir.iterdir()), [])

    def test_installed_helper_uses_bootstrap_python_without_requiring_it_on_path(self) -> None:
        self.write_release()
        self.write_command("python3", "exit 99\n")
        managed = self.home / ".local/share/lince/python/bin/python3"
        managed.parent.mkdir(parents=True)
        managed.symlink_to(sys.executable)
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        read = subprocess.run([self.launch_dir / "lince-dashboard-guard", "read", "missing"],
                              env={**os.environ, "HOME": str(self.home), "PATH": str(self.bin_dir)},
                              capture_output=True, text=True, check=False)
        self.assertEqual(read.returncode, 3, read.stderr)
        self.assertEqual(read.stdout, "")

    def test_uninstall_cleans_owned_helper_and_results_in_disposable_home(self) -> None:
        self.write_release()
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        state_dir = self.home / ".local/state/lince/dashboard-launch-v1"
        state_dir.mkdir(parents=True)
        (state_dir / "old.json").write_text("{}")
        (state_dir.parent / "unrelated").touch()
        (self.launch_dir / "unrelated").touch()
        shutil.copy2(ROOT / "uninstall.sh", self.module)
        (self.root / "lince-messages").mkdir()
        (self.root / "lince-messages/uninstall.sh").write_text("exit 0\n")

        uninstall = subprocess.run(["/bin/bash", self.module / "uninstall.sh"], input="y" + "n" * 32,
                                   env={**os.environ, "HOME": str(self.home)},
                                   capture_output=True, text=True, check=False)

        self.assertEqual(uninstall.returncode, 0, uninstall.stdout + uninstall.stderr)
        self.assertFalse(self.installed.exists())
        self.assertFalse(state_dir.exists())
        self.assertTrue((state_dir.parent / "unrelated").exists())
        self.assertEqual([entry.name for entry in self.launch_dir.iterdir()], ["unrelated"])

    def test_download_failure_does_not_fall_back_or_create_partial_plugin(self) -> None:
        for command in ("cargo", "rustc", "rustup"):
            self.write_command(command, f"echo {command} >> \"$COMMAND_LOG\"; exit 99\n")

        result = self.run_installer()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--build-from-source", result.stdout + result.stderr)
        self.assertFalse(self.installed.exists())
        self.assertFalse(self.command_log.exists(), self.command_log.read_text() if self.command_log.exists() else "")

    def test_checksum_manifest_must_name_the_release_artifact(self) -> None:
        self.write_release()
        (self.release / "SHA256SUMS").write_text(
            f"{hashlib.sha256(b'release wasm').hexdigest()}  another-file.wasm\n"
        )

        result = self.run_installer()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no valid checksum", (result.stdout + result.stderr).lower())
        self.assertFalse(self.installed.exists())

    def test_reinstall_replaces_plugin_and_keeps_backup(self) -> None:
        self.installed.parent.mkdir(parents=True)
        self.installed.write_bytes(b"old wasm")
        self.write_release(payload=b"new wasm")

        result = self.run_installer()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.installed.read_bytes(), b"new wasm")
        backups = list(self.installed.parent.glob("lince-dashboard.wasm.bak.*"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_bytes(), b"old wasm")

    def test_source_flag_uses_existing_build_path_and_skips_download(self) -> None:
        cargo = self.write_command(
            "cargo",
            """
            echo cargo >> "$COMMAND_LOG"
            mkdir -p target/wasm32-wasip1/release
            printf 'source wasm' > target/wasm32-wasip1/release/lince-dashboard.wasm
            """,
        )
        rustc = self.write_command("rustc", "echo rustc 1.90.0\n")
        self.write_command(
            "rustup",
            f"""
            case "${{1:-}} ${{2:-}}" in
                "which cargo") printf '%s\\n' '{cargo}' ;;
                "which rustc") printf '%s\\n' '{rustc}' ;;
                "target list") echo 'wasm32-wasip1 (installed)' ;;
                *) exit 0 ;;
            esac
            """,
        )

        result = self.run_installer("--build-from-source")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.installed.read_bytes(), b"source wasm")
        self.assert_helper_installed()
        self.assertEqual(self.command_log.read_text().splitlines(), ["cargo"])


if __name__ == "__main__":
    unittest.main()
