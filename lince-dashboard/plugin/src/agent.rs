use std::collections::HashMap;
use std::path::{Path, PathBuf};

use zellij_tile::prelude::*;

use crate::config::{
    shell_escape, AgentTypeConfig, DashboardConfig, DEFAULT_SANDBOX_COMMAND,
};
use crate::sandbox_backend::SandboxBackend;

/// Name of the lifecycle wrapper script for agents without native hooks.
const AGENT_WRAPPER: &str = "lince-agent-wrapper";
use crate::types::{AgentInfo, AgentStatus};

/// Close-pane keybinding hint appended to every agent pane title.
/// Keep in sync with the actual binding in `config.kdl` (`bind "Alt f" { ToggleFloatingPanes; }`).
const CLOSE_PANE_HINT: &str = " │ Alt+f to close";

/// Variant suffixes stripped by `agent_type_base_name()`.
/// Add new suffixes here when new sandbox variants are introduced.
const AGENT_TYPE_SUFFIXES: &[&str] = &[
    "-unsandboxed",
    "-bwrap",
    "-nono",
    "-paranoid",
    "-permissive",
];

/// Extract base agent type name, stripping sandbox variant suffixes.
/// e.g. "claude-unsandboxed" → "claude", "codex-bwrap" → "codex", "gemini" → "gemini".
///
/// Stripping is repeated so *compound* variant suffixes collapse to the base:
/// "claude-paranoid-unsandboxed" → "claude" (level + backend), not "claude-paranoid".
/// Without this, a per-level entry that also carries a derived `-unsandboxed`
/// variant survives as its own base and shows up as a duplicate wizard row
/// (#202 regression — defence-in-depth alongside the resolver-side fold).
pub fn agent_type_base_name(agent_type: &str) -> &str {
    let mut name = agent_type;
    loop {
        let mut matched = false;
        for suffix in AGENT_TYPE_SUFFIXES {
            if let Some(base) = name.strip_suffix(suffix) {
                name = base;
                matched = true;
                break;
            }
        }
        if !matched {
            return name;
        }
    }
}

/// Glyph for a sandbox isolation level. Fixed mapping (not user-overridable),
/// kept stable so the visual cue on a pane title stays consistent even when
/// the wizard's color palette is customized. Unknown levels get a neutral
/// square so custom levels don't break the layout.
pub fn sandbox_level_glyph(level: &str) -> &'static str {
    match level {
        "paranoid" => "\u{1F7E2}",   // 🟢
        "normal" => "\u{1F535}",     // 🔵
        "permissive" => "\u{1F7E1}", // 🟡
        _ => "\u{26AA}",             // ⚪
    }
}

/// Build pane title with a sandbox-level indicator.
///
/// - Non-sandboxed agent types: `[NON-SANDBOXED] <name>` (unchanged).
/// - Sandboxed with a known level: `<glyph> [<level>] <name>`, e.g. `🟢 [paranoid] agent-1`.
///   The level is taken from `sandbox_level_override` (runtime wizard selection) first,
///   then falls back to the TOML-pinned `sandbox_level` for the agent type.
/// - Sandboxed with no level anywhere (legacy static command): `<name>` (unchanged).
///
/// The per-instance `icon` (#166, a distinctive emoji) is prepended when
/// non-empty — it renders inside the title regardless of the (theme-driven,
/// green) pane frame, which a plugin cannot recolor. An empty `icon` is a no-op.
pub fn pane_title(
    name: &str,
    agent_type: &str,
    agent_types: &HashMap<String, AgentTypeConfig>,
    sandbox_level_override: Option<&str>,
    icon: &str,
) -> String {
    let pre = if icon.is_empty() {
        String::new()
    } else {
        format!("{} ", icon)
    };
    let cfg = agent_types.get(agent_type);
    let sandboxed = cfg.map_or(true, |c| c.sandboxed);
    if !sandboxed {
        return format!("{}[NON-SANDBOXED] {}{}", pre, name, CLOSE_PANE_HINT);
    }
    let level = sandbox_level_override
        .or_else(|| cfg.and_then(|c| c.sandbox_level.as_deref()));
    match level {
        Some(level) => format!("{}{} [{}] {}{}", pre, sandbox_level_glyph(level), level, name, CLOSE_PANE_HINT),
        None => format!("{}{}{}", pre, name, CLOSE_PANE_HINT),
    }
}

/// Pick the per-instance marker slot for a freshly spawned agent (#166).
///
/// Returns the first slot whose marker isn't currently used by a live agent —
/// guaranteeing distinct markers for all concurrently-open agents up to the
/// pool size. When every slot is taken, wraps deterministically by `next_id`.
/// `None` when the marker pool is empty (instance markers disabled).
pub fn pick_instance_slot(icons: &[String], agents: &[AgentInfo], next_id: u32) -> Option<usize> {
    if icons.is_empty() {
        return None;
    }
    let free = (0..icons.len()).find(|&i| !agents.iter().any(|a| a.icon == icons[i]));
    Some(free.unwrap_or((next_id as usize) % icons.len()))
}

/// Suggest a default agent name derived from the working-directory basename (#167).
///
/// - Basename = last path component of `project_dir` (a leading `~` and trailing
///   `/` are stripped first), so `~/myPrj/` → `myPrj`.
/// - When the basename is empty / `.` / `..`, falls back to the legacy
///   `<fallback_base>-<next_id + 1>` scheme.
/// - Otherwise returns `<basename>-<n>` where `n` is one past the highest `N`
///   among existing agents named `<basename>-<N>` (starts at 1).
pub fn suggest_agent_name(
    project_dir: &str,
    agents: &[AgentInfo],
    next_id: u32,
    fallback_base: &str,
) -> String {
    let trimmed = project_dir.trim();
    let without_tilde = trimmed.strip_prefix('~').unwrap_or(trimmed);
    let basename = without_tilde.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if basename.is_empty() || basename == "." || basename == ".." {
        return format!("{}-{}", fallback_base, next_id + 1);
    }
    let prefix = format!("{}-", basename);
    let max_existing = agents
        .iter()
        .filter_map(|a| a.name.strip_prefix(&prefix))
        .filter_map(|suffix| suffix.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    format!("{}-{}", basename, max_existing + 1)
}

/// Default floating pane coordinates for agent panes (80% x 85%, centered).
pub fn default_agent_pane_coords() -> FloatingPaneCoordinates {
    FloatingPaneCoordinates::default()
        .with_x_percent(20)
        .with_y_percent(5)
        .with_width_percent(80)
        .with_height_percent(85)
}

/// Floating pane coordinates for the tiled layout's viewport area (B).
///
/// The tiled layout has three fixed panes:
/// ```text
/// ┌──────────────┬─────────────────────┐
/// │  A 40%×70%   │  B 60%×100%          │
/// │  (dashboard) │  (agent viewport)    │
/// ├──────────────┤                      │
/// │  C 40%×30%   │                      │
/// │  (shell/vox) │                      │
/// └──────────────┴─────────────────────┘
/// ```
///
/// B is the right column — full height, 60% width. Accounting for the
/// tab-bar (~2%) and status-bar (~4%), the overlay starts at y=2% and
/// spans roughly 99% height.


use crate::config::now_secs;

/// Apply placeholder substitution to a command template.
///
/// Replaces `{agent_id}`, `{project_dir}`, `{provider}` (canonical) and
/// `{profile}` (legacy alias — kept for back-compat with existing
/// `agents-defaults.toml` files; both expand to the provider name).
fn expand_command_template(
    template: &[String],
    agent_id: &str,
    project_dir: &str,
    provider: Option<&str>,
) -> Vec<String> {
    let prov = provider.unwrap_or("");
    template
        .iter()
        .map(|arg| {
            arg.replace("{agent_id}", agent_id)
                .replace("{project_dir}", project_dir)
                .replace("{provider}", prov)
                .replace("{profile}", prov)
        })
        .collect()
}

/// Resolve the nono profile filename for an agent at a given sandbox level.
///
/// `normal` maps to the base profile (`lince-<agent>`); any other value
/// becomes a suffixed profile (`lince-<agent>-<level>`). This is intentionally
/// a free-form mapping so users can drop a custom profile at
/// `~/.config/nono/profiles/lince-<agent>-<custom>.json` and reference it via
/// `sandbox_level = "<custom>"` without any plugin changes.
pub fn resolve_nono_profile(agent_type: &str, level: &str) -> String {
    if level == "normal" {
        format!("lince-{}", agent_type)
    } else {
        format!("lince-{}-{}", agent_type, level)
    }
}

/// Synthesize the command template for a sandboxed agent based on the
/// (backend, level) pair. Returns `None` if the agent type doesn't yet have
/// a known inner-command shape (follow-up tasks add agents incrementally).
///
/// `agent_id` and `project_dir` are baked in directly: the
/// non-bash-wrapper branches (bwrap, normal nono) emit them as separate
/// argv elements where shell parsing doesn't apply, and the paranoid
/// nono bash wrapper substitutes them with `shell_quote()` so paths
/// containing whitespace, `"`, or `$` can't break the wrapper or open a
/// shell-injection surface (defense-in-depth: project_dir comes from
/// local UI, but quoting costs nothing).
///
/// The returned argv is final — no more placeholder substitution needed
/// downstream.
/// Backends whose spawn rides the generic `agent-sandbox run` argv (and thus
/// must also receive the `-P <provider>` passthrough in `spawn_agent_custom`).
fn backend_rides_agent_sandbox(backend: &SandboxBackend) -> bool {
    matches!(
        backend,
        SandboxBackend::AgentSandbox | SandboxBackend::Seatbelt
    )
}

fn synthesize_sandboxed_command(
    agent_type: &str,
    backend: &SandboxBackend,
    level: &str,
    agent_id: &str,
    project_dir: &str,
    type_config: Option<&AgentTypeConfig>,
) -> Option<Vec<String>> {
    let base = agent_type_base_name(agent_type);

    // AgentSandbox (bwrap) and Seatbelt don't need per-agent inner-command
    // knowledge — agent-sandbox resolves the inner binary and args itself via
    // --agent, and implements both backends. Handle them generically so any
    // agent type (including future ones) gets --sandbox-level passed through
    // correctly. Seatbelt pins `--backend seatbelt` explicitly so the wizard's
    // choice survives whatever the user's [sandbox].backend config says (#237);
    // bwrap stays unpinned so the script's `auto` keeps deciding.
    if backend_rides_agent_sandbox(backend) {
        let mut cmd = vec![
            "agent-sandbox".to_string(),
            "run".to_string(),
            "-p".to_string(),
            project_dir.to_string(),
            "--id".to_string(),
            agent_id.to_string(),
            "--agent".to_string(),
            base.to_string(),
        ];
        if matches!(backend, SandboxBackend::Seatbelt) {
            cmd.push("--backend".to_string());
            cmd.push("seatbelt".to_string());
        }
        if level != "normal" {
            cmd.push("--sandbox-level".to_string());
            cmd.push(level.to_string());
        }
        return Some(cmd);
    }

    // Remaining backends (Nono, None) need per-agent knowledge:
    // (inner argv, $HOME subdir for the paranoid scratch).
    // codex's `--sandbox danger-full-access` disables its own filesystem
    // sandbox so it doesn't fight ours.
    let (inner_command, agent_home_subdir): (Vec<String>, &str) = match base {
        "claude" => (
            vec![
                "claude".to_string(),
                "--dangerously-skip-permissions".to_string(),
            ],
            ".claude",
        ),
        "codex" => (
            vec![
                "codex".to_string(),
                "--no-alt-screen".to_string(),
                "-a".to_string(),
                "never".to_string(),
                "--sandbox".to_string(),
                "danger-full-access".to_string(),
            ],
            ".codex",
        ),
        "gemini" => (vec!["gemini".to_string()], ".gemini"),
        // Bun-based binaries SIGABRT when spawned under Landlock, so
        // resolve and exec the native .opencode to skip the Node
        // launcher's spawnSync.
        "opencode" => (
            vec![
                "bash".to_string(),
                "-c".to_string(),
                "exec \"$(dirname \"$(readlink -f \"$(which opencode)\")\")/.opencode\" \"$@\""
                    .to_string(),
                "--".to_string(),
            ],
            ".config/opencode",
        ),
        "pi" => (vec!["pi".to_string()], ".pi"),
        // Raw shells (gh#91). No agent state dir — the scratch HOME used by
        // the paranoid wrapper would be empty, so we never enter the paranoid
        // branch (shells are pinned to sandbox_level=normal in
        // agents-defaults.toml). The empty subdir is benign for the other
        // branches: the bwrap path is built directly from the sandbox config
        // (it doesn't read agent_home_subdir), and the non-paranoid nono
        // branch ignores it entirely.
        "bash" => (vec!["bash".to_string()], ""),
        "zsh" => (vec!["zsh".to_string()], ""),
        "fish" => (vec!["fish".to_string()], ""),
        // Config-driven fallback: unknown agents use their [agents.<name>].command
        // as the inner command for nono/none synthesis. Requires a matching
        // nono profile at ~/.config/nono/profiles/lince-<agent>[-<level>].json.
        _ => match type_config {
            Some(cfg) => {
                let inner = expand_command_template(
                    &cfg.command, agent_id, project_dir, None,
                );
                let home_sub = cfg.sandbox_home_subdir
                    .as_deref()
                    .unwrap_or("");
                (inner, home_sub)
            }
            None => return None,
        },
    };

    let nono_profile = resolve_nono_profile(base, level);

    Some(match backend {
        SandboxBackend::Nono => {
            let inner_str = inner_command
                .iter()
                .map(|s| shell_quote(s))
                .collect::<Vec<_>>()
                .join(" ");
            if level == "paranoid" {
                // Bash wrapper: rsync ~/.<agent>/ into a scratch under
                // $XDG_RUNTIME_DIR, run nono with HOME=scratch, rm scratch
                // on EXIT. No `exec` so the EXIT trap fires. Caller-supplied
                // values are shell_quote'd before substitution.
                let bash = format!(
                    "set -e; \
                     SCRATCH=\"${{XDG_RUNTIME_DIR:-/tmp}}/lince-{agent_id}\"; \
                     mkdir -p -- \"$SCRATCH/{home_subdir}\"; \
                     trap 'rm -rf -- \"$SCRATCH\"' EXIT; \
                     if [ -d \"$HOME/{home_subdir}\" ]; then \
                       rsync -a --delete -- \"$HOME/{home_subdir}/\" \"$SCRATCH/{home_subdir}/\"; \
                     fi; \
                     HOME=\"$SCRATCH\" nono run --profile {nono_profile} --workdir {project_dir} -- {inner}",
                    agent_id = shell_quote(agent_id),
                    home_subdir = agent_home_subdir,
                    nono_profile = shell_quote(&nono_profile),
                    project_dir = shell_quote(project_dir),
                    inner = inner_str,
                );
                vec!["bash".to_string(), "-c".to_string(), bash]
            } else {
                let mut cmd = vec![
                    "nono".to_string(),
                    "run".to_string(),
                    "--profile".to_string(),
                    nono_profile,
                    "--workdir".to_string(),
                    project_dir.to_string(),
                    "--".to_string(),
                ];
                cmd.extend(inner_command);
                cmd
            }
        }
        SandboxBackend::None => inner_command,
        // AgentSandbox and Seatbelt handled by the early return above.
        SandboxBackend::AgentSandbox | SandboxBackend::Seatbelt => unreachable!(),
    })
}

/// Detect a `$VAR` / `${VAR}` self-reference where the referenced name
/// matches the key. These are passthrough declarations in
/// `agents-defaults.toml` (e.g. `ANTHROPIC_API_KEY = "$ANTHROPIC_API_KEY"`)
/// documenting which host env vars an unsandboxed agent expects.
///
/// We can't shell-expand them here: the spawn path execs `/usr/bin/env`
/// directly, and the WASI plugin sandbox doesn't reliably expose host env
/// to `std::env::var`. Emitting `K=$K` literally would override the value
/// inherited from the parent (Zellij) process with the string `$K`, which
/// is exactly the pi-unsandboxed auth bug. Skipping these entries lets the
/// inherited value flow through untouched.
///
/// Non-self-references (literal values like `"true"`, or hypothetical
/// cross-refs `KEY=$OTHER`) return false and continue to be emitted —
/// cross-refs aren't used in any shipped config and would need a separate
/// fix if introduced.
fn is_env_passthrough_self_ref(key: &str, value: &str) -> bool {
    let inner = if let Some(stripped) = value.strip_prefix("${") {
        stripped.strip_suffix('}')
    } else {
        value.strip_prefix('$')
    };
    matches!(inner, Some(name) if name == key)
}

/// POSIX shell quoting for embedding strings inside `bash -c '...'`
/// wrappers. Strings containing only alphanumerics and a few obviously
/// safe punctuation chars pass through unchanged for readability;
/// anything else is wrapped in single quotes, with embedded single
/// quotes escaped via the standard `'\''` idiom that lives in
/// `shell_escape`.
fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.' | ':'))
    {
        s.to_string()
    } else {
        format!("'{}'", shell_escape(s))
    }
}

pub struct Launch {
    pub info: AgentInfo,
    pub command: CommandToRun,
    pub token: String,
}

/// Only delegate policy to a literal, structurally known runner invocation.
/// In particular don't hand off a custom project override: the runner checks
/// its selected project instead of the guard workdir. Unrecognized forms are
/// still executed verbatim by the guard if policy is empty.
fn managed_runner(argv: &[String], workdir: &str) -> bool {
    let [runner, run, args @ ..] = argv else { return false };
    if runner != DEFAULT_SANDBOX_COMMAND || run != "run" {
        return false;
    }
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--" => break,
            "-p" | "--project" => {
                if !args.next().is_some_and(|path| path == workdir || path == ".") {
                    return false;
                }
            }
            "-a" | "--agent" | "--id" | "--backend" | "--sandbox-level" | "-P" | "--provider"
            | "--profile" | "--rw" | "--ro" => {
                if !args.next().is_some_and(|value| !value.starts_with('-')) {
                    return false;
                }
            }
            "--log" | "--no-log" | "--safe" => {},
            _ => return false,
        }
    }
    true
}

pub fn guard_path(host_home: &str) -> PathBuf {
    Path::new(host_home).join(".local/share/lince/dashboard-launch-v1/lince-dashboard-guard")
}

fn host_pane_cwd(workdir: &str) -> PathBuf {
    let path = Path::new(workdir);
    // Zellij translates these WASI mount prefixes in command pane cwd. A
    // root parent component leaves the OS path unchanged without matching a
    // virtual prefix. Both guard roots/argv keep the original host spelling.
    if ["/host", "/data", "/cache", "/tmp"].iter().any(|prefix| path.starts_with(prefix)) {
        PathBuf::from(format!("/..{workdir}"))
    } else {
        path.into()
    }
}

/// Shared construction boundary: the pane (including native rerun) always
/// executes the guard, never a command authorized by a cached plugin result.
fn spawn_inner(
    config: &DashboardConfig,
    next_id: &mut u32,
    agents: &[AgentInfo],
    name: String,
    agent_type: &str,
    provider: Option<String>,
    project_dir: String,
    dashboard_dir: &str,
    guard: PathBuf,
    sandbox_level_override: Option<String>,
    sandbox_backend_override: Option<SandboxBackend>,
) -> Result<Launch, String> {
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| "Cannot allocate a launch token".to_string())?;
    let token: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    *next_id += 1;
    let base = agent_type_base_name(agent_type);
    let id = format!("{}-{}", base, next_id);
    let name = if name.is_empty() { id.clone() } else { name };

    // Validate provider: drop it if it doesn't exist for this agent type.
    // Prevents failures when e.g. default_provider is "anthropic" but a codex
    // agent has no such provider, or when restoring a saved agent whose
    // provider was removed from config.
    let provider = provider.and_then(|p| {
        let available = config.providers_for_agent_type(agent_type);
        if available.iter().any(|a| a == &p) { Some(p) } else { None }
    });

    let (argv, runner_index) = if let Some(type_config) = config.agent_types.get(agent_type) {
        let mut expanded: Vec<String> = Vec::new();

        // For non-sandboxed agents, apply provider env vars via `env` command.
        // Sandboxed agents go through agent-sandbox which handles env internally
        // (see sandbox/agent-sandbox `_expand_env_value`, which resolves $VAR
        // against os.environ before handing off to bwrap).
        //
        // `$VARNAME` self-references are passthrough declarations — see
        // `is_env_passthrough_self_ref`. We skip them so the value inherited
        // from Zellij's parent process flows through; emitting them literally
        // would override the inherited value with the string "$VARNAME"
        // (this is the pi-unsandboxed auth bug).
        if !type_config.sandboxed {
            // Unset conflicting env vars from provider
            if let Some(ref prov_name) = provider {
                if let Some(details) = config.provider_details_for(agent_type, prov_name) {
                    for var in &details.env_unset {
                        expanded.push("-u".to_string());
                        expanded.push(var.clone());
                    }
                    for (k, v) in &details.env {
                        if is_env_passthrough_self_ref(k, v) {
                            continue;
                        }
                        expanded.push(format!("{}={}", k, v));
                    }
                }
            }
            // Agent-type env vars (e.g. API keys)
            for (k, v) in &type_config.env_vars {
                if is_env_passthrough_self_ref(k, v) {
                    continue;
                }
                expanded.push(format!("{}={}", k, v));
            }
        }

        // When `sandbox_level` is set, synthesize the command from
        // (agent_type, backend, level) instead of using the static template.
        // This is what enables the single-entry-per-agent model in
        // agents-defaults.toml.
        // Two paths produce the agent command: synthesize_sandboxed_command
        // bakes agent_id/project_dir directly into argv (with shell_quote
        // for values that end up inside a bash wrapper), so its output is
        // final and skips expand_command_template. The legacy/static path
        // (no sandbox_level set, or agent type not yet covered) goes
        // through the placeholder-substitution helper as before.
        // Runtime override takes precedence over the TOML-pinned sandbox_level.
        let effective_level = sandbox_level_override.as_deref()
            .or_else(|| type_config.sandbox_level.as_deref());
        // Same precedence rule for sandbox_backend.
        let effective_backend = sandbox_backend_override
            .as_ref()
            .unwrap_or(&type_config.sandbox_backend);
        let synthesized = effective_level.and_then(|level| {
            synthesize_sandboxed_command(
                agent_type,
                effective_backend,
                level,
                &id,
                &project_dir,
                Some(type_config),
            )
            .or_else(|| {
                eprintln!(
                    "lince-dashboard: sandbox_level={} not yet supported for agent_type={} — using static command",
                    level, agent_type
                );
                None
            })
        });
        let mut inner = synthesized.unwrap_or_else(|| {
            expand_command_template(&type_config.command, &id, &project_dir, provider.as_deref())
        });
        // For agents riding the agent-sandbox argv (bwrap and seatbelt), pass
        // the provider via -P flag so agent-sandbox can resolve the provider's
        // env vars internally. Nono agents already have `--profile` (nono's
        // own concept, unrelated to provider) baked into their command
        // template.
        if type_config.sandboxed && backend_rides_agent_sandbox(effective_backend) {
            if let Some(ref p) = provider {
                if !p.is_empty() {
                    inner.push("-P".to_string());
                    inner.push(p.clone());
                }
            }
        }
        // Classify the executable we built, not the configured badge. An
        // arbitrary env prefix can redirect wrappers via PATH or HOME.
        let managed = expanded.is_empty() && managed_runner(&inner, &project_dir);

        expanded.push(format!("LINCE_AGENT_ID={}", id));
        expanded.push(format!("LINCE_STATUS_DIR={}", config.status_file_dir));
        // Host wrapper owns credentials/lifetime; the original TUI is its child.
        if !type_config.sandboxed || backend_rides_agent_sandbox(effective_backend) {
            expanded.extend(["lince-msg-host".into(), "run".into(), "--alias".into(), name.clone(),
                "--agent".into(), base.into(), "--".into()]);
        }
        if matches!(base, "bob" | "codex") {
            expanded.extend([format!("lince-{base}-startup"), "--".into()]);
        }
        if !type_config.has_native_hooks {
            expanded.push(AGENT_WRAPPER.to_string());
            expanded.push(id.clone());
            expanded.push(type_config.status_pipe_name.clone());
        }
        // The index counts the original executable as well as the wrapper argv.
        let index = managed.then(|| 1 + expanded.len());
        expanded.extend(inner);
        (expanded, index)
    } else {
        // Legacy fallback: use sandbox_command (backward compat when agent_types not loaded)
        let mut args: Vec<String> = vec![
            format!("LINCE_AGENT_ID={}", id),
            config.sandbox_command.clone(),
            "run".to_string(),
        ];
        if let Some(ref p) = provider {
            if !p.is_empty() {
                args.push("-P".to_string());
                args.push(p.clone());
            }
        }
        args.push("-p".to_string());
        args.push(project_dir.clone());
        let index = (config.sandbox_command == DEFAULT_SANDBOX_COMMAND).then_some(2);
        (args, index)
    };

    let mut args = vec![
        "launch".into(), "--token".into(), token.clone(),
        "--dashboard-dir".into(), dashboard_dir.into(),
        "--workdir".into(), project_dir.clone(),
        "--route".into(), if runner_index.is_some() { "agent-sandbox" } else { "unmanaged" }.into(),
    ];
    if let Some(index) = runner_index {
        args.extend(["--runner-index".into(), index.to_string()]);
    }
    args.extend(["--".into(), "/usr/bin/env".into()]);
    args.extend(argv);
    // Zellij emits no rerun event when it cannot spawn the pane executable.
    // Spawn the system shell and have it exec only the installed guard with
    // literal arguments, so missing guard/interpreter is an observable exit.
    let mut shell_args = vec!["-c".into(), "exec \"$@\"".into(), "lince-launch".into(),
        guard.into_os_string().into_string().map_err(|_| "Invalid host guard path")?];
    shell_args.extend(args);
    let command = CommandToRun {
        path: PathBuf::from("/bin/sh"),
        args: shell_args,
        cwd: Some(host_pane_cwd(&project_dir)),
    };

    let started_at = now_secs();

    // Resolve the effective sandbox level to store on AgentInfo for color-coding and save/restore.
    let resolved_sandbox_level = sandbox_level_override
        .or_else(|| config.agent_types.get(agent_type).and_then(|c| c.sandbox_level.clone()));
    // Resolved backend for save/restore + dashboard table label override.
    let resolved_sandbox_backend = sandbox_backend_override
        .or_else(|| config.agent_types.get(agent_type).map(|c| c.sandbox_backend.clone()));

    // #166: claim a per-instance marker not already in use by a live agent.
    let slot = pick_instance_slot(&config.instance_icons, agents, *next_id);
    let icon = slot
        .and_then(|i| config.instance_icons.get(i).cloned())
        .unwrap_or_default();

    let info = AgentInfo {
        id,
        name,
        agent_type: agent_type.to_string(),
        provider,
        project_dir,
        // A guard receipt does not confirm agent startup.
        status: AgentStatus::Unknown,
        pane_id: None,
        started_at: if started_at > 0 { Some(started_at) } else { None },
        last_error: None,
        exit_code: None,
        group: None,
        last_polled_event: None,
        sandbox_level: resolved_sandbox_level,
        sandbox_backend: resolved_sandbox_backend,
        transcript_path: None,
        enforced: None,
        icon,
    };
    Ok(Launch { info, command, token })
}

/// Prepare a guarded launch with custom name, provider, project directory, and optional sandbox overrides.
///
/// `sandbox_level_override` / `sandbox_backend_override` are the runtime values selected in the
/// wizard (or restored from saved state). When `None`, `spawn_inner` falls back to the
/// TOML-pinned values for the agent type.
pub fn spawn_agent_custom(
    config: &DashboardConfig,
    next_id: &mut u32,
    agents: &[AgentInfo],
    custom_name: String,
    agent_type: &str,
    custom_provider: Option<String>,
    custom_project_dir: String,
    launch_dir: Option<&str>,
    host_home: Option<&str>,
    sandbox_level_override: Option<String>,
    sandbox_backend_override: Option<SandboxBackend>,
) -> Result<Launch, String> {
    let provider = match custom_provider {
        Some(ref p) if p.is_empty() => None,
        other => other,
    };
    let dashboard_dir = launch_dir.filter(|dir| Path::new(dir).is_absolute())
        .ok_or("Dashboard launch directory unavailable; retry once it has been detected")?;
    let home = host_home.filter(|dir| Path::new(dir).is_absolute())
        .ok_or("Host launch guard unavailable: host HOME could not be determined")?;
    let project = match custom_project_dir.as_str() {
        "" => PathBuf::from(dashboard_dir),
        "~" => PathBuf::from(home),
        dir if dir.starts_with("~/") => Path::new(home).join(dir.trim_start_matches("~/").trim_start_matches('/')),
        dir if dir.starts_with('~') => return Err("Project directory must use an absolute path or ~/".into()),
        dir => Path::new(dashboard_dir).join(dir),
    };
    let project_dir = project.into_os_string().into_string().map_err(|_| "Invalid project directory")?;

    spawn_inner(
        config,
        next_id,
        agents,
        custom_name,
        agent_type,
        provider,
        project_dir,
        dashboard_dir,
        guard_path(home),
        sandbox_level_override,
        sandbox_backend_override,
    )
}

/// Stop an agent by closing its pane.
pub fn stop_agent(agent: &AgentInfo) {
    if let Some(pid) = agent.pane_id {
        close_terminal_pane(pid);
    }
}

/// Update agent pane tracking based on PaneManifest from a PaneUpdate event.
/// Returns true if any agent state changed (to avoid unnecessary re-renders).
pub fn reconcile_panes(
    agents: &mut [AgentInfo],
    manifest: &PaneManifest,
) -> bool {
    let mut changed = false;

    let mut all_panes: Vec<&PaneInfo> = Vec::new();
    for panes in manifest.panes.values() {
        for pane in panes {
            if !pane.is_plugin {
                all_panes.push(pane);
            }
        }
    }

    use std::collections::HashSet;

    let all_pane_ids: HashSet<u32> = all_panes.iter().map(|p| p.id).collect();
    for agent in agents.iter_mut() {
        if let Some(pid) = agent.pane_id {
            if !all_pane_ids.contains(&pid) {
                // A forwarded/CLI manifest can predate a newly opened pane.
                // Confirm disappearance against the live screen before releasing
                // its association.
                if get_pane_info(PaneId::Terminal(pid)).is_some() { continue; }
                agent.status = AgentStatus::Stopped;
                agent.pane_id = None;
                agent.exit_code = None;
                changed = true;
            } else if let Some(pane) = all_panes.iter().find(|p| p.id == pid) {
                if pane.exited && agent.status != AgentStatus::Stopped {
                    agent.exit_code = pane.exit_status;
                    agent.last_error = pane.exit_status.filter(|&c| c != 0).map(|c| format!("Process exited with code {c}"));
                    agent.status = AgentStatus::Stopped;
                    changed = true;
                }
            }
        }
    }

    // NOTE: We intentionally do NOT auto-remove stopped agents here.
    // Previously, agents whose panes exited were silently removed, which
    // caused restored agents to "disappear" if their pane command failed
    // before the user could see them.  Stopped agents now stay in the list
    // with a "Stopped" status until the user manually removes them with [x].

    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_managed_route_requires_the_literal_runner_and_aligned_project() {
        for (argv, managed) in [
            (&["agent-sandbox", "run", "-p", "/work", "--agent", "codex", "--", "-p", "/elsewhere"][..], true),
            (&["agent-sandbox", "run"][..], true),
            (&["agent-sandbox", "run", "--project", "/other"][..], false),
            (&["agent-sandbox", "run", "--proje=/other"][..], false),
            (&["agent-sandbox", "run", "--dry-run"][..], false),
            (&["custom-wrapper", "agent-sandbox", "run"][..], false),
        ] {
            let argv: Vec<_> = argv.iter().map(|s| s.to_string()).collect();
            assert_eq!(managed_runner(&argv, "/work"), managed, "{argv:?}");
        }
    }

    #[test]
    fn guarded_command_keeps_workdir_and_indexes_through_wrappers() {
        let mut config = DashboardConfig::default();
        config.agent_types = crate::config::embedded_agent_types().clone();
        let launch = spawn_agent_custom(
            &config, &mut 0, &[], "agent-sandbox run".into(), "codex", None, "~/my project".into(),
            Some("/dashboard"), Some("/tmp/host home"), Some("normal".into()), Some(SandboxBackend::AgentSandbox),
        ).unwrap();
        let command = launch.command;
        assert_eq!(command.path, PathBuf::from("/bin/sh"));
        assert_eq!(&command.args[..4], ["-c", "exec \"$@\"", "lince-launch", guard_path("/tmp/host home").to_str().unwrap()]);
        assert_eq!(command.cwd, Some(PathBuf::from("/../tmp/host home/my project")));
        let args = &command.args[4..];
        assert_eq!(&args[3..9], ["--dashboard-dir", "/dashboard", "--workdir", "/tmp/host home/my project", "--route", "agent-sandbox"]);
        let index: usize = args[10].parse().unwrap();
        let argv = &args[12..];
        assert_eq!(argv[0], "/usr/bin/env");
        assert!(argv[..index].iter().any(|arg| arg == "lince-codex-startup"));
        assert_eq!(&argv[index..index + 4], ["agent-sandbox", "run", "-p", "/tmp/host home/my project"]);
        assert!(!argv.iter().any(|arg| arg.contains(&launch.token)));
    }

    // --- #237: Seatbelt spawns must ride the agent-sandbox argv ---

    #[test]
    fn seatbelt_normal_routes_through_agent_sandbox_with_backend_pinned() {
        let argv = synthesize_sandboxed_command(
            "claude",
            &SandboxBackend::Seatbelt,
            "normal",
            "agent-3",
            "/tmp/proj",
            None,
        )
        .expect("seatbelt must synthesize a sandboxed command");
        assert_eq!(
            argv,
            vec![
                "agent-sandbox",
                "run",
                "-p",
                "/tmp/proj",
                "--id",
                "agent-3",
                "--agent",
                "claude",
                "--backend",
                "seatbelt",
            ]
        );
    }

    #[test]
    fn seatbelt_paranoid_appends_sandbox_level() {
        let argv = synthesize_sandboxed_command(
            "codex",
            &SandboxBackend::Seatbelt,
            "paranoid",
            "agent-7",
            "/tmp/proj",
            None,
        )
        .expect("seatbelt must synthesize a sandboxed command");
        assert_eq!(
            argv,
            vec![
                "agent-sandbox",
                "run",
                "-p",
                "/tmp/proj",
                "--id",
                "agent-7",
                "--agent",
                "codex",
                "--backend",
                "seatbelt",
                "--sandbox-level",
                "paranoid",
            ]
        );
    }

    #[test]
    fn agent_sandbox_arm_keeps_backend_unpinned() {
        // bwrap spawns stay flag-free so the script's `auto` (and the user's
        // [sandbox].backend) keeps deciding — only Seatbelt pins explicitly.
        let argv = synthesize_sandboxed_command(
            "claude",
            &SandboxBackend::AgentSandbox,
            "normal",
            "agent-1",
            "/tmp/proj",
            None,
        )
        .expect("agent-sandbox must synthesize a sandboxed command");
        assert!(!argv.contains(&"--backend".to_string()));
        assert_eq!(argv[0], "agent-sandbox");
    }

    #[test]
    fn provider_gate_covers_both_agent_sandbox_argv_backends() {
        // The -P provider passthrough must reach every backend that rides the
        // agent-sandbox argv (gate at spawn_agent_custom), i.e. bwrap AND seatbelt.
        assert!(backend_rides_agent_sandbox(&SandboxBackend::AgentSandbox));
        assert!(backend_rides_agent_sandbox(&SandboxBackend::Seatbelt));
        assert!(!backend_rides_agent_sandbox(&SandboxBackend::Nono));
        assert!(!backend_rides_agent_sandbox(&SandboxBackend::None));
    }

    #[test]
    fn base_name_strips_single_variant_suffix() {
        assert_eq!(agent_type_base_name("claude-unsandboxed"), "claude");
        assert_eq!(agent_type_base_name("codex-bwrap"), "codex");
        assert_eq!(agent_type_base_name("claude-paranoid"), "claude");
        assert_eq!(agent_type_base_name("claude-permissive"), "claude");
    }

    #[test]
    fn base_name_strips_compound_level_plus_backend_suffix() {
        // #202: a per-level entry carrying a derived `-unsandboxed` variant must
        // collapse all the way to the base, not stop at "claude-paranoid".
        assert_eq!(agent_type_base_name("claude-paranoid-unsandboxed"), "claude");
        assert_eq!(agent_type_base_name("codex-permissive-unsandboxed"), "codex");
    }

    #[test]
    fn base_name_leaves_plain_names_untouched() {
        assert_eq!(agent_type_base_name("gemini"), "gemini");
        assert_eq!(agent_type_base_name("claude"), "claude");
    }

    #[test]
    fn passthrough_self_ref_dollar_form() {
        assert!(is_env_passthrough_self_ref(
            "ANTHROPIC_API_KEY",
            "$ANTHROPIC_API_KEY"
        ));
    }

    #[test]
    fn passthrough_self_ref_brace_form() {
        assert!(is_env_passthrough_self_ref(
            "OPENAI_API_KEY",
            "${OPENAI_API_KEY}"
        ));
    }

    #[test]
    fn literal_values_are_not_passthrough() {
        assert!(!is_env_passthrough_self_ref(
            "GEMINI_FORCE_FILE_STORAGE",
            "true"
        ));
        assert!(!is_env_passthrough_self_ref("AWS_REGION", "us-east-1"));
    }

    #[test]
    fn cross_reference_is_not_passthrough() {
        // $OTHER is a different name — keep emitting it (the user explicitly
        // asked for a remap; today no shipped config does this, but we don't
        // want to silently drop it).
        assert!(!is_env_passthrough_self_ref(
            "ANTHROPIC_BASE_URL",
            "$OPENAI_BASE_URL"
        ));
    }

    #[test]
    fn empty_or_partial_dollar_is_not_passthrough() {
        assert!(!is_env_passthrough_self_ref("FOO", "$"));
        assert!(!is_env_passthrough_self_ref("FOO", "${FOO"));
        assert!(!is_env_passthrough_self_ref("FOO", "$FOO_EXTRA"));
        assert!(!is_env_passthrough_self_ref("FOO", ""));
    }

    /// Minimal AgentInfo for naming/marker tests (only `name` and `icon` matter).
    fn agent_with(name: &str, icon: &str) -> AgentInfo {
        AgentInfo {
            id: name.to_string(),
            name: name.to_string(),
            agent_type: "claude".to_string(),
            provider: None,
            project_dir: String::new(),
            status: AgentStatus::Unknown,
            pane_id: None,
            started_at: None,
            last_error: None,
            exit_code: None,
            group: None,
            last_polled_event: None,
            sandbox_level: None,
            sandbox_backend: None,
            transcript_path: None,
            enforced: None,
            icon: icon.to_string(),
        }
    }

    #[test]
    fn suggest_name_from_basename_no_existing() {
        assert_eq!(
            suggest_agent_name("/home/user/myProj", &[], 5, "claude"),
            "myProj-1"
        );
    }

    #[test]
    fn suggest_name_increments_past_existing() {
        let agents = [agent_with("myProj-1", "")];
        assert_eq!(
            suggest_agent_name("/home/user/myProj", &agents, 5, "claude"),
            "myProj-2"
        );
    }

    #[test]
    fn suggest_name_uses_max_existing_not_count() {
        // Gaps must not lower the suggestion below the highest existing index.
        let agents = [agent_with("myProj-1", ""), agent_with("myProj-4", "")];
        assert_eq!(
            suggest_agent_name("/home/user/myProj", &agents, 0, "claude"),
            "myProj-5"
        );
    }

    #[test]
    fn suggest_name_strips_tilde_and_trailing_slash() {
        assert_eq!(suggest_agent_name("~/src/lince/", &[], 0, "claude"), "lince-1");
    }

    #[test]
    fn suggest_name_falls_back_on_dot_or_empty() {
        assert_eq!(suggest_agent_name("/tmp/.", &[], 2, "claude"), "claude-3");
        assert_eq!(suggest_agent_name("", &[], 2, "codex"), "codex-3");
    }

    #[test]
    fn pick_slot_returns_first_free() {
        let pool: Vec<String> = ["A", "B", "C"].iter().map(|s| s.to_string()).collect();
        let agents = [agent_with("a", "A")];
        // Slot 0 ("A") is taken → first free is slot 1 ("B").
        assert_eq!(pick_instance_slot(&pool, &agents, 1), Some(1));
    }

    #[test]
    fn pick_slot_wraps_when_pool_exhausted() {
        let pool: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let agents = [agent_with("a", "A"), agent_with("b", "B")];
        // All taken → wrap by next_id: 2 % 2 == 0 → slot 0.
        assert_eq!(pick_instance_slot(&pool, &agents, 2), Some(0));
    }

    #[test]
    fn pick_slot_empty_pool_yields_none() {
        assert_eq!(pick_instance_slot(&[], &[], 0), None);
    }
}
