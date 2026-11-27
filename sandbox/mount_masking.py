"""Strict global-only intake and path validation for opt-in mount masking.

Existing runner settings continue to use the legacy config loader.
"""

import json
import os
import re
import shlex
import stat
import sys
import tomllib
import uuid
from contextlib import contextmanager
from pathlib import Path
from typing import NamedTuple


_ESSENTIAL_MOUNT_POINTS = frozenset(map(Path, ("/", "/proc", "/dev", "/run")))
_MOUNTINFO = Path("/proc/self/mountinfo")
_MOUNT_ESCAPE = re.compile(r"\\([0-7]{3})")


class MountMaskError(ValueError):
    """The mount masking policy cannot be safely selected."""


DASHBOARD_LAUNCH_PROTOCOL = "1"
DASHBOARD_HOST_HOME = "LINCE_DASHBOARD_LAUNCH_HOST_HOME"
_LAUNCH_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}")
_EXECUTION_ID = re.compile(r"[a-f0-9]{32}")
_MAX_RESULT_BYTES = 32 * 1024


class DashboardLaunchResult:
    """Host-only receipt for one execution of a dashboard pane command."""

    def __init__(self, token: str, home: Path | None = None):
        if not _LAUNCH_ID.fullmatch(token):
            raise ValueError("invalid dashboard launch token (expected 1–64 ASCII identifier characters)")
        self.token = token
        self.execution = uuid.uuid4().hex
        self._name = f"{token}.json"
        self._generation_name = f"{token}.generation"
        home = home if home is not None else Path.home()
        if not home.is_absolute():
            raise ValueError("dashboard launch host HOME must be absolute")
        self.directory = home / ".local/state/lince/dashboard-launch-v1"
        self.accepted = False

    @contextmanager
    def _open_directory(self, create: bool = False):
        if create:
            self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        fd = os.open(self.directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            info = os.fstat(fd)
            if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
                raise PermissionError(f"dashboard launch state directory must be owned by you and mode 0700: "
                                      f"{self.directory}")
            yield fd
        finally:
            os.close(fd)

    def reset(self) -> None:
        """Invalidate any previous result before policy checks or handoff."""
        with self._open_directory(create=True) as fd:
            try:
                os.unlink(self._name, dir_fd=fd)
            except FileNotFoundError:
                pass

    def _read_private(self, fd: int, name: str, limit: int) -> bytes:
        file_fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
        with os.fdopen(file_fd, "rb") as stream:
            info = os.fstat(file_fd)
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                    or stat.S_IMODE(info.st_mode) != 0o600):
                raise PermissionError("dashboard launch state must be a private regular file (mode 0600)")
            raw = stream.read(limit + 1)
        if len(raw) > limit:
            raise ValueError("dashboard launch state is too large")
        return raw

    def _generation(self, fd: int) -> int | None:
        try:
            raw = self._read_private(fd, self._generation_name, 19)
        except FileNotFoundError:
            return None
        if not re.fullmatch(rb"[1-9][0-9]{0,18}", raw):
            raise ValueError("invalid dashboard launch generation")
        return int(raw)

    def _replace(self, fd: int, name: str, data: str) -> None:
        temp = f".{self.token}.{self.execution}.new"
        temp_fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=fd)
        try:
            with os.fdopen(temp_fd, "w", encoding="utf-8") as stream:
                os.fchmod(stream.fileno(), 0o600)
                stream.write(data)
            os.replace(temp, name, src_dir_fd=fd, dst_dir_fd=fd)
        finally:
            try:
                os.unlink(temp, dir_fd=fd)
            except FileNotFoundError:
                pass

    def begin(self) -> None:
        """Start one serialized pane execution; only the guard advances this counter."""
        self.reset()
        with self._open_directory() as fd:
            generation = (self._generation(fd) or 0) + 1
            if generation >= 10**19:
                raise ValueError("dashboard launch generation exhausted")
            # The old receipt is already gone. Readers can't see it paired
            # with the new generation, even during the managed handoff.
            self._replace(fd, self._generation_name, str(generation))

    def _publish(self, status: str, reason: str = "", *, reason_kind: str | None = None) -> None:
        result = {"token": self.token, "execution": self.execution, "status": status}
        if status == "rejected":
            result["reason"] = reason[:2048]
            if reason_kind is not None:
                result["reason_kind"] = reason_kind
        with self._open_directory() as fd:
            self._replace(fd, self._name, json.dumps(result, separators=(",", ":")) + "\n")

    def accept(self) -> None:
        self._publish("accepted")
        self.accepted = True

    def reject(self, reason: str, *, reason_kind: str | None = None) -> int:
        # Preserve refusal even when the receipt cannot be written.
        print(f"Error: {reason}", file=sys.stderr)
        try:
            self._publish("rejected", reason, reason_kind=reason_kind)
        except OSError as exc:
            print(f"Error: cannot publish dashboard launch rejection: {exc}", file=sys.stderr)
        return 1

    def read(self) -> str:
        with self._open_directory() as fd:
            generation = self._generation(fd)
            raw = self._read_private(fd, self._name, _MAX_RESULT_BYTES)
            if generation != self._generation(fd):
                raise FileNotFoundError("dashboard launch changed during read")
        result = json.loads(raw)
        if (not isinstance(result, dict) or result.get("token") != self.token
                or not isinstance(result.get("execution"), str) or not _EXECUTION_ID.fullmatch(result["execution"])
                or result.get("status") not in ("accepted", "rejected")
                or (result["status"] == "rejected" and not isinstance(result.get("reason"), str))):
            raise ValueError("invalid dashboard launch result")
        # The ordinal comes from the host-side counter, not the receipt writer.
        result.pop("generation", None)
        if generation is not None:
            result["generation"] = generation
        return json.dumps(result, separators=(",", ":"))


def _policy_present(path: Path, key: str) -> bool:
    """Only ENOENT is absence; a dangling policy link still selects that file."""
    try:
        try:
            path.lstat()
            return True
        except FileNotFoundError:
            # lstat follows intermediate links. Distinguish a missing file or
            # directory from a broken redirect of the policy directory itself.
            for parent in path.parents:
                try:
                    info = parent.lstat()
                except FileNotFoundError:
                    continue
                if stat.S_ISLNK(info.st_mode):
                    parent.stat()
                break
            return False
    except OSError as exc:
        raise MountMaskError(f"{path}: cannot inspect {key}: {exc}") from exc


def _read(path: Path, key: str) -> dict:
    try:
        with path.open("rb") as stream:
            return tomllib.load(stream)
    except (OSError, ValueError) as exc:
        raise MountMaskError(f"{path}: invalid {key}: {exc}") from exc


def _table(document: dict, name: str, path: Path) -> dict:
    table = document.get(name, {})
    if not isinstance(table, dict):
        raise MountMaskError(f"{path}: [{name}].mask_mount_points: [{name}] must be a table")
    return table


def _check_v2_version(document: dict, path: Path) -> None:
    """Match lince-config's native 2.0 check_version_contract semantics."""
    version = document.get("version")
    label = f"{path}: [filesystem].mask_mount_points"
    if version is None:
        raise MountMaskError(f'{label}: missing required version; add version = "2.0"')
    match = re.fullmatch(r"(\d+)\.(\d+)", str(version))
    if match is None:
        raise MountMaskError(f'{label}: invalid version {version!r}; expected MAJOR.MINOR (e.g. "2.0")')
    major, minor = int(match.group(1)), int(match.group(2))
    if major != 2:
        raise MountMaskError(f"{label}: config schema {version} has a different major version than supported (2.0)")
    if minor > 0:
        raise MountMaskError(f"{label}: config written by a newer lince (schema {version} > native 2.0). "
                             "Run: lince update")


def _values(table: dict, path: Path, name: str) -> tuple[Path, ...]:
    values = table.get("mask_mount_points", [])
    label = f"{path}: [{name}].mask_mount_points"
    if not isinstance(values, list) or any(not isinstance(value, str) for value in values):
        raise MountMaskError(f"{label}: expected a list of directory path strings")
    return tuple(Path(value) for value in values)


def load_mount_mask_points(invocation_dir: Path, project_dir: Path) -> tuple[Path, ...]:
    """Read the global mask list after rejecting any local definition.

    File *presence*, not list truthiness, chooses Config v2. Both local
    formats are checked at each distinct command root, independently of the
    format chosen globally and independently of the runner's legacy merge.
    """
    home = Path.home()
    for label, root in (("invocation", invocation_dir), ("project", project_dir)):
        if label == "project" and project_dir == invocation_dir:
            continue
        for relative, table_name in ((".lince/lince.toml", "filesystem"),
                                      (".agent-sandbox/config.toml", "sandbox")):
            path = root / relative
            # The legacy global file also appears at the command root when
            # invoked from HOME (or an alias of HOME); it is not a local
            # override. Skip before probing: only global selection decides
            # whether a broken legacy path matters when v2 is present.
            key = f"[{table_name}].mask_mount_points"
            if relative == ".agent-sandbox/config.toml":
                try:
                    if root.resolve() == home.resolve():
                        continue
                except (OSError, RuntimeError) as exc:
                    raise MountMaskError(f"{path}: cannot inspect {key}: {exc}") from exc
            if not _policy_present(path, key):
                continue
            table = _table(_read(path, key), table_name, path)
            if "mask_mount_points" in table:
                raise MountMaskError(f"{key} is global-only; remove it from {label} config {path}")

    v2_path = home / ".config/lince/lince.toml"
    v2_key = "[filesystem].mask_mount_points"
    if _policy_present(v2_path, v2_key):
        table = _read(v2_path, v2_key)
        _check_v2_version(table, v2_path)
        return _values(_table(table, "filesystem", v2_path), v2_path, "filesystem")

    legacy_path = home / ".agent-sandbox/config.toml"
    legacy_key = "[sandbox].mask_mount_points"
    if _policy_present(legacy_path, legacy_key):
        return _values(_table(_read(legacy_path, legacy_key), "sandbox", legacy_path),
                       legacy_path, "sandbox")
    return ()


def _mounted_points() -> set[Path]:
    """Read exact mountpoints from this process's mount namespace, decoding mountinfo escapes."""
    try:
        # Only LF ends a record and ASCII space separates fields. In particular,
        # do not translate literal CR or split on Unicode whitespace in a name.
        lines = _MOUNTINFO.read_bytes().decode("utf-8").split("\n")
    except (OSError, UnicodeError) as exc:
        raise MountMaskError(f"cannot read {_MOUNTINFO} to check mounted paths: {exc}") from exc
    if lines[-1] == "":
        lines.pop()
    points = set()
    for line in lines:
        fields = line.split(" ", 5)
        if len(fields) < 6 or fields[4] == "":
            raise MountMaskError(f"invalid {_MOUNTINFO}: cannot determine mounted paths")
        decoded = _MOUNT_ESCAPE.sub(lambda match: chr(int(match.group(1), 8)), fields[4])
        points.add(Path(decoded))
    return points


class MountMaskDecision(NamedTuple):
    """Validated overlay paths and the subset absent from the mount snapshot."""

    points: tuple[Path, ...]
    unmounted: frozenset[Path]


def inspect_mount_mask_points(paths: tuple[Path, ...]) -> MountMaskDecision:
    """Validate without following links and retain the exact mountpoint snapshot.

    Points are ordered ancestor-first. An existing directory that is not an
    exact mountpoint remains in the mask plan.
    """
    if not paths:
        return MountMaskDecision((), frozenset())
    validated = set()
    for raw in paths:
        if not raw.is_absolute() or "~" in raw.parts or ".." in raw.parts:
            raise MountMaskError(f"{raw}: mask mount point must be absolute, without ~ or ..")
        # Path collapses redundant separators and dots, but never dereferences links.
        point = Path("/", *raw.parts[1:])
        if point in _ESSENTIAL_MOUNT_POINTS:
            raise MountMaskError(f"{point}: cannot mask an essential mount point")
        current = Path("/")
        for component in point.parts[1:]:
            current = current / component
            try:
                mode = current.lstat().st_mode
            except FileNotFoundError as exc:
                raise MountMaskError(f"{current}: mask mount point does not exist") from exc
            except OSError as exc:
                raise MountMaskError(f"{current}: cannot inspect mask mount point: {exc}") from exc
            if stat.S_ISLNK(mode):
                raise MountMaskError(f"{current}: mask mount point contains a symlink")
            if not stat.S_ISDIR(mode):
                raise MountMaskError(f"{current}: mask mount point is not a directory")
        if point in validated:
            raise MountMaskError(f"{point}: duplicate mask mount point")
        validated.add(point)

    mounted = _mounted_points()
    ordered = tuple(sorted(validated, key=lambda path: (len(path.parts), str(path))))
    return MountMaskDecision(ordered, frozenset(validated - mounted))


def validate_mount_mask_points(paths: tuple[Path, ...]) -> tuple[Path, ...]:
    """Preserve the standalone run/learn warning and return the validated points."""
    decision = inspect_mount_mask_points(paths)
    for point in decision.points:
        if point in decision.unmounted:
            print(f"agent-sandbox: warning: {point}: path is not mounted at launch; "
                  "masking the path anyway", file=sys.stderr)
    return decision.points


def _within(path: Path, parent: Path) -> bool:
    return path == parent or parent in path.parents


def dashboard_mount_summary(decision: MountMaskDecision, project: Path, raw_overrides: list[str]) -> str:
    """Describe the generated launch plan, not the eventual sandbox state."""
    title = "paths requested for masking" if raw_overrides else "planned tmpfs overlays"
    lines = [f"Mount masking: {title}"]
    for point in decision.points:
        status = "not mounted at launch" if point in decision.unmounted else "mounted at launch"
        lines.append(f"  {str(point)!r} ({status})")
    overrides = ", ".join(repr(key) for key in raw_overrides) or "none"
    lines.append(f"Raw bwrap overrides: {overrides}")
    relation = ""
    if project in decision.points:
        relation = " at a mask point"
    elif any(_within(project, point) for point in decision.points):
        relation = " beneath a mask"
    if raw_overrides:
        workdir = "requested writable bind" + relation
    else:
        workdir = "writable, re-exposed" + relation if relation else "writable bind; not inside a mask"
    lines.append(f"Workdir: {str(project)!r} ({workdir})")
    return "\n".join(lines)


def _dirs_between(parent: Path, child: Path) -> list[str]:
    """Make each component traversable after a parent tmpfs hides the tree."""
    result: list[str] = []
    current = parent
    for part in child.relative_to(parent).parts:
        current = current / part
        result += ["--dir", str(current)]
    return result


def project_bind_args(project: Path, pins: tuple[Path, ...] = ()) -> list[str]:
    """Bind the writable project, then pin any protected directory ancestors."""
    return [item for path in (project, *pins) for item in ("--bind", str(path), str(path))]


def mask_mount_args(paths: tuple[Path, ...], project_dir: Path, *, project_pins: tuple[Path, ...] = ()) -> list[str]:
    """Plan ordered overlays and a persistent project bind for an opt-in run."""
    args: list[str] = []
    project = project_dir.resolve()
    for point in paths:
        parents = [previous for previous in paths if previous != point and _within(point, previous)]
        if parents:
            args += _dirs_between(parents[-1], point)
        args += ["--tmpfs", str(point)]

    parents = [point for point in paths if _within(project, point)]
    if parents:
        args += _dirs_between(parents[-1], project)
    args += project_bind_args(project, project_pins)

    # A project bind also overlays masks inside that project. Reapply those
    # masks so the project remains writable without revealing those children.
    reapplied: list[Path] = []
    for point in paths:
        if point != project and _within(point, project):
            parents = [previous for previous in reapplied if _within(point, previous)]
            if parents:
                args += _dirs_between(parents[-1], point)
            args += ["--tmpfs", str(point)]
            reapplied.append(point)
    return args


_BIND_OPTIONS = frozenset(("--bind", "--ro-bind", "--dev-bind", "--bind-try",
                           "--ro-bind-try", "--dev-bind-try"))
_MOUNT_OPTIONS = frozenset(("--tmpfs", "--dev", "--proc", "--mqueue"))


def _host_path(value: str) -> Path:
    # bwrap binds use host sources, including paths reached through symlinks.
    # Resolve destinations conservatively too: a host symlink alias could
    # target a masked point, and refusing it is safer than overlooking it.
    try:
        return Path(value).resolve()
    except (OSError, RuntimeError) as exc:
        raise MountMaskError(f"{value}: cannot inspect automatic mount path: {exc}") from exc


def check_mount_exposures(argv: list[str], paths: tuple[Path, ...], project_dir: Path, *,
                          project_pins: tuple[Path, ...] = (), protected_overlays: tuple[Path, ...] = (),
                          require_workdir_bind: bool = False) -> None:
    """Fail closed if generated mounts reveal original content after masking.

    Call with the *final* bwrap argv, excluding explicit experimental raw args.
    Mount source paths refer to the host namespace, not the earlier overlays.
    """
    if not paths:
        return
    mounts: list[tuple[str, Path | None, Path]] = []
    lexical_targets: list[Path] = []

    def add_mount(option: str, source: str | None, target: str) -> None:
        mounts.append((option, _host_path(source) if source is not None else None, _host_path(target)))
        if require_workdir_bind:
            # Path strips redundant separators and dots but leaves '..':
            # collapsing it could hide a symlink traversal in the sandbox.
            lexical_targets.append(Path(target))

    i = 1
    while i < len(argv) and argv[i] != "--":
        option = argv[i]
        if option in _BIND_OPTIONS:
            if i + 2 >= len(argv):
                raise MountMaskError(f"incomplete bwrap mount option: {option}")
            add_mount(option, argv[i + 1], argv[i + 2])
            i += 3
        elif option in _MOUNT_OPTIONS:
            if i + 1 >= len(argv):
                raise MountMaskError(f"incomplete bwrap mount option: {option}")
            add_mount(option, None, argv[i + 1])
            i += 2
        elif option == "--setenv":
            i += 3
        elif option in ("--dir", "--unsetenv", "--chdir"):
            i += 2
        elif option in ("--symlink", "--file", "--bind-data"):
            i += 3
        else:
            i += 1

    project = project_dir.resolve()
    if require_workdir_bind:
        # A late runtime mount at the workdir or an ancestor can replace its
        # host bind even when none of the configured masks overlap the project.
        # Either spelling can shadow the workdir. Only a canonical destination
        # can prove restoration: a host alias may be hidden by an earlier mount.
        cover = next(((mount, lexical) for mount, lexical in zip(reversed(mounts), reversed(lexical_targets))
                      if _within(project, mount[2]) or _within(project, lexical)), None)
        if cover is None:
            raise MountMaskError(f"missing generated bwrap bind for workdir {str(project)!r}")
        (option, source, target), lexical = cover
        if not (option == "--bind" and source == target == lexical):
            raise MountMaskError(f"generated bwrap mount shadows the workdir at {str(target)!r}; "
                                 "choose a different workdir")

    for point in paths:
        covering = [(option, src, dest) for option, src, dest in mounts if _within(point, dest)]
        if not covering:
            raise MountMaskError(f"{point}: missing mask mount in bwrap command")
        option, src, dest = covering[-1]
        if not (option == "--tmpfs" and (dest == point or dest in protected_overlays) or
                option == "--bind" and dest == project and point == project and src == project):
            raise MountMaskError(f"{point}: automatic mount at {dest} would re-expose a masked path; "
                                 "remove the overlapping mount or change mask_mount_points")

        for index, (option, src, dest) in enumerate(mounts):
            if src is None:
                continue
            # Generated pins only self-bind parts of the already-authorized
            # project immediately after the project bind, before inner masks.
            if option == "--bind" and src == dest and (src == project or src in project_pins):
                continue
            if _within(src, point):
                # A subsequent tmpfs at the destination (or its ancestor)
                # completely obscures this exposure in the final namespace.
                if any(later == "--tmpfs" and _within(dest, target)
                       for later, _, target in mounts[index + 1:]):
                    continue
                raise MountMaskError(f"{src}: automatic {option} to {dest} would expose content from masked "
                                     f"{point}; remove the overlapping mount or change mask_mount_points")

            if _within(point, src):
                # Binding a parent maps the protected child to a *different*
                # location. Masking point itself cannot hide that alias.
                alias = dest / point.relative_to(src)
                covering = next(((later, later_src, target)
                                 for later, later_src, target in reversed(mounts[index + 1:])
                                 if _within(alias, target)), None)
                if covering:
                    later, later_src, target = covering
                    if later in _MOUNT_OPTIONS:
                        continue
                    if later in _BIND_OPTIONS:
                        mapped_child = _host_path(str(later_src / alias.relative_to(target)))
                        if (later == "--bind" and later_src == target == project or
                                not _within(mapped_child, point) and not _within(point, mapped_child)):
                            continue
                raise MountMaskError(f"{src}: automatic {option} to {dest} would expose masked "
                                     f"{point} at {alias}; add a later isolated overlay there or remove the bind")

    # Hooks need this always-generated host status bind. An opt-in tmpfs may
    # hide an earlier mount; a run with no reachable status directory is not
    # equivalent to a safely masked run.
    status = Path("/tmp/lince-dashboard")
    if any(_within(status, point) for point in paths):
        covering = [(option, src, dest) for option, src, dest in mounts if _within(status, dest)]
        if not covering or not (covering[-1] == ("--bind", status, status) or
                                covering[-1] == ("--bind", project, project)
                                and _within(status, project)):
            raise MountMaskError(f"{status}: mask_mount_points would hide the required status runtime bind; "
                                 "choose a narrower mask mount point")


def check_required_executables(argv: list[str], paths: tuple[Path, ...], project_dir: Path,
                               commands: tuple[str, ...]) -> None:
    """Check required exec paths in the final generated mount view, before spawning bwrap.

    Bind sources are host paths; the most recent mount covering an exec path
    determines whether that file survives the overlays. For a bare command,
    search the actual PATH passed to bwrap (not the host shell's PATH).
    """
    if not paths:
        return
    options = argv[:argv.index("--")]
    mounts: list[tuple[str, Path | None, Path]] = []
    sandbox_path = ""
    i = 1
    while i < len(options):
        option = options[i]
        if option in _BIND_OPTIONS:
            mounts.append((option, Path(options[i + 1]), Path(options[i + 2])))
            i += 3
        elif option in _MOUNT_OPTIONS:
            mounts.append((option, None, Path(options[i + 1])))
            i += 2
        elif option == "--setenv":
            if options[i + 1] == "PATH":
                sandbox_path = options[i + 2]
            i += 3
        elif option in ("--symlink", "--file", "--bind-data"):
            i += 3
        elif option in ("--dir", "--unsetenv", "--chdir"):
            i += 2
        else:
            i += 1

    def visible_executable(candidate: Path, visited: frozenset[Path] = frozenset()) -> Path | None:
        # Normalize only lexical dot components; resolve links after mapping
        # each component into the namespace, never through the host view.
        candidate = Path(os.path.normpath(str(candidate)))
        if candidate in visited:
            return None
        covering = next(((source, dest) for _, source, dest in reversed(mounts)
                         if _within(candidate, dest)), None)
        if covering is None or covering[0] is None:
            return None
        source, dest = covering
        # bwrap resolves the bind *source* on the host, but symlinks in
        # children of that source are traversed inside the final namespace.
        # Follow those components at their destination spelling, restarting
        # mount lookup after each link (a target may be masked or remounted).
        relative = candidate.relative_to(dest)
        mapped = source.resolve()
        namespace = dest
        for index, part in enumerate(relative.parts):
            mapped /= part
            namespace /= part
            if mapped.is_symlink():
                link = mapped.readlink()
                target = link if link.is_absolute() else Path(os.path.normpath(str(namespace.parent / link)))
                return visible_executable(target.joinpath(*relative.parts[index + 1:]), visited | {candidate})
        if not mapped.is_file() or not os.access(mapped, os.X_OK):
            return None
        # A symlink in a parent component can likewise resolve into a mask,
        # unless a final bind replaced that parent with different content.
        resolved = candidate.resolve()
        if resolved != candidate and mapped == candidate:
            return visible_executable(resolved, visited | {candidate})
        return mapped

    pending = list(commands)
    checked: set[str] = set()
    while pending:
        command = pending.pop(0)
        if command in checked:
            continue
        checked.add(command)
        if "/" in command:
            candidate = Path(command)
            if not candidate.is_absolute():
                candidate = project_dir / candidate
            candidates = [candidate]
        else:
            candidates = [Path(directory or ".") / command for directory in sandbox_path.split(":")]

        def has_executable_source(candidate: Path) -> bool:
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return True
            covering = next(((source, dest) for _, source, dest in reversed(mounts)
                             if _within(candidate, dest)), None)
            if covering is None or covering[0] is None:
                return False
            source, dest = covering
            mapped = source / candidate.relative_to(dest)
            return mapped.is_file() and os.access(mapped, os.X_OK)

        possible = [candidate for candidate in candidates if has_executable_source(candidate)]
        visible = next((source for candidate in possible if (source := visible_executable(candidate)) is not None),
                       None)
        if possible and visible is None:
            raise MountMaskError(f"{command}: mask_mount_points hides a required executable in the final "
                                 "sandbox view; move it into the project or choose a narrower mask mount point")
        if visible is not None:
            # An executable script also needs its kernel shebang interpreter.
            # Inspect the source that survives the final bind, not an earlier
            # host file shadowed at the same destination.
            try:
                with visible.open("rb") as stream:
                    first_line = stream.readline(256)
            except OSError:
                continue
            if first_line.startswith(b"#!"):
                try:
                    shebang = shlex.split(first_line[2:].decode("utf-8"))
                except (UnicodeError, ValueError):
                    continue
                if shebang:
                    pending.append(shebang[0])
                    if shebang[0] == "/usr/bin/env":
                        args = [arg for arg in shebang[1:] if not arg.startswith("-")]
                        if args:
                            pending.append(args[0])
