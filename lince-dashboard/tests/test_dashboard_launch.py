import json
import os
import runpy
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from unittest import TestCase


ROOT = Path(__file__).resolve().parents[2]
GUARD = ROOT / "lince-dashboard/lince-dashboard-guard"
RUNNER = ROOT / "sandbox/agent-sandbox"
TOKEN = "restore_42-A"
INIT_FAILED_EXIT = 105


class DashboardLaunchTest(TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home, self.dashboard, self.work, self.bin, self.mask = (
            self.root / name for name in ("home", "dashboard with spaces", "work", "bin", "mounted")
        )
        for folder in (self.home, self.dashboard, self.work, self.bin, self.mask):
            folder.mkdir()
        self.state = self.home / ".local/state/lince/dashboard-launch-v1"
        self.receipt = self.state / f"{TOKEN}.json"
        self.marker = self.root / "ran"
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "LINCE_STATUS_DIR": str(self.root / "status"),
            "PYTHONDONTWRITEBYTECODE": "1",
        }
        (self.bin / "python3").symlink_to(sys.executable)
        self.fixture = ["/usr/bin/env", f"HOME={self.root / 'overridden home'}", sys.executable, "-c",
                        "import os, sys; print(os.getcwd()); print(os.environ['HOME']); "
                        "open(sys.argv[1], 'w').write(sys.argv[2])", str(self.marker), "literal $HOME; * ' "]

    def command(self, *argv):
        return subprocess.run(argv, cwd=self.root, env=self.env, capture_output=True, text=True, timeout=6)

    def launch(self, argv=None, *, route="none", index=None, token=TOKEN):
        runner_option = [] if index is None else ["--runner-index", str(index)]
        return self.command(GUARD, "launch", "--token", token, "--dashboard-dir", self.dashboard,
                            "--workdir", self.work, "--route", route, *runner_option, "--",
                            *(self.fixture if argv is None else argv))

    def result(self, status, guard=GUARD):
        read = self.command(guard, "read", TOKEN)
        self.assertEqual(read.returncode, 0, read.stderr)
        record = json.loads(read.stdout)
        self.assertEqual(record["token"], TOKEN)
        self.assertRegex(record["execution"], r"^[a-f0-9]{32}$")
        self.assertEqual(record["status"], status)
        return record

    def refused(self, process, reason, *, mount_policy=True):
        self.assertEqual(process.returncode, 1, process.stdout + process.stderr)
        receipt = self.result("rejected")
        self.assertIn(reason, receipt["reason"])
        self.assertEqual(receipt.get("reason_kind"), "mount_policy" if mount_policy else None)
        self.assertFalse(self.marker.exists())

    def write(self, relative, text):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def script(self, path, body):
        script = self.write(path, "#!/bin/sh\n" + body)
        script.chmod(0o755)
        return script

    def v2(self, points):
        self.write("home/.config/lince/lince.toml",
                   f'version = "2.0"\n[filesystem]\nmask_mount_points = {json.dumps(points)}\n')

    def legacy(self, points, backend="agent-sandbox", command="/bin/true"):
        return self.write("home/.agent-sandbox/config.toml", f"""
[sandbox]
backend = {json.dumps(backend)}
auto_expose_path = false
persist_toolchains = false
mask_mount_points = {json.dumps(points)}
[security]
block_git_push = false
landlock = false
graceful_interrupt = false
[snapshot]
auto_config = false
auto_project = false
[agents.fixture]
command = {json.dumps(command)}
default_args = []
""")

    def managed(self, *extra, prefix=("/usr/bin/env", "LINCE_AGENT_ID=fixture")):
        argv = [*prefix, "agent-sandbox", "run", "--agent", "fixture", "-p", str(self.work), *extra]
        return self.launch(argv, route="agent-sandbox", index=len(prefix))

    def use_runner(self):
        (self.bin / "agent-sandbox").symlink_to(RUNNER)

    def fixture_bwrap(self):
        self.script("bin/bwrap", f'test -f {shlex.quote(str(self.receipt))} || exit 99\n'
                    f'printf "%s\\n" "$@" > {shlex.quote(str(self.marker))}\n')

    def test_empty_policy_preserves_literal_argv_and_cwd_before_overridden_home(self):
        self.legacy([str(self.mask)])
        self.v2([])
        launched = self.launch()
        self.assertEqual(launched.returncode, 0, launched.stderr)
        self.assertEqual(launched.stdout.splitlines(), [str(self.work), str(self.root / "overridden home")])
        self.assertEqual(self.marker.read_text(), self.fixture[-1])
        self.assertNotIn("reason", self.result("accepted"))
        self.assertEqual(stat.S_IMODE(self.receipt.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.state.stat().st_mode), 0o700)

    def test_native_rerun_token_revalidates_and_replaces_acceptance(self):
        self.assertEqual(self.launch().returncode, 0)
        first = self.result("accepted")
        self.assertEqual(first["generation"], 1)
        self.marker.unlink()
        self.legacy([str(self.mask)])
        self.refused(self.launch(), "route is unmanaged")
        second = self.result("rejected")
        self.assertNotEqual(second["execution"], first["execution"])
        self.assertEqual(second["generation"], 2)
        self.v2([])
        self.assertEqual(self.launch().returncode, 0)
        self.assertEqual(self.result("accepted")["generation"], 3)

    def test_invalid_generation_state_cannot_relabel_receipt_or_allow_launch(self):
        self.assertEqual(self.launch().returncode, 0)
        generation = self.state / f"{TOKEN}.generation"
        self.assertEqual(stat.S_IMODE(generation.stat().st_mode), 0o600)
        generation.write_text("invalid")
        self.assertEqual(self.command(GUARD, "read", TOKEN).returncode, 1)
        self.marker.unlink()
        result = self.launch()
        self.assertEqual(result.returncode, INIT_FAILED_EXIT, result.stdout + result.stderr)
        self.assertIn("invalid dashboard launch generation", result.stderr)
        self.assertFalse(self.receipt.exists())
        self.assertFalse(self.marker.exists())

    def test_failed_rerun_init_keeps_old_outcome_but_new_token_recovers(self):
        self.assertEqual(self.launch().returncode, 0)
        old = self.result("accepted")
        self.marker.unlink()
        self.state.chmod(0o755)
        failed = self.launch()
        self.assertEqual(failed.returncode, INIT_FAILED_EXIT, failed.stdout + failed.stderr)
        self.assertIn("cannot initialize launch state", failed.stderr)
        self.assertFalse(self.marker.exists())
        self.state.chmod(0o700)
        self.assertEqual(self.result("accepted"), old)
        self.assertEqual(self.launch(token="new-attempt").returncode, 0)
        read = self.command(GUARD, "read", "new-attempt")
        self.assertEqual(read.returncode, 0, read.stderr)
        fresh = json.loads(read.stdout)
        self.assertEqual((fresh["generation"], fresh["status"]), (1, "accepted"))
        self.assertNotEqual(fresh["execution"], old["execution"])
        self.assertTrue(self.marker.exists())

    def test_read_does_not_return_receipt_from_across_generation_transition(self):
        self.assertEqual(self.launch().returncode, 0)
        receipt_class = runpy.run_path(str(ROOT / "sandbox/mount_masking.py"))["DashboardLaunchResult"]
        reader = receipt_class(TOKEN, self.home)
        read_private = reader._read_private

        def read_then_rerun(fd, name, limit):
            raw = read_private(fd, name, limit)
            if name == self.receipt.name:
                self.assertEqual(self.launch().returncode, 0)
            return raw

        reader._read_private = read_then_rerun
        with self.assertRaisesRegex(FileNotFoundError, "changed during read"):
            reader.read()
        self.assertEqual(self.result("accepted")["generation"], 2)

    def test_invalid_v2_does_not_fall_back_to_valid_empty_legacy(self):
        self.legacy([])
        self.write("home/.config/lince/lince.toml", 'version = "2.1"')
        self.refused(self.launch(), "newer lince")

    def test_local_definitions_in_both_roots_and_both_formats(self):
        self.v2([])
        for root in (self.dashboard, self.work):
            for relative, table in ((".lince/lince.toml", "filesystem"), (".agent-sandbox/config.toml", "sandbox")):
                with self.subTest(root=root, table=table):
                    config = self.write(root / relative, f"[{table}]\nmask_mount_points = []\n")
                    self.refused(self.launch(), f"[{table}].mask_mount_points is global-only; remove it from")
                    self.assertIn(str(config), self.result("rejected")["reason"])
                    config.unlink()

    def test_old_runner_allowed_only_with_empty_policy(self):
        self.script("bin/agent-sandbox", 'test "$1" = run || exit 2\n'
                    f'printf "%s" "$2" > {shlex.quote(str(self.marker))}\n')
        original = ["agent-sandbox", "run", "unchanged"]
        self.v2([str(self.mask)])
        self.refused(self.launch(original, route="agent-sandbox", index=0), "protocol 1 is unavailable")
        self.v2([])
        launched = self.launch(original, route="agent-sandbox", index=0)
        self.assertEqual(launched.returncode, 0, launched.stderr)
        self.assertEqual(self.marker.read_text(), "unchanged")
        self.result("accepted")

    def test_unrecognized_shape_or_route_never_probes(self):
        self.script("bin/agent-sandbox", f'touch {shlex.quote(str(self.marker))}\nprintf "1\\n"\n')
        self.v2([str(self.mask)])
        for route, index, reason in (("agent-sandbox", 0, "incompatible shape"), ("custom", 1, "unmanaged")):
            with self.subTest(route=route):
                self.refused(self.launch(["/usr/bin/env", "agent-sandbox", "run"], route=route, index=index), reason)

    def test_non_protocol_output_and_timeout_refuse_active_policy(self):
        self.v2([str(self.mask)])
        for probe in ('printf "1\\nextra\\n"', 'printf "1\\n"; exit 1', 'printf "1\\n"; exec /bin/sleep 20'):
            with self.subTest(probe=probe):
                self.script("bin/agent-sandbox", probe + "\n")
                self.refused(self.managed(), "protocol 1 is unavailable")

    def test_compatible_runner_uses_only_indexed_segment_and_preserves_wrappers(self):
        self.use_runner()
        self.legacy([str(self.mask)], backend="nono")
        self.fixture_bwrap()
        # Simulate a trusted wrapper altering PATH. The selected runner must
        # be the same absolute file probed before entering the wrapper.
        other = self.script("other/agent-sandbox", "exit 91\n")
        wrapper = self.script("bin/wrapper", f'export PATH={shlex.quote(str(other.parent))}:"$PATH"\n'
                              "test \"$1\" = 'literal ; $HOME' && test \"$PWD\" = \"$2\" || exit 92\n"
                              'shift 2\nexec "$@"\n')
        launched = self.managed("--backend", "agent-sandbox", "--", "hello; $HOME",
                                prefix=("/usr/bin/env", "LINCE_AGENT_ID=fixture", wrapper, "literal ; $HOME", self.work))
        self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
        options = self.marker.read_text().splitlines()
        self.assertIn(str(self.mask), [options[i + 1] for i, opt in enumerate(options) if opt == "--tmpfs"])
        self.assertIn("hello; $HOME", options)
        self.result("accepted")

    def test_managed_rerun_rechecks_v2_over_legacy(self):
        self.use_runner()
        self.fixture_bwrap()
        self.legacy([str(self.mask)])
        self.v2([])
        launched = self.managed()
        self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
        self.assertNotIn(str(self.mask), self.marker.read_text().splitlines())
        previous = self.result("accepted")
        self.assertEqual(previous["generation"], 1)
        self.marker.unlink()
        self.write("home/.config/lince/lince.toml", "invalid [")
        self.refused(self.managed(), "invalid [filesystem].mask_mount_points")
        retry = self.result("rejected")
        self.assertNotEqual(retry["execution"], previous["execution"])
        self.assertEqual(retry["generation"], 2)

    def test_managed_runner_rejects_non_bwrap_before_validating_mask_paths(self):
        self.use_runner()
        self.script("bin/nono", f'touch {shlex.quote(str(self.marker))}\n')
        self.legacy([str(self.root / "not a directory")], backend="nono")
        self.refused(self.managed(), "selected backend is 'nono'")

    def test_managed_runner_checks_both_roots_and_propagates_builder_refusal(self):
        self.use_runner()
        self.fixture_bwrap()
        hidden = self.script(self.mask / "hidden-agent", f'touch {shlex.quote(str(self.marker))}\n')
        self.legacy([str(self.mask)], command=str(hidden))
        for root, relative, table in ((self.dashboard, ".agent-sandbox/config.toml", "sandbox"),
                                       (self.work, ".lince/lince.toml", "filesystem")):
            with self.subTest(root=root):
                local = self.write(root / relative, f"[{table}]\nmask_mount_points = []\n")
                self.refused(self.managed(), str(local))
                local.unlink()
        self.refused(self.managed(), "hides a required executable")

    def test_managed_runner_does_not_switch_home_or_allow_duplicate_launch_flags(self):
        self.use_runner()
        self.legacy([str(self.mask)])
        self.refused(self.managed(prefix=("/usr/bin/env", f"HOME={self.root / 'wrong'}")),
                     "HOME differs from the host HOME", mount_policy=False)
        self.refused(self.managed("--dashboard-launch-dir", self.work), "requires exactly one", mount_policy=False)

    def test_missing_profile_is_an_ordinary_rejection(self):
        self.use_runner()
        self.legacy([])
        launched = self.managed("--sandbox-level", "missing-fixture-profile")
        self.assertIn("unknown sandbox level 'missing-fixture-profile'", launched.stderr)
        self.refused(launched, "agent-sandbox stopped before launch (exit 1)", mount_policy=False)

    def test_missing_guard_context_cannot_use_wrappers_home(self):
        self.use_runner()
        self.legacy([])
        self.fixture_bwrap()
        other = self.root / "other-home"
        other.mkdir()
        wrapper = self.script("bin/drop-context", f"export HOME={shlex.quote(str(other))}\n"
                              "unset LINCE_DASHBOARD_LAUNCH_HOST_HOME\n"
                              'exec "$@"\n')
        launched = self.managed(prefix=(wrapper,))
        self.assertEqual(launched.returncode, 1, launched.stdout + launched.stderr)
        self.assertIn("missing dashboard launch host context", launched.stderr)
        self.assertFalse((other / ".local/state").exists())
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.command(GUARD, "read", TOKEN).returncode, 3)
        # No host marker is needed for direct runs without dashboard flags.
        dry = self.command(RUNNER, "run", "--agent", "fixture", "-p", self.work, "--dry-run")
        self.assertEqual(dry.returncode, 0, dry.stdout + dry.stderr)
        self.assertIn("bwrap command that would be executed", dry.stdout)

    def test_managed_bwrap_uses_detected_relative_path_after_project_cwd_change(self):
        self.use_runner()
        self.legacy([str(self.mask)])
        project = self.root / "selected project"
        project.mkdir()
        self.env["PATH"] = "tools:" + self.env["PATH"]
        self.script(self.work / "tools/bwrap", f'printf "%s\\n" "$PWD" "$@" > {shlex.quote(str(self.marker))}\n')
        self.script(project / "tools/bwrap", "exit 74\n")
        launched = self.managed("-p", project)
        self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
        cwd, *options = self.marker.read_text().splitlines()
        self.assertEqual(cwd, str(project))
        self.assertIn(str(self.mask), [options[i + 1] for i, opt in enumerate(options) if opt == "--tmpfs"])
        self.result("accepted")

    def test_managed_project_overlaps_state_with_or_without_mount_policy(self):
        self.use_runner()
        self.fixture_bwrap()
        self.work = self.home
        for points, overlay in (([], self.state), ([str(self.home)], self.state),
                                ([str(self.state.parent)], self.state.parent)):
            with self.subTest(points=points):
                self.legacy(points)
                launched = self.managed()
                self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
                options = self.marker.read_text().splitlines()
                bind = max(i for i in range(len(options))
                           if options[i:i + 3] == ["--bind", str(self.home), str(self.home)])
                mask = max(i for i in range(len(options)) if options[i:i + 2] == ["--tmpfs", str(overlay)])
                self.assertLess(bind, mask)
                self.result("accepted")

    def test_managed_project_inside_receipt_directory_is_refused(self):
        self.use_runner()
        self.fixture_bwrap()
        self.legacy([])
        self.state.mkdir(parents=True, mode=0o700)
        self.refused(self.managed("-p", self.state), "inside the private dashboard launch receipt directory",
                     mount_policy=False)

    def test_managed_project_with_redirected_receipt_path_is_refused(self):
        self.use_runner()
        self.fixture_bwrap()
        self.work = self.home
        self.legacy([])
        (self.home / ".local").mkdir()
        other_state = self.root / "other-state"
        other_state.mkdir()
        (self.home / ".local/state").symlink_to(other_state, target_is_directory=True)
        self.refused(self.managed(), "symlink redirect overlapping the project", mount_policy=False)

    def test_real_bwrap_dashboard_overlays_preserve_writable_home_project(self):
        bwrap, unshare = shutil.which("bwrap"), shutil.which("unshare")
        if not (bwrap and unshare and sys.platform.startswith("linux")):
            self.skipTest("requires Linux with bwrap and unshare")
        ns = [unshare, "-Urmpf", "--mount-proc", "--"]
        capability = self.command(*ns, bwrap, "--ro-bind", "/", "/", "--", "/bin/true")
        if capability.returncode and any(reason in capability.stderr.lower() for reason in
                                         ("operation not permitted", "permission denied")):
            self.skipTest(f"namespace capability denied: {capability.stderr.strip()}")
        self.assertEqual(capability.returncode, 0, capability.stderr)

        self.use_runner()
        # The Landlock shim executes the runner's Python inside bwrap, where
        # the fixture's out-of-project /tmp/bin is intentionally not mounted.
        (self.bin / "python3").unlink()
        (self.bin / "bwrap").symlink_to(bwrap)
        self.work = self.home
        bundle = self.home / ".local/share/lince/dashboard-launch-v1"
        bundle.mkdir(parents=True)
        installed_guard = bundle / GUARD.name
        parser = bundle / "mount_masking.py"
        shutil.copy2(GUARD, installed_guard)
        shutil.copy2(RUNNER.with_name(parser.name), parser)
        installed_contents = {path: path.read_bytes() for path in (installed_guard, parser)}
        adjacent = self.write(bundle.parent / "other-project-data", "before")
        probe = self.write("home/probe.py", f"""\
import errno
from pathlib import Path

protected = [Path(path) for path in {[str(self.receipt), str(installed_guard), str(parser)]!r}]
for path in protected:
    assert not path.exists(), f'host file must be hidden inside bwrap: {{path}}'
for parent in {{parent for path in protected for parent in list(path.parents)[:4]}}:
    try:
        parent.rename(parent.with_name(parent.name + '.moved'))
    except OSError as error:
        assert error.errno == errno.EBUSY, error
    else:
        raise AssertionError(f'protected path entry was movable: {{parent}}')
(Path.cwd() / 'project-write').write_text('ok')
Path({str(adjacent)!r}).write_text('still writable')
for path in protected:
    try:
        path.write_text('namespace-local')
    except PermissionError:
        pass
""")
        for landlock in (False, True):
            with self.subTest(landlock=landlock):
                config = self.legacy([], command="/usr/bin/python3")
                text = config.read_text().replace("landlock = false", f"landlock = {str(landlock).lower()}")
                config.write_text(text + "\n[claude]\nuse_real_config = true\n")
                result = self.command(*ns, "/bin/sh", "-ec",
                                      'mount --make-rprivate /; mount -t tmpfs tmpfs /run/user; '
                                      'mkdir /run/user/0; exec "$@"', "fixture", installed_guard,
                                      "launch", "--token", TOKEN, "--dashboard-dir", self.dashboard,
                                      "--workdir", self.home, "--route", "agent-sandbox", "--runner-index", "0", "--",
                                      "agent-sandbox", "run", "--agent", "fixture", "--id", TOKEN, "-p", self.home,
                                      "--", probe)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((self.home / "project-write").read_text(), "ok")
                (self.home / "project-write").unlink()
                self.assertEqual(adjacent.read_text(), "still writable")
                adjacent.write_text("before")
                for path, original in installed_contents.items():
                    self.assertEqual(path.read_bytes(), original)
                self.result("accepted", guard=installed_guard)

    def test_missing_invalid_or_unwritable_outcome_never_runs_command(self):
        missing = self.command(GUARD, "read", TOKEN)
        self.assertEqual(missing.returncode, 3, missing.stderr)
        self.assertEqual(missing.stdout, "")
        self.assertIn("missing", missing.stderr)
        self.assertEqual(self.launch(token="../bad").returncode, INIT_FAILED_EXIT)
        self.assertFalse(self.state.exists())
        self.state.mkdir(parents=True, mode=0o755)
        self.state.chmod(0o755)
        self.v2([str(self.mask)])
        self.assertEqual(self.launch().returncode, INIT_FAILED_EXIT)
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.command(GUARD, "read", TOKEN).returncode, 1)

    def test_no_outcome_when_wrapper_never_reaches_compatible_runner(self):
        self.assertEqual(self.launch().returncode, 0)
        self.use_runner()
        early_exit = self.script("bin/early-exit", "exit 42\n")
        self.assertEqual(self.managed(prefix=(early_exit,)).returncode, 42)
        self.assertEqual(self.command(GUARD, "read", TOKEN).returncode, 3)

    def test_runner_protocol_probe_does_not_print_migration_warning(self):
        (self.home / ".claude-sandbox").mkdir()
        probe = self.command(RUNNER, "--dashboard-launch-protocol")
        self.assertEqual((probe.returncode, probe.stdout, probe.stderr), (0, "1\n", ""))
