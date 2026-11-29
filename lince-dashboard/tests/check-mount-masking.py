#!/usr/bin/env python3
"""Exercise mount masking through real dashboard restore, wizard and quick launch.

Requires Linux with private user/mount namespaces, bwrap, Zellij >= 0.45.1,
and a built dashboard WASM. The test creates disposable mounts and sessions.
"""

import argparse
from contextlib import contextmanager
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import runpy
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import uuid

ROOT = Path(__file__).resolve().parents[2]
AGENT = "mask-probe"
CASES = {
    "bwrap": ("agent-sandbox", True),
    "no-opt-in": ("none", False),
    "rejected": ("none", True),
    "rerun": ("none", False),
    "rerun-unobserved": ("none", False),
    "rerun-missing-guard": ("none", False),
    "rerun-state-init": ("none", False),
    "guard-missing": ("none", False),
    "missing-result": ("agent-sandbox", True),
    "static-runner": ("nono", True),
    "save-pending": ("none", False),
    "cancel-pending": ("agent-sandbox", False),
    "slow-setup": ("agent-sandbox", True),
    "minimal-refusal": ("none", False),
    "live-reload": ("agent-sandbox", True),
    "live-none": ("agent-sandbox", False),
    "live-local-dashboard-v2": ("agent-sandbox", False),
    "live-local-dashboard-legacy": ("agent-sandbox", False),
    "live-local-workdir-v2": ("agent-sandbox", False),
    "live-local-workdir-legacy": ("agent-sandbox", False),
    "live-invalid-global-v2": ("agent-sandbox", False),
    "live-missing-profile": ("agent-sandbox", False),
    "restore-levels": ("agent-sandbox", True),
    "summary": ("agent-sandbox", True),
    "summary-overrides": ("agent-sandbox", True),
    "summary-seatbelt-only": ("agent-sandbox", True),
    "summary-empty": ("agent-sandbox", False),
    "shadowed-workdir": ("agent-sandbox", True),
}
SUMMARY_CASES = {"summary", "summary-overrides", "summary-seatbelt-only", "summary-empty"}
UNMOUNTED_NAME = "unmounted %s dir"
SHADOW_REASON = "generated bwrap mount shadows the workdir"
LEVELS = ("normal", "permissive", "paranoid", "custom")
LIVE_PROBE = '''\
import json
import os
import time
from pathlib import Path

probe = Path(os.environ['LINCE_AGENT_ID'])
probe.mkdir()  # Duplicate executions must not replace our observations.
mount = Path.cwd().parent
link = mount.with_name('volume-link')
assert link.readlink() == mount  # The symlink itself must be present in the sandbox.

def read_sibling(path):
    try:
        return path.read_text()
    except (FileNotFoundError, PermissionError):
        return None

def observe(number):
    result = {'cwd': str(Path.cwd()), 'input': Path('project.txt').read_text(),
              'sibling': read_sibling(mount / 'sibling.txt'),
              'symlink_sibling': read_sibling(link / 'sibling.txt'),
              'custom': os.getenv('LINCE_TEST_CUSTOM')}
    temporary = probe / 'result.tmp'
    temporary.write_text(json.dumps(result))
    temporary.replace(probe / f'view-{number}.json')

observe(0)
for number in (1, 2):
    while not (probe / f'query-{number}').exists():
        if (probe / 'stop').exists():
            raise SystemExit(0)
        time.sleep(0.03)
    observe(number)
while not (probe / 'stop').exists():
    time.sleep(0.03)
'''
RERUN_CASES = {"rerun", "rerun-unobserved", "rerun-missing-guard", "rerun-state-init"}
ROWS = 24
# The compact dashboard writes its status on the bottom row. Zellij paints
# the floating agent pane above that row; its output cannot satisfy this check.
FOOTER = re.compile(rb"\x1b\[" + str(ROWS).encode() + rb";1H(.*?)(?=\x1b\[\d+;\d+H|$)", re.DOTALL)
ANSI = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")


def prepare(root, wasm, case):
    backend, opted_in = CASES[case]
    live = case.startswith("live-") or case == "restore-levels" or case in SUMMARY_CASES
    home, launch, mount, bin_dir = (root / name for name in ("home", "launch", "volume", "bin"))
    for path in (home / ".agent-sandbox/claude-config", launch, bin_dir, root / "runtime"):
        path.mkdir(parents=True, mode=0o700)
    project = mount / ("long-" + "p" * 145 if case == "minimal-refusal" else "project")
    if case == "shadowed-workdir":
        project = home / ".local/state/lince-messages/project"
    project.mkdir(parents=True)
    if case == "minimal-refusal":
        (project / ".lince").mkdir()
        (project / ".lince/lince.toml").write_text("[filesystem]\nmask_mount_points = []\n")
    (mount / "sibling.txt").write_text("outside the project\n")
    if live:
        (root / "volume-link").symlink_to(mount, target_is_directory=True)
    (project / "project.txt").write_text("inside the project\n")
    marker = project / "agent-ran.json"
    probe = project / "mount-probe.py"
    probe.write_text(
        "import json\n"
        "from pathlib import Path\n"
        "try:\n"
        "    Path('../sibling.txt').read_text()\n"
        "    sibling_readable = True\n"
        "except (FileNotFoundError, PermissionError):\n"
        "    sibling_readable = False\n"
        "result = {'cwd': str(Path.cwd()), 'input': Path('project.txt').read_text(),\n"
        "          'sibling_readable': sibling_readable}\n"
        "Path('agent-ran.tmp').write_text(json.dumps(result))\n"
        "Path('agent-ran.tmp').replace('agent-ran.json')\n"
    )
    if case in SUMMARY_CASES and opted_in:
        # A write beside the workdir must work in the ephemeral overlay, not
        # on the host volume. The agent must pass this check to publish its view.
        probe.write_text("from pathlib import Path\n"
                         "ephemeral = Path('../runner-pane-ephemeral.txt')\n"
                         "ephemeral.write_text('test only')\n"
                         "assert ephemeral.read_text() == 'test only'\n\n" + LIVE_PROBE)
    elif live:
        probe.write_text(LIVE_PROBE)
    if case in ("rerun", "rerun-missing-guard", "save-pending"):
        with probe.open("a") as file:
            file.write(f"import time\ntime.sleep({10 if case == 'save-pending' else 1.5})\n")
    if case == "cancel-pending":
        with probe.open("a") as file:
            file.write("import time\ntime.sleep(30)\n")
    if case == "rerun-state-init":
        with probe.open("a") as file:
            file.write("import time\nwhile not Path('exit-probe').exists():\n    time.sleep(0.05)\nraise SystemExit(105)\n")
    (home / ".agent-sandbox/config.toml").write_text(
        '[sandbox]\nbackend = "agent-sandbox"\nauto_expose_path = false\npersist_toolchains = false\n'
        f"mask_mount_points = {json.dumps([str(mount)] if opted_in else [])}\n"
        '[security]\nlandlock = false\nblock_git_push = false\n'
        f'[agents.{AGENT}]\ncommand = "/usr/bin/python3"\ndefault_args = '
        f'[{json.dumps(probe.name if case == "restore-levels" else str(probe))}]\n'
    )
    if case in ("live-none", "live-local-dashboard-legacy", "live-local-workdir-legacy"):
        write_v2(home, "[]")
    if case == "live-none":
        write_legacy_masks(home, [project.parent])  # v2 empty must win at startup.
    if case in SUMMARY_CASES and opted_in:
        unmounted = mount / UNMOUNTED_NAME
        unmounted.mkdir()
        write_v2(home, json.dumps([str(unmounted), str(mount)]))
        if case in ("summary-overrides", "summary-seatbelt-only"):
            with (home / ".config/lince/lince.toml").open("a") as config:
                config.write('[experimental]\nseatbelt_extra = "; fixture only"\n')
                if case == "summary-overrides":
                    config.write('raw_bwrap_args = ["--setenv", "LINCE_TEST_CUSTOM", "global"]\n'
                                 f'[experimental.agents.{AGENT}]\n'
                                 'raw_bwrap_args = ["--setenv", "LINCE_TEST_CUSTOM", "per-agent"]\n')
    (bin_dir / "agent-sandbox").symlink_to(ROOT / "sandbox/agent-sandbox")
    if live:
        # The real backend picker probes installed locations, not fixture PATH.
        local_bin = home / ".local/bin"
        local_bin.mkdir(parents=True)
        (local_bin / "agent-sandbox").symlink_to(bin_dir / "agent-sandbox")
    # As in install-plugin.sh: ship the guard alongside the unchanged shared
    # parser in the versioned host-HOME location. Use the real checkout runner.
    guard_dir = home / ".local/share/lince/dashboard-launch-v1"
    guard_dir.mkdir(parents=True)
    if case != "guard-missing":
        shutil.copy2(ROOT / "lince-dashboard/lince-dashboard-guard", guard_dir)
    shutil.copy2(ROOT / "sandbox/mount_masking.py", guard_dir)
    if case in ("rerun-unobserved", "save-pending"):
        # Block reads, never launches. Release them only after the guard
        # publishes the second receipt (or after the save attempt).
        python = home / ".local/share/lince/python/bin/python3"
        python.parent.mkdir(parents=True)
        python.write_text('#!/bin/sh\nif [ "$3" = read ]; then\n'
                          '  for _ in 1 2 3 4 5 6 7 8 9 10; do\n'
                          '    [ -e "$HOME/release-read" ] && break\n'
                          '    sleep 1\n'
                          '  done\nfi\nexec /usr/bin/python3 "$@"\n')
        python.chmod(0o755)
    # Fixture registration only; the dashboard launch path and sandbox runner are real.
    resolved = {"agents": {AGENT: {"display_name": "Mount probe", "short_label": "PROBE",
                                   "backend": "bwrap", "level": "normal",
                                   "command": ["/usr/bin/python3", str(probe)],
                                   "dashboard": {"pane_title_pattern": "mount-probe.py",
                                                   "has_native_hooks": True}}}}
    if live:
        resolved["agents"][AGENT]["variants"] = {"unsandboxed": {
            "display_name": "Mount probe (unsandboxed)", "short_label": "PROBE",
            "command": ["/usr/bin/python3", str(probe)], "has_native_hooks": True,
        }}
    if case == "static-runner":
        resolved["agents"][AGENT].update(backend="nono", level=None,
                                         command=["agent-sandbox", "run", "-p", "{project_dir}", "--agent", AGENT])
    (bin_dir / "lince-config").write_text(
        '#!/bin/sh\n[ "$1" = resolve ] || exit 2\ncat <<\'FIXTURE\'\n' + json.dumps(resolved) + "\nFIXTURE\n"
    )
    wrapper = ('while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done\n'
               '[ "$#" -gt 0 ] || exit 2\nshift\nexec "$@"\n')
    if case in ("slow-setup", "cancel-pending"):
        wrapper = ('touch "$PWD/setup-started"\n'
                   'while [ ! -e "$PWD/continue-setup" ]; do sleep 0.1; done\n' + wrapper)
    (bin_dir / "lince-msg-host").write_text('#!/bin/sh\n' + ('exit 42\n' if case == "missing-result" else wrapper))
    for name in ("lince-config", "lince-msg-host"):
        (bin_dir / name).chmod(0o755)
    saved = {"version": 3, "next_agent_id": 0, "agents": [{
        "name": AGENT, "agent_type": AGENT, "project_dir": str(project),
        "sandbox_level": None if case == "static-runner" else "normal", "sandbox_backend": backend,
    }]}
    if case == "rerun-missing-guard":
        blocked = mount / "blocked"
        (blocked / ".lince").mkdir(parents=True)
        (blocked / ".lince/lince.toml").write_text("[filesystem]\nmask_mount_points = []\n")
        saved["agents"].append({**saved["agents"][0], "name": "batch-refusal", "project_dir": str(blocked)})
    if case == "rerun-state-init":
        saved["session_defaults"] = {k: v for k, v in saved["agents"][0].items() if k != "name"}
    if case == "cancel-pending":
        healthy = mount / "healthy"
        healthy.mkdir()
        (healthy / "project.txt").write_text("healthy project\n")
        saved["agents"].append({**saved["agents"][0], "name": "healthy", "project_dir": str(healthy),
                                "sandbox_backend": "none"})
    if case.startswith("live-") and case not in ("live-none", "live-reload"):
        saved["session_defaults"] = {k: v for k, v in saved["agents"][0].items() if k != "name"}
        if case == "live-missing-profile":
            saved["session_defaults"]["sandbox_level"] = "missing-fixture-profile"
    elif case == "restore-levels":
        profiles = home / ".agent-sandbox/profiles"
        profiles.mkdir()
        # As in Phase 1, exercise the unchanged shipped fragments with a local Python agent.
        for level in ("permissive", "paranoid"):
            shutil.copyfile(ROOT / f"sandbox/profiles/claude-{level}.toml", profiles / f"{AGENT}-{level}.toml")
        (profiles / "custom.toml").write_text('[env.extra]\nLINCE_TEST_CUSTOM = "profile-applied"\n')
        template = saved["agents"].pop()
        for level in LEVELS:
            directory = mount / level
            directory.mkdir()
            shutil.copyfile(probe, directory / probe.name)
            (directory / "project.txt").write_text(f"{level} project\n")
            saved["agents"].append({**template, "name": f"level-{level}", "project_dir": str(directory),
                                    "sandbox_level": level})
    (launch / ".lince-dashboard").write_text(json.dumps(saved))
    permissions = root / "cache/zellij/permissions.kdl"
    permissions.parent.mkdir(parents=True)
    permissions.write_text(
        f'{json.dumps(str(wasm))} {{\n RunCommands\n ReadApplicationState\n ReadCliPipes\n'
        ' WriteToStdin\n ChangeApplicationState\n OpenTerminalsOrPlugins\n MessageAndLaunchOtherPlugins\n}\n'
    )
    # Direct compact mode for the footer checks; the managed case uses the
    # actual minimal presentation with the controller hidden.
    if case == "minimal-refusal":
        dashboard = ROOT / "lince-dashboard"
        launcher = runpy.run_path(str(dashboard / "lince-dashboard-launch"))
        source = (dashboard / "layouts/dashboard-statusline.kdl").read_text()
        layout = launcher["presentation_layout"](launcher["sidebar_layout"](source, 15), "minimal", True, True)
        layout = layout.replace("file:~/.config/zellij/plugins/lince-dashboard.wasm", f"file:{wasm}")
        layout = layout.replace('command "lince-viewport-placeholder"', 'command "/bin/sh"')
    else:
        layout = f'layout {{\n pane name="lince-controller" {{\n  plugin location="file:{wasm}" {{\n   compact "true"\n  }}\n }}\n}}\n'
        if case.startswith("live-"):
            config = launch / "dashboard.toml"
            config.write_text(f'[dashboard]\ndefault_agent_type = "{AGENT}"\n'
                              f'default_project_dir = {json.dumps(str(launch))}\n')
            layout = layout.replace('compact "true"', f'compact "true"\n   config_path "{config}"')
    (root / "layout.kdl").write_text(layout)
    (root / "zellij.kdl").write_text(
        'default_shell "/bin/sh"\nshow_startup_tips false\nshow_release_notes false\nsession_serialization false\n'
        + ('disable_session_metadata true\nauto_layout false\n' if live else '')
        + ('''keybinds {
    normal {
        bind "Alt n" { MessagePlugin { name "lince-ui-open"; payload "wizard"; }; }
        bind "Alt Shift n" { MessagePlugin { name "lince-ui-open"; payload "defaults"; }; }
    }
}
''' if case.startswith("live-") else '')
    )
    env = {"HOME": str(home), "PATH": f"{bin_dir}:/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8",
           "XDG_RUNTIME_DIR": str(root / "runtime"), "XDG_CACHE_HOME": str(root / "cache"),
           "XDG_CONFIG_HOME": str(home / ".config"), "ZELLIJ_SOCKET_DIR": str(root / "runtime")}
    if case == "restore-levels":
        env["ANTHROPIC_API_KEY"] = "mask-probe-nonfunctional-test-only"
    return launch, project, marker, env


@contextmanager
def zellij_session(root, zellij, launch, env, columns):
    session = f"lince-mask-test-{uuid.uuid4().hex[:10]}"
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, columns, 0, 0))
    cmd = [zellij, "--config", str(root / "zellij.kdl"), "--config-dir", str(root / "zellij-config"),
           "--data-dir", str(root / "data"), "--layout", str(root / "layout.kdl"),
           "options", "--session-name", session]
    process = subprocess.Popen(cmd, cwd=launch, env=env, stdin=slave, stdout=slave, stderr=slave,
                               start_new_session=True)
    os.close(slave)

    def action(*args, stderr=None):
        return subprocess.check_output([zellij, "--session", session, "action", *args], env=env, cwd=launch,
                                       stderr=stderr, timeout=5, text=True)

    def panes():
        output = action("list-panes", "--json", "--all")
        return json.loads(output) if output.strip() else []

    try:
        yield master, process, action, panes
    finally:
        try:
            subprocess.run([zellij, "kill-session", session], env=env, cwd=launch, timeout=5, capture_output=True)
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=3)
        finally:
            os.close(master)


def read_terminal(master, terminal):
    if select.select([master], [], [], 0.1)[0]:
        try:
            terminal.extend(os.read(master, 65536))
        except OSError as exc:
            if exc.errno != errno.EIO:
                raise
            return False
    return True


def quit_and_wait(action, process, master, terminal, pipe):
    def wait_for_exit():
        # Keep draining the PTY during shutdown, including the final redraw.
        until = time.monotonic() + 3
        while process.poll() is None and time.monotonic() < until and read_terminal(master, terminal):
            pass
        return process.wait(timeout=max(0, until - time.monotonic()))

    try:
        action("pipe", "--name", pipe, stderr=subprocess.STDOUT)
    except subprocess.CalledProcessError as exc:
        # The quit handler can close the session before the action CLI exits.
        if (exc.output or "").strip() != "There is no active session!":
            raise
        try:
            status = wait_for_exit()
        except subprocess.TimeoutExpired:
            raise exc from None
        if status != 0:
            raise
    else:
        assert wait_for_exit() == 0


def check(root, zellij, wasm, case):
    launch, project, marker, env = prepare(root, wasm, case)
    footers = []
    terminal = bytearray()
    observed_outcome_at = None
    original_receipt = None
    receipt_path = None
    recovery_at = None
    menu_at = None
    setup_at = None
    save_phase = 0
    saved_state = launch / ".lince-dashboard"
    original_state = saved_state.read_bytes()
    home = Path(env["HOME"])

    columns = 210 if case.startswith("live-") else 150
    with zellij_session(root, zellij, launch, env, columns) as (master, process, action, panes):
        if case.startswith("live-") or case == "restore-levels" or case in SUMMARY_CASES:
            check_live(case, launch, project, home, master, process, action, panes)
            return
        start = time.monotonic()
        while time.monotonic() - start < 20 and process.poll() is None:
            if not read_terminal(master, terminal):
                break
            if case in ("bwrap", "no-opt-in", "static-runner"):
                if marker.exists():
                    actual = json.loads(marker.read_text())
                    assert actual == {"cwd": str(project), "input": "inside the project\n",
                                      "sibling_readable": case == "no-opt-in"}, (case, actual)
                    return
                continue

            if case == "slow-setup":
                if setup_at is None and (project / "setup-started").exists():
                    setup_at = time.monotonic()
                release = project / "continue-setup"
                if setup_at is not None and time.monotonic() - setup_at > 9 and not release.exists():
                    # Still running and suppressed, with no agent marker or
                    # registered title even after the original deadline.
                    terminals = [p for p in panes() if not p["is_plugin"]]
                    if not terminals:
                        continue
                    assert len(terminals) == 1 and terminals[0]["is_suppressed"] and not terminals[0]["exited"], terminals
                    assert "Alt+f" not in terminals[0]["title"] and not marker.exists(), terminals
                    release.touch()
                if marker.exists() and any("Alt+f" in p["title"] and p.get("exited") for p in panes()):
                    assert not json.loads(marker.read_text())["sibling_readable"]
                    return
                continue

            if case == "cancel-pending":
                screen = ANSI.sub(b"", terminal)
                pending_hint = b"Launches pending; X cancels pending launches"
                quit_hint = b"Alt+Q quits without saving; cancelled restore entries"
                if save_phase == 0 and (project / "setup-started").exists():
                    if any("healthy" in p["title"] and "Alt+f" in p["title"] and not p["exited"] for p in panes()
                           if not p["is_plugin"]):
                        action("pipe", "--name", "lince-save-quit")
                        save_phase = 1
                elif save_phase == 1 and pending_hint in screen:
                    plugin = next((p for p in panes() if p["is_plugin"] and p["title"] == "lince-controller"), None)
                    if plugin is None:
                        continue
                    if not plugin["is_focused"]:
                        action("focus-pane-id", f"plugin_{plugin['id']}")
                    os.write(master, b"X")
                    save_phase = 2
                elif save_phase == 2 and quit_hint in screen:
                    live = [p for p in panes() if not p["is_plugin"]]
                    if not live:
                        continue
                    assert len(live) == 1 and "healthy" in live[0]["title"] and not live[0]["exited"], live
                    assert not marker.exists() and saved_state.read_bytes() == original_state
                    menu_at = len(terminal)
                    action("pipe", "--name", "lince-save-quit")
                    save_phase = 3
                elif save_phase == 3 and quit_hint in ANSI.sub(b"", terminal[menu_at:]):
                    assert saved_state.read_bytes() == original_state
                    quit_and_wait(action, process, master, terminal, "lince-quit")
                    assert saved_state.read_bytes() == original_state
                    return
                continue

            if case == "minimal-refusal":
                if menu_at is not None:
                    menu = ANSI.sub(b"", terminal[menu_at:])
                    if b"mask_mount_points is global-only" in menu and b".lince/lince.toml" in menu:
                        assert not marker.exists()
                        return
                elif b"! Restore refused" in ANSI.sub(b"", terminal):
                    observed = {p["title"]: p for p in panes()}
                    if not observed:
                        continue
                    assert observed["lince-controller"]["is_suppressed"], observed
                    assert observed["lince-dialog"]["is_suppressed"], observed
                    assert observed["lince-viewport"]["is_focused"], observed
                    assert not marker.exists()
                    menu_at = len(terminal)
                    action("pipe", "--name", "lince-ui-open", "menu")
                continue

            if case in RERUN_CASES and original_receipt is None:
                if not marker.exists():
                    continue
                if case == "rerun-missing-guard" and not any("global-only" in row for row in footers):
                    footers = [ANSI.sub(b"", row).decode(errors="replace").strip() for row in FOOTER.findall(terminal)]
                    continue
                exit_probe = project / "exit-probe"
                if case == "rerun-state-init" and not exit_probe.exists():
                    # Let the first agent return the reserved number only
                    # after the dashboard has confirmed and named the pane.
                    if any(not p["is_plugin"] and "Alt+f" in p["title"] for p in panes()):
                        exit_probe.touch()
                    continue
                # Wait for a short-lived accepted command to become a named,
                # held dashboard pane. Native Enter must re-run the *guard*,
                # not the previous command after crossing the guard boundary.
                pane = next((p for p in panes() if not p["is_plugin"] and p.get("exited")
                             and (case == "rerun-unobserved" or "Alt+f" in p["title"])), None)
                if pane is None:
                    continue
                if case == "rerun-unobserved":
                    assert pane.get("is_suppressed") and "Alt+f" not in pane["title"], pane
                receipt_path, = (path for path in (home / ".local/state/lince/dashboard-launch-v1").glob("*.json")
                                 if json.loads(path.read_text())["status"] == "accepted")
                original_receipt = json.loads(receipt_path.read_text())
                if case == "rerun-missing-guard":
                    (home / ".local/share/lince/dashboard-launch-v1/lince-dashboard-guard").unlink()
                elif case == "rerun-state-init":
                    assert pane.get("exit_status") == 105, pane
                    exit_probe.unlink()
                    receipt_path.parent.chmod(0o755)
                else:
                    config = home / ".agent-sandbox/config.toml"
                    config.write_text(config.read_text().replace(
                        "mask_mount_points = []", f"mask_mount_points = {json.dumps([str(project.parent)])}"
                    ))
                marker.unlink()
                action("send-keys", "--pane-id", f"terminal_{pane['id']}", "Enter")
                continue

            if case == "rerun-unobserved" and not (home / "release-read").exists():
                if receipt_path.exists():
                    fresh = json.loads(receipt_path.read_text())
                    if fresh["status"] == "rejected":
                        (home / "release-read").touch()
                continue

            if menu_at is not None:
                menu = ANSI.sub(b"", terminal[menu_at:]).decode(errors="replace")
                if "Rerun: host launch guard unavailable" in menu and "global-only" in menu:
                    return
                continue
            if recovery_at is not None:
                if recovery_at >= 0:
                    if b"Name:" in ANSI.sub(b"", terminal[recovery_at:]):
                        os.write(master, b"\r")
                        recovery_at = -1
                elif marker.exists() and any("Alt+f" in p["title"] and not p.get("exited") for p in panes()):
                    fresh_path, = (p for p in receipt_path.parent.glob("*.json") if p != receipt_path)
                    fresh = json.loads(fresh_path.read_text())
                    assert fresh["status"] == "accepted" and fresh["token"] != original_receipt["token"], fresh
                    assert fresh_path.with_suffix(".generation").read_text() == "1"
                    return
                continue

            footers = [ANSI.sub(b"", row).decode(errors="replace").strip() for row in FOOTER.findall(terminal)]
            text = "\n".join(footers).lower()
            dashboard_success = f"spawned {AGENT}" in text or "restored 1 agent" in text
            if case == "save-pending":
                if save_phase == 0 and marker.exists():
                    action("pipe", "--name", "lince-save-quit")
                    save_phase = 1
                # Save opens the full dashboard menu, whose status line is
                # one row above the compact footer in this fixture.
                elif save_phase == 1 and b"Launches pending; X cancels pending launches" in ANSI.sub(b"", terminal):
                    assert saved_state.read_bytes() == original_state
                    (home / "release-read").touch()
                    save_phase = 2
                elif save_phase == 2 and any("Alt+f" in p["title"] and not p.get("exited") for p in panes()):
                    quit_and_wait(action, process, master, terminal, "lince-save-quit")
                    updated = saved_state.read_bytes()
                    assert updated != original_state
                    assert [entry["name"] for entry in json.loads(updated)["agents"]] == [AGENT]
                    return
                continue
            if case == "guard-missing":
                reason_visible = "restore: host launch guard unavailable" in text
            elif case == "rerun-missing-guard":
                reason_visible = "rerun: host launch guard unavailable" in text
            elif case == "rerun-state-init":
                reason_visible = "rerun: host launch state unavailable; check receipt permissions and start a new launch" in text
            elif case == "missing-result":
                reason_visible = "restore: launch unverified: no fresh host guard result" in text
            elif case == "shadowed-workdir":
                reason_visible = "restore rejected:" in text and SHADOW_REASON in text
            else:
                reason_visible = any(re.search(r"mask_mount_points|mount[- ]masking", row, re.I)
                                     and re.search(r"backend|unsandboxed|bwrap|no sandbox", row, re.I)
                                     and re.search(r"reject|refus|require|unsupported|incompatib|cannot", row, re.I)
                                     for row in footers)
            agent_ran = marker.exists()
            if agent_ran or reason_visible:
                # Give the asynchronous restore result and terminal render a
                # short window to arrive independently of the fixture marker.
                if observed_outcome_at is None:
                    observed_outcome_at = time.monotonic()
                if time.monotonic() - observed_outcome_at < 0.5:
                    continue
                assert not agent_ran, f"{case}: unexpected agent execution; footers: {footers!r}"
                assert reason_visible and not dashboard_success, (case, footers)
                observed = panes()
                assert all(p["is_plugin"] for p in observed), (case, observed)
                assert any(p["is_plugin"] and p.get("is_focused") for p in observed), (case, observed)
                if case == "shadowed-workdir":
                    path, = (home / ".local/state/lince/dashboard-launch-v1").glob("*.json")
                    receipt = json.loads(path.read_text())
                    assert receipt["status"] == "rejected" and receipt["reason_kind"] == "mount_policy", receipt
                    assert SHADOW_REASON in receipt["reason"] and str(project.parent) in receipt["reason"], receipt
                if case in ("rerun", "rerun-unobserved"):
                    fresh = json.loads(receipt_path.read_text())
                    assert fresh["token"] == original_receipt["token"] and fresh["status"] == "rejected", fresh
                    assert fresh["execution"] != original_receipt["execution"], (fresh, original_receipt)
                if case == "rerun-missing-guard":
                    assert json.loads(receipt_path.read_text()) == original_receipt
                    menu_at = len(terminal)
                    action("pipe", "--name", "lince-ui-open", "menu")
                    continue
                if case == "rerun-state-init":
                    assert json.loads(receipt_path.read_text()) == original_receipt
                    assert receipt_path.with_suffix(".generation").read_text() == "1"
                    receipt_path.parent.chmod(0o700)
                    recovery_at = len(terminal)
                    os.write(master, b"N")  # Open a new launch from saved defaults.
                    continue
                return
        raise AssertionError(f"{case}: missing expected process or dashboard result; footers: {list(dict.fromkeys(footers))!r}; "
                             f"terminal tail: {bytes(terminal[-1400:])!r}")


def write_legacy_masks(home, points):
    config = home / ".agent-sandbox/config.toml"
    config.write_text(re.sub(r"(?m)^mask_mount_points = .*", f"mask_mount_points = {json.dumps(list(map(str, points)))}",
                             config.read_text()))


def write_v2(home, value):
    config = home / ".config/lince/lince.toml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(f'version = "2.0"\n[filesystem]\nmask_mount_points = {value}\n')


def check_live(case, launch, project, home, master, process, action, panes):
    terminal = bytearray()
    receipts = home / ".local/state/lince/dashboard-launch-v1"

    def wait(label, predicate, timeout=12):
        until = time.monotonic() + timeout
        next_check = 0
        while time.monotonic() < until and process.poll() is None and read_terminal(master, terminal):
            # Reading the PTY can return immediately during a redraw. Avoid
            # flooding Zellij with one-shot list-panes clients on each chunk.
            now = time.monotonic()
            if now >= next_check:
                if result := predicate():
                    return result
                next_check = now + 0.15
        screen = re.sub(r" {20,}", " ", text())
        current = [(p["id"], p["title"], p["is_suppressed"], p["is_focused"]) for p in panes()]
        results = [json.loads(path.read_text()) for path in receipts.glob("*.json")]
        raise AssertionError(f"{case}: waiting for {label}; terminal tail: {screen[-2200:]!r}; "
                             f"panes: {current!r}; receipts: {results!r}")

    def text(since=0):
        return ANSI.sub(b"", terminal[since:]).decode(errors="replace")

    def see(since, *labels):
        wait(" + ".join(labels), lambda: all(label in text(since) for label in labels))

    def controller():
        return next(p for p in panes() if p["title"] == "lince-controller")

    def open_from_client(key):
        # Hide the agent float by tab ID, then use the dashboard's binding
        # on the attached client. The old process stays alive.
        pane = controller()
        try:
            action("hide-floating-panes", "--tab-id", str(pane["tab_id"]))
        except subprocess.CalledProcessError as exc:
            if exc.returncode != 2:
                raise
        since = len(terminal)
        os.write(master, key)
        return f"plugin_{pane['id']}", since

    def keys(pane_id, *inputs):
        since = len(terminal)
        action("send-keys", "--pane-id", pane_id, *inputs)
        return since

    def terminals():
        return [p for p in panes() if not p["is_plugin"]]

    def named(name):
        return next((p for p in terminals() if p["title"].endswith(f" {name} │ Alt+f to close")
                     and not p["exited"]), None)

    def launched(name, directory, sibling, previous=(), custom=None):
        # A pane name and receipt are not evidence of exec. Require the Python
        # agent to read its inputs and write an observation from that workdir.
        def observation():
            return next((p for p in directory.glob("*/view-0.json") if p.parent not in previous), None)

        path = wait(f"{name} agent observation", observation)
        assert json.loads(path.read_text()) == {"cwd": str(directory), "input": (directory / "project.txt").read_text(),
                                                "sibling": sibling, "symlink_sibling": sibling, "custom": custom}
        wait(f"{name} registered and live", lambda: named(name))
        return path.parent

    def accepted_pane(name, observation):
        pane = named(name)
        command = pane["terminal_command"]
        assert f" LINCE_AGENT_ID={observation.name} " in command, pane
        match = re.search(r" --token ([0-9a-f]{32}) ", command)
        assert match, pane
        token = match[1]
        receipt = json.loads((receipts / f"{token}.json").read_text())
        assert receipt["token"] == token and receipt["status"] == "accepted", receipt
        return pane

    def dashboard_rows(names):
        # Reveal the controller, then examine only the new draw of the full
        # Agents menu, where names and row numbers appear together.
        pane = controller()
        action("hide-floating-panes", "--tab-id", str(pane["tab_id"]))
        since = len(terminal)
        action("pipe", "--name", "lince-ui-open", "menu")
        wait("controller has focus", lambda: controller()["is_focused"])

        row = re.compile(r"(?m)^[ >]? *([1-9]) +[^\n]*? +(" + "|".join(map(re.escape, names))
                         + r") +(?:-|Running|INPUT|PERMISSION)(?= +|$)")

        def rows():
            # Keep Zellij cursor addresses as row boundaries when removing ANSI.
            screen = ANSI.sub(b"", re.sub(rb"\x1b\[\d+;1H", b"\n", terminal[since:])).decode(errors="replace")
            found = {name: index for index, name in row.findall(screen)}
            return found if found.keys() == set(names) and len(set(found.values())) == len(names) else None

        return wait(f"dashboard rows for {', '.join(names)}", rows)

    def focus_registered(name, index, pane):
        since = len(terminal)
        os.write(master, index.encode())  # Dashboard's numbered focus action on the attached client.
        see(since, f"Focused {name}")

        def focused():
            live = terminals()
            return any(p["id"] == pane["id"] and p["is_focused"] and not p["is_suppressed"] and not p["exited"]
                       for p in live) and all(p["is_suppressed"] for p in live if p["id"] != pane["id"])

        wait(f"dashboard row {index} focuses {name} and leaves other panes suppressed", focused)
        # list-panes can report a focused float even when the entire layer is
        # hidden, so also require the action to have reopened the layer.
        assert action("are-floating-panes-visible", "--tab-id", str(pane["tab_id"])).strip() == "true"
        print(f"  registered/focused: {name} (row {index}, terminal_{pane['id']})", flush=True)

    def wizard(name, backend="bwrap", save=False):
        pane_id, since = open_from_client(b"\x1bn")
        see(since, "Sandbox Backend", "> bwrap")
        if backend == "none":
            see(keys(pane_id, "j"), "> none")
        since = keys(pane_id, "Enter")
        if backend == "bwrap":
            see(since, "Sandbox Level (Profile)", "> normal")
            since = keys(pane_id, "Enter")
        see(since, "Project Directory")
        see(keys(pane_id, "Enter"), "Agent Name")
        see(keys(pane_id, *name), f"> {name}_")
        see(keys(pane_id, "Enter"), ": Confirm", f"Backend:  {backend}", f"Name:     {name}",
            f"Dir:      {project}")
        return keys(pane_id, "!" if save else "Enter")

    def quick(name):
        pane_id, since = open_from_client(b"\x1bN")
        see(since, "Name: project-")
        see(keys(pane_id, *name), f"Name: {name}")
        return keys(pane_id, "Enter")

    def reprobe(directory, number, expected):
        (directory / f"query-{number}").touch()
        result = directory / f"view-{number}.json"
        wait(f"running agent observation {number}", result.exists)
        view = json.loads(result.read_text())
        assert view["sibling"] == view["symlink_sibling"] == expected, view

    sibling = "outside the project\n"
    if case in SUMMARY_CASES:
        empty = case == "summary-empty"
        overridden = case == "summary-overrides"
        observation = launched(AGENT, project, sibling if empty else None, custom="per-agent" if overridden else None)
        pane = named(AGENT)
        screen = action("dump-screen", "--full", "--pane-id", f"terminal_{pane['id']}")
        assert "agent-sandbox (bubblewrap)" in screen, screen
        record = json.loads((Path("/tmp/lince-dashboard") / f"{observation.name}.policy.json").read_text())
        expected_keys = ["raw_bwrap_args", f"raw_bwrap_args (agents.{AGENT})"] if overridden else []
        assert record["policy_overridden"] is overridden and record["experimental"] == expected_keys, record
        assert ("EXPERIMENTAL policy override active:" in screen) is overridden and "seatbelt_extra" not in screen, screen
        if empty:
            assert f"project     {project}" in screen and "writable project dir" in screen, screen
            assert "Mount masking:" not in screen and "not mounted at launch" not in screen, screen
        else:
            expected = [f"{str(project.parent)!r} (mounted at launch)",
                        f"{str(project.parent / UNMOUNTED_NAME)!r} (not mounted at launch)"]
            if overridden:
                expected += ["Mount masking: paths requested for masking",
                             f"Raw bwrap overrides: 'raw_bwrap_args', 'raw_bwrap_args (agents.{AGENT})'",
                             f"Workdir: {str(project)!r} (requested writable bind beneath a mask)"]
                assert "hidden" not in screen and "masking the path anyway" not in screen, screen
            else:
                expected += ["Mount masking: planned tmpfs overlays", "Raw bwrap overrides: none",
                             f"Workdir: {str(project)!r} (writable, re-exposed beneath a mask)"]
            assert all(line in screen for line in expected), (expected, screen)
            assert not (project.parent / "runner-pane-ephemeral.txt").exists()
        (observation / "stop").touch()
        return

    if case == "restore-levels":
        batch = {}
        for level in LEVELS:
            name = f"level-{level}"
            directory = launched(name, project.parent / level, None,
                                 custom="profile-applied" if level == "custom" else None)
            pane = accepted_pane(name, directory)
            assert pane["pane_cwd"] == str(directory.parent), pane
            assert ("--sandbox-level " in pane["pane_command"]) == (level != "normal"), pane
            if level != "normal":
                assert f"--sandbox-level {level}" in pane["pane_command"], pane
            batch[name] = pane
        for name, pane in batch.items():
            rows = dashboard_rows(batch)
            focus_registered(name, rows[name], pane)
        quit_and_wait(action, process, master, terminal, "lince-save-quit")
        saved = json.loads((launch / ".lince-dashboard").read_text())
        assert saved["next_agent_id"] == len(LEVELS), saved  # Must have saved, not re-read the fixture.
        actual = sorted((entry["name"], entry["sandbox_level"], entry["project_dir"], entry["sandbox_backend"])
                        for entry in saved["agents"])
        expected = sorted((f"level-{level}", level, str(project.parent / level), "agentsandbox") for level in LEVELS)
        assert actual == expected, saved
        print("  batch settled: Save and Quit persisted all four profile entries", flush=True)
        return

    if case == "live-reload":
        def interactive_launch(name, expected, previous):
            observation = launched(name, project, expected, previous)
            pane = accepted_pane(name, observation)
            focus_registered(name, dashboard_rows([name])[name], pane)
            return observation

        # The restored pane prefills a workdir distinct from the static
        # default. Only the wizard's '!' populates the quick defaults.
        seed = launched(AGENT, project, None)
        wizard("before-edit", save=True)
        first = interactive_launch("before-edit", None, [seed])
        (seed / "stop").touch()
        wait("seed pane exited", lambda: any(AGENT in p["title"] and p["exited"] for p in terminals()))
        reprobe(first, 1, None)
        write_legacy_masks(home, [])
        quick("quick-reload")
        second = interactive_launch("quick-reload", sibling, [seed, first])
        reprobe(first, 2, None)
        write_legacy_masks(home, [project.parent])
        wizard("wizard-reload")
        third = interactive_launch("wizard-reload", None, [seed, first, second])
        reprobe(second, 1, sibling)
        quick("quick-active")
        # A None launch could see the sibling with an empty list, but cannot
        # both execute and hide it here with an active list.
        fourth = interactive_launch("quick-active", None, [seed, first, second, third])
        for directory in (first, second, third, fourth):
            (directory / "stop").touch()
        return

    healthy = launched(AGENT, project, sibling)
    healthy_id = named(AGENT)["id"]
    if case == "live-none":
        write_v2(home, json.dumps([str(project.parent)]))
        reason = "this dashboard launch route is unmanaged"
    elif case == "live-invalid-global-v2":
        write_v2(home, '"not an array"')
        reason = "expected a list of directory path strings"
    elif case == "live-missing-profile":
        reason = "agent-sandbox stopped before launch (exit 1)"
    else:
        _, _, root, format_name = case.split("-")
        target = launch if root == "dashboard" else project
        relative, section = ((".lince/lince.toml", "filesystem") if format_name == "v2"
                             else (".agent-sandbox/config.toml", "sandbox"))
        config = target / relative
        config.parent.mkdir()
        config.write_text(f"[{section}]\nmask_mount_points = []\n")
        label = "invocation" if root == "dashboard" else "project"
        reason = f"[{section}].mask_mount_points is global-only; remove it from {label} config"

    def footer_has(since, *parts):
        rows = (ANSI.sub(b"", raw).decode(errors="replace") for raw in FOOTER.findall(terminal[since:]))
        return any(all(part in row for part in parts) for row in rows)

    def refused(name, request, *, mount_policy=True):
        def refusal_on_footer(since):
            return footer_has(since, "Launch rejected:", reason, f"({name})")

        before = set(receipts.glob("*.json"))
        since = request()
        wait(f"{name}: {reason}", lambda: refusal_on_footer(since))
        wait("refused pane closed, healthy pane unchanged", lambda: named(AGENT) and
             [p["id"] for p in terminals()] == [healthy_id])
        result_path, = set(receipts.glob("*.json")) - before
        receipt = json.loads(result_path.read_text())
        assert receipt["status"] == "rejected" and reason in receipt["reason"], receipt
        assert receipt.get("reason_kind") == ("mount_policy" if mount_policy else None), receipt
        # Explicit focus writes a transient 'Focused' status. Verify a later
        # footer repaint shows the same refusal, not bytes from its first draw.
        focus_at = keys(f"plugin_{controller()['id']}", "f")
        see(focus_at, f"Focused {AGENT}")
        after_focus = len(terminal)
        if mount_policy:
            wait(f"{name}: refusal after focus and timer", lambda: refusal_on_footer(after_focus))
        else:
            wait("ordinary failure clears on timer", lambda: footer_has(after_focus, "Alt+d:details"))
            assert not refusal_on_footer(after_focus)
        assert not re.search(r"\b(?:spawned|started|restored|focused)\s+" + re.escape(name) + r"\b",
                             text(since), re.I), text(since)
        assert [p["id"] for p in terminals()] == [healthy_id]
        assert list(project.glob("*/view-0.json")) == [healthy / "view-0.json"]
        assert [p for p in project.iterdir() if p.is_dir() and not p.name.startswith(".")] == [healthy]

    if case == "live-missing-profile":
        refused("quick-refused", lambda: quick("quick-refused"), mount_policy=False)
    else:
        refused("wizard-refused", lambda: wizard("wizard-refused", "none" if case == "live-none" else "bwrap",
                                               save=case == "live-none"))
        refused("quick-refused", lambda: quick("quick-refused"))
    if case == "live-none":
        write_v2(home, "[]")
        quick("quick-recovered")
        recovered = launched("quick-recovered", project, sibling, [healthy])
        after_recovery = len(terminal)
        wait("successful retry clears the old refusal", lambda: footer_has(after_recovery, "Alt+d:details"))
        (recovered / "stop").touch()
    (healthy / "stop").touch()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--zellij", type=Path, default=shutil.which("zellij"))
    parser.add_argument("--wasm", type=Path,
                        default=ROOT / "lince-dashboard/plugin/target/wasm32-wasip1/debug/lince-dashboard.wasm")
    parser.add_argument("--case", choices=CASES, action="append", help="Run only this case (can be repeated).")
    parser.add_argument("--parent-mount-ns", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not sys.platform.startswith("linux") or not args.zellij or not args.wasm.is_file():
        parser.error("Linux, Zellij and a built dashboard WASM are required")
    if missing := [tool for tool in ("bwrap", "unshare", "mount", "umount") if not shutil.which(tool)]:
        parser.error(f"missing required tools: {', '.join(missing)}")
    mount_ns = os.readlink("/proc/self/ns/mnt")
    if args.parent_mount_ns is None:
        os.execvp("unshare", ["unshare", "-Urmpf", "--mount-proc", "--propagation", "private",
                              sys.executable, str(Path(__file__).resolve()), *sys.argv[1:],
                              "--parent-mount-ns", mount_ns])
    if args.parent_mount_ns == mount_ns:
        parser.error("private mount namespace was not created")
    # Isolate the test volume, status bind and runtime mount targets. The mapped
    # UID (0) need not have a /run/user/0 directory on the original host.
    wasm = args.wasm.resolve(strict=True)
    zellij = str(args.zellij.resolve(strict=True))
    version = subprocess.check_output([zellij, "--version"], text=True).strip()
    match = re.fullmatch(r"zellij (\d+)\.(\d+)\.(\d+)", version)
    if not match or tuple(map(int, match.groups())) < (0, 45, 1):
        parser.error(f"Zellij >= 0.45.1 required; found {version}")
    for mount in ("/mnt", "/tmp", "/run/user"):
        subprocess.run(["mount", "-t", "tmpfs", "tmpfs", mount], check=True)
    (Path("/run/user") / str(os.getuid())).mkdir(mode=0o700)
    for case in args.case or CASES:
        with tempfile.TemporaryDirectory(prefix="lince-mask-", dir="/mnt") as work:
            volume = Path(work) / "volume"
            volume.mkdir()
            subprocess.run(["mount", "-t", "tmpfs", "tmpfs", str(volume)], check=True)
            try:
                check(Path(work), zellij, wasm, case)
            finally:
                # A terminating pane can briefly keep a reference to this private mount.
                subprocess.run(["umount", "--lazy", str(volume)], check=True)
        print(f"PASS: {case}", flush=True)


if __name__ == "__main__":
    main()
