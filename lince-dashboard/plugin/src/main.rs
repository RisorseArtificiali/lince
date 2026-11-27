mod agent;
mod config;
mod dashboard;
mod pane_manager;
mod recents;
mod sandbox_backend;
mod state_file;
mod types;
mod theme;
mod attention;
mod voice;
mod render_output;
mod messaging;
mod launch;

#[cfg(test)]
mod messaging_ui_tests {
    use super::*;

    #[test]
    fn mailbox_open_and_back_preserve_agent_focus() {
        let mut state = State::default();
        state.menu_open = true;
        state.focused_agent = Some("original".into());
        state.handle_key(KeyWithModifier::new(BareKey::Char('m')));
        assert!(state.messages_browser.open);
        assert_eq!(state.focused_agent.as_deref(), Some("original"));
        state.handle_key(KeyWithModifier::new(BareKey::Esc));
        assert!(!state.messages_browser.open);
        assert!(state.menu_open);
        assert_eq!(state.focused_agent.as_deref(), Some("original"));
    }

    #[test]
    fn closed_instance_navigation_does_not_target_a_replacement() {
        let mut state = State::default();
        state.focused_agent = Some("original".into());
        let mut data = messaging::Snapshot::default();
        data.instances.push(messaging::Instance { id: "old".into(), pane_ref: "42".into(), live: 0,
            ..messaging::Instance::default() });
        data.instances.push(messaging::Instance { id: "new".into(), pane_ref: "42".into(), live: 1,
            ..messaging::Instance::default() });
        state.messages = Some(data);
        state.apply_message_action(messaging::Action::Navigate("old".into()));
        assert_eq!(state.focused_agent.as_deref(), Some("original"));
        assert!(state.messages_browser.error.as_ref().is_some_and(|e| e.contains("closed")));
    }
}

use crate::types::{SavedView, StatusBarMode};
use std::collections::BTreeMap;
use zellij_tile::prelude::*;

use crate::config::{DashboardConfig, DEFAULT_AGENT_TYPE};
use crate::sandbox_backend::DetectedBackends;

// Zellij caches grants by WASM URL, shared by all three roles. Request the
// same capabilities so a passive role cannot overwrite the controller grant.
const UI_PERMISSIONS: &[PermissionType] = &[
    PermissionType::RunCommands,
    PermissionType::ChangeApplicationState,
    PermissionType::ReadApplicationState,
    PermissionType::MessageAndLaunchOtherPlugins,
    PermissionType::OpenTerminalsOrPlugins,
    PermissionType::ReadCliPipes,
    PermissionType::WriteToStdin,
];

const PIPE_CLAUDE_STATUS: &str = "claude-status";
const PIPE_LINCE_STATUS: &str = "lince-status";
const PIPE_VOXCODE_TEXT: &str = "voxcode-text";
const PIPE_FOCUS_AGENT: &str = "focus-agent";
const PIPE_CYCLE_AGENT: &str = "cycle-agent";
const PIPE_KILL_FOCUSED_AGENT: &str = "kill-focused-agent";
const PIPE_RENAME_FOCUSED_AGENT: &str = "rename-focused-agent";
const CMD_GET_CWD: &str = "get_cwd";
const CMD_LOAD_CONFIG: &str = "load_config";
// Resolve from the same Zellij host context that will open the command. WASI's
// environment is not the host's; use NUL to separate HOME from cwd.
fn detect_launch_context() {
    config::run_typed_command(&["sh", "-c", "printf '%s\\0' \"$HOME\"; pwd"], CMD_GET_CWD);
}

use crate::types::{
    AgentInfo, AgentStatus, NamePromptState, ProjectDirMode, RelayPhase, RelayState,
    SavedAgentInfo, SessionDefaults, StatusMessage, WizardState, WizardStep,
};

struct State {
    messages: Option<messaging::Snapshot>,
    messages_pending: bool,
    messages_error: Option<String>,
    messages_browser: messaging::Browser,
    voice: voice::Voice,
    own_id: u32,
    passive_bar: bool,
    attention_tick: u8,
    passive_dialog: bool,
    dialog_id: Option<u32>,
    dialog_size: (usize, usize),
    dialog_frame: Option<String>,
    dialog_dirty: bool,
    dialog_open: bool,
    dialog_compact: bool,
    managed_ui: bool,
    sidebar_visible: bool,
    statusbar_mode: StatusBarMode,
    chrome_restoring: bool,
    restored_viewport: Option<pane_manager::Viewport>,
    pending_view: Option<SavedView>,
    hidden_poll_pending: bool,
    ui_generation: u64,
    pending_focus_agent: Option<String>,
    sidebar_initialized: bool,
    sidebar_aux: Vec<PaneId>,
    sidebar_restore_focus: Option<PaneId>,
    pending_agent_geometry: Option<u32>,
    viewport_id: Option<u32>,
    menu_open: bool,
    wizard_quick_start: bool,
    compact_default: bool,
    layout_override: Option<config::AgentLayout>,
    controller_id: Option<u32>,
    bar_ids: Vec<u32>,
    snapshot: attention::Snapshot,
    last_snapshot: Option<attention::Snapshot>,
    inherited_style: Option<Style>,
    config: DashboardConfig,
    config_error: Option<String>,
    config_path: Option<String>,
    config_mtime: u64,
    agents: Vec<AgentInfo>,
    manual_agent_order: bool,
    restore_order: Vec<String>,
    selected_index: usize,
    focused_agent: Option<String>,
    show_detail: bool,
    info_scroll: usize,
    show_help: bool,
    status_message: Option<String>,
    next_agent_id: u32,
    launches: BTreeMap<String, launch::Attempt>,
    cancelled_launches_without_pane: BTreeMap<String, Option<u32>>,
    cancelled_saved_restore: bool,
    launch_poll_armed: bool,
    restore_failures: Vec<(bool, String)>,
    launch_notice_order: u64,
    interactive_notice_order: u64,
    rerun_failure: Option<(u64, String)>,
    launch_rejection: Option<String>,
    wizard: Option<WizardState>,
    name_prompt: Option<NamePromptState>,
    /// When set, the name_prompt acts as a rename prompt for this agent id.
    rename_target: Option<String>,
    /// Active relay state machine (None = idle). LINCE-87/88/89 relay feature.
    relay_state: Option<RelayState>,
    launch_dir: Option<String>,
    host_home: Option<String>,
    /// Buffered saved state awaiting agent type defaults before restore.
    /// Set when load_state completes before load_agent_defaults.
    pending_restore: Option<Vec<SavedAgentInfo>>,
    loading_saved_state: bool,
    /// Whether agent type defaults have been loaded at least once.
    agent_types_loaded: bool,
    /// Detected sandbox backends (populated async after permissions granted).
    detected_backends: Option<DetectedBackends>,
    /// Whether the init sequence (CWD detection + backend detection) has been kicked off.
    /// Zellij >= 0.44 may auto-grant permissions without emitting PermissionRequestResult.
    init_kicked: bool,
    /// Number of CWD retry attempts via Timer fallback.
    cwd_retries: u8,
    /// Stop retrying CWD after max attempts.
    cwd_retry_exhausted: bool,
    /// Per-project `N` quick-spawn defaults captured via wizard `!` (gh#62).
    /// When `Some`, the `N` shortcut spawns with these values instead of
    /// resolving from `[dashboard].default_*` config fields.
    session_defaults: Option<SessionDefaults>,
    /// Global most-recently-used project dirs, loaded from
    /// `~/.config/lince-dashboard/recents.json` and offered by the wizard's
    /// Project dir picker (#127).
    recent_project_dirs: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            messages: None,
            messages_pending: false,
            messages_error: None,
            messages_browser: messaging::Browser::default(),
            voice: voice::Voice::default(),
            own_id: 0,
            passive_bar: false,
            attention_tick: 0,
            passive_dialog: false,
            dialog_id: None,
            dialog_size: (24, 80),
            dialog_frame: None,
            dialog_dirty: true,
            dialog_open: false,
            dialog_compact: false,
            managed_ui: false,
            sidebar_visible: true,
            statusbar_mode: StatusBarMode::Full,
            chrome_restoring: false,
            restored_viewport: None,
            pending_view: None,
            hidden_poll_pending: false,
            ui_generation: 0,
            pending_focus_agent: None,
            sidebar_initialized: false,
            sidebar_aux: Vec::new(),
            sidebar_restore_focus: None,
            pending_agent_geometry: None,
            viewport_id: None,
            menu_open: false,
            wizard_quick_start: false,
            compact_default: false,
            layout_override: None,
            controller_id: None,
            bar_ids: Vec::new(),
            snapshot: attention::Snapshot::default(),
            last_snapshot: None,
            inherited_style: None,
            config: DashboardConfig::default(),
            config_error: None,
            config_path: None,
            config_mtime: 0,
            agents: Vec::new(),
            manual_agent_order: false,
            restore_order: Vec::new(),
            selected_index: 0,
            focused_agent: None,
            show_detail: false,
            info_scroll: 0,
            show_help: false,
            status_message: None,
            next_agent_id: 0,
            launches: BTreeMap::new(),
            cancelled_launches_without_pane: BTreeMap::new(),
            cancelled_saved_restore: false,
            launch_poll_armed: false,
            restore_failures: Vec::new(),
            launch_notice_order: 0,
            interactive_notice_order: 0,
            rerun_failure: None,
            launch_rejection: None,
            wizard: None,
            name_prompt: None,
            rename_target: None,
            relay_state: None,
            launch_dir: None,
            host_home: None,
            pending_restore: None,
            loading_saved_state: false,
            agent_types_loaded: false,
            detected_backends: None,
            init_kicked: false,
            cwd_retries: 0,
            cwd_retry_exhausted: false,
            session_defaults: None,
            recent_project_dirs: Vec::new(),
        }
    }
}

/// Wrap-around list navigation helper.
fn wrap_next(current: usize, len: usize) -> usize {
    if len == 0 { 0 } else { (current + 1) % len }
}

fn wrap_prev(current: usize, len: usize) -> usize {
    if len == 0 { 0 } else if current == 0 { len - 1 } else { current - 1 }
}

impl State {
    /// Resolve the effective default agent type.
    ///
    /// Precedence (gh#62):
    /// 1. User-configured `[dashboard].default_agent_type`, if it names a
    ///    registered agent type.
    /// 2. `DEFAULT_AGENT_TYPE` ("claude") if registered.
    /// 3. First registered type whose base name matches `DEFAULT_AGENT_TYPE`
    ///    (e.g. `claude-unsandboxed`).
    /// 4. First available type (sorted), as a last-resort fallback.
    fn effective_default_agent_type(&self) -> &str {
        if let Some(configured) = self.config.default_agent_type.as_deref() {
            if self.config.agent_types.contains_key(configured) {
                return configured;
            }
        }
        if self.config.agent_types.contains_key(DEFAULT_AGENT_TYPE) {
            return DEFAULT_AGENT_TYPE;
        }
        // Find first type whose base name matches the default (e.g. "claude-nono" matches "claude")
        let mut keys: Vec<&String> = self.config.agent_types.keys().collect();
        keys.sort();
        for k in &keys {
            if agent::agent_type_base_name(k) == agent::agent_type_base_name(DEFAULT_AGENT_TYPE) {
                return k.as_str();
            }
        }
        // Last resort: first available type
        keys.first().map(|k| k.as_str()).unwrap_or(DEFAULT_AGENT_TYPE)
    }
}

register_plugin!(State);

impl ZellijPlugin for State {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.own_id = get_plugin_ids().plugin_id;
        self.passive_bar = configuration.get("role").map(String::as_str) == Some("statusline");
        self.compact_default = configuration.get("compact").map(String::as_str) == Some("true");
        self.config.compact = self.compact_default;
        if configuration.get("keybinding_style").map(String::as_str) == Some("ctrl") {
            self.config.keybinding_style = config::KeybindingStyle::Ctrl;
        }
        self.layout_override = match configuration.get("agent_layout").map(String::as_str) {
            Some("tiled") => Some(config::AgentLayout::Tiled),
            Some("floating") => Some(config::AgentLayout::Floating),
            _ => None,
        };
        if let Some(layout) = &self.layout_override { self.config.agent_layout = layout.clone(); }
        self.config.agent_borderless = configuration.get("agent_borderless").map(String::as_str) == Some("true");
        self.managed_ui = configuration.get("presentation").map(String::as_str) == Some("managed");
        self.sidebar_visible = configuration.get("sidebar_visible").map(String::as_str) != Some("false");
        self.passive_dialog = configuration.get("role").map(String::as_str) == Some("dialog");
        if self.passive_bar || self.passive_dialog {
            subscribe(&[EventType::CustomMessage, EventType::PaneUpdate, EventType::ModeUpdate, EventType::Key,
                EventType::PermissionRequestResult, EventType::Timer]);
            request_permission(UI_PERMISSIONS);
            set_timeout(1.0);
            return;
        }
        if let Some(raw_path) = configuration.get("config_path") {
            let path = config::expand_tilde(raw_path);
            self.config_path = Some(path);
            // Config will be loaded async via run_command after permissions are granted.
            // Direct std::fs calls fail in WASI sandbox.
        }
        subscribe(&[
            EventType::CustomMessage,
            EventType::Key,
            EventType::Timer,
            EventType::PaneUpdate,
            EventType::ModeUpdate,
            EventType::RunCommandResult,
            EventType::CommandPaneOpened,
            EventType::CommandPaneExited,
            EventType::CommandPaneReRun,
            EventType::PaneClosed,
            EventType::PermissionRequestResult,
        ]);
        request_permission(UI_PERMISSIONS);

        // Eagerly try to init right away — Zellij >= 0.44 auto-grants
        // permissions for local file plugins, so run_command may already work.
        detect_launch_context();
        sandbox_backend::detect_backend_async();
        // Load the global recents list for the wizard's Project dir picker.
        // Independent of launch_dir — the file lives under ~/.config.
        recents::load_recents_async();
        // Load config async (std::fs fails in WASI sandbox)
        if let Some(ref path) = self.config_path {
            let script = format!("cat {} 2>/dev/null", config::shell_path_expr(path));
            config::run_typed_command(&["sh", "-c", &script], CMD_LOAD_CONFIG);
        }
        self.init_kicked = true;

        // Always start timer: serves both file-polling and config hot-reload
        set_timeout(5.0);
    }

    fn update(&mut self, event: Event) -> bool {
        if matches!(&event, Event::CustomMessage(name, _) if name == "lince-ui-flush") {
            self.publish_ui(false);
            self.sync_dialog();
            return false;
        }
        if self.passive_bar || self.passive_dialog { return self.update_bar(event); }
        let changed = (|| {
        match event {
            Event::PermissionRequestResult(PermissionStatus::Granted) => {
                let _ = std::fs::OpenOptions::new()
                    .create(true).append(true).open("/tmp/lince-debug.log")
                    .and_then(|mut f| { use std::io::Write; f.write_all(b"PermissionRequestResult: GRANTED\n") });
                // Now that we have permissions, detect CWD via `pwd`.
                detect_launch_context();
                // Detect available sandbox backends (agent-sandbox, nono).
                sandbox_backend::detect_backend_async();
                self.init_kicked = true;
                true
            }
            Event::ModeUpdate(info) => {
                self.inherited_style = Some(info.style);
                true
            }
            Event::Key(key) => self.handle_key(key),
            Event::PaneUpdate(manifest) => {
                self.voice.tab = manifest.panes.iter().find(|(_, panes)| panes.iter().any(|p| p.is_plugin && p.id == self.own_id)).map(|(tab, _)| *tab);
                let restoring_chrome = self.chrome_restoring || self.sidebar_restore_focus.is_some();
                if let Some(panes) = manifest.panes.values().find(|ps| ps.iter().any(|p| p.is_plugin && p.id == self.own_id)) {
                    self.dialog_id = panes.iter().find(|p| p.is_plugin && p.title == "lince-dialog").map(|p| p.id);
                    self.viewport_id = panes.iter().find(|p| !p.is_plugin && p.title == "lince-viewport").map(|p| p.id);
                    self.sidebar_aux = panes.iter().filter(|p| p.title == "lince-sidebar-aux")
                        .map(|p| if p.is_plugin { PaneId::Plugin(p.id) } else { PaneId::Terminal(p.id) }).collect();
                    if self.managed_ui && !self.sidebar_initialized && self.dialog_id.is_some() && self.viewport_id.is_some() {
                        self.sidebar_initialized = true;
                        if !self.sidebar_visible { self.set_sidebar_visible(false); }
                    }
                }
                let bars: Vec<u32> = manifest.panes.values().flatten()
                    .filter(|p| p.is_plugin && p.title == "lince-attention"
                        && attention::controller_for(&manifest, p.id) == Some(self.own_id))
                    .map(|p| p.id).collect();
                if bars != self.bar_ids { self.bar_ids = bars; self.last_snapshot = None; }
                self.restore_saved_view();
                let viewport = pane_manager::find_viewport(&manifest, self.own_id);
                if self.config.viewport != viewport {
                    self.config.viewport = viewport;
                    self.pending_agent_geometry = self.focused_agent.as_ref()
                        .and_then(|id| self.agents.iter().find(|a| &a.id == id))
                        .and_then(|a| a.pane_id);
                }
                if self.pending_agent_geometry.is_some() { self.refresh_agent_geometry(); }
                if let Some(rect) = viewport {
                    let panes: Vec<_> = manifest.panes.values().flatten().collect();
                    let base_ready = panes.iter().any(|p| p.is_plugin && p.id == self.own_id
                        && !p.is_suppressed && p.pane_y == rect.y && p.pane_x + p.pane_columns == rect.x)
                        && panes.iter().any(|p| p.is_plugin && self.bar_ids.contains(&p.id)
                            && !p.is_suppressed && p.pane_rows == 2 && p.pane_y == rect.y + rect.height);
                    if self.chrome_restoring && base_ready {
                        self.chrome_restoring = false;
                        self.restored_viewport = Some(rect);
                        if !self.statusbar_mode.visible() {
                            for &id in &self.bar_ids { hide_pane_with_id(PaneId::Plugin(id)); }
                        }
                        if !self.sidebar_visible {
                            for &id in &self.sidebar_aux { hide_pane_with_id(id); }
                            hide_self();
                        }
                        set_selectable(true);
                    }
                    if !self.chrome_restoring {
                        if let Some(mut target) = self.restored_viewport {
                            if !self.sidebar_visible { target.width += target.x; target.x = 0; }
                            if !self.statusbar_mode.visible() { target.height += 2; }
                            if target == rect {
                                match self.sidebar_restore_focus.take() {
                                    Some(PaneId::Terminal(id)) => focus_terminal_pane(id, true, true),
                                    Some(PaneId::Plugin(id)) => focus_plugin_pane(id, true, false),
                                    None => {},
                                }
                            }
                        }
                    }
                }
                let mut changed = agent::reconcile_panes(&mut self.agents, &manifest);
                if let Some(index) = self.pending_focus_agent.as_ref().and_then(|id|
                    self.agents.iter().position(|a| &a.id == id && a.pane_id.is_some())) {
                    self.pending_focus_agent = None;
                    self.selected_index = index;
                    self.focus_selected();
                    changed = true;
                }
                // Mouse/native Zellij focus changes must update sandbox identity too.
                if let Some((id, pid)) = manifest.panes.values().flatten()
                    .filter(|_| !restoring_chrome && !changed && self.pending_agent_geometry.is_none())
                    .filter(|p| !p.is_plugin && p.is_floating && p.is_focused && !p.is_suppressed)
                    .find_map(|p| self.agents.iter().find(|a| a.pane_id == Some(p.id)).map(|a| (a.id.clone(), p.id))) {
                    if self.focused_agent.as_ref() != Some(&id)
                        && get_focused_pane_info().map_or(false, |(_, live)| live == PaneId::Terminal(pid)) {
                        self.focused_agent = Some(id);
                        changed = true;
                    }
                }
                if changed {
                    self.sort_agents_by_dir();
                }
                changed
            }
            Event::CommandPaneOpened(pane, context) => {
                let Some(token) = context.get(launch::TOKEN) else { return false };
                if let Some(id) = self.cancelled_launches_without_pane.get_mut(token) {
                    *id = Some(pane);
                    // Opened can precede the screen adding the pane. Close
                    // it as soon as it appears, without resuming the token.
                    self.close_late_cancelled_panes();
                    return false;
                }
                if !self.launches.get_mut(token).is_some_and(|a| a.bind(pane)) { return false; }
                self.advance_launch(token)
            }
            Event::CommandPaneExited(pane, code, context) => {
                let Some(token) = context.get(launch::TOKEN) else { return false };
                let Some(attempt) = self.launches.get_mut(token) else { return false };
                if !attempt.bind(pane) { return false; }
                match attempt.pane_exit(code) {
                    launch::PaneExit::Recorded => self.advance_launch(token),
                    launch::PaneExit::Retire { rerun, before_rerun_event } => {
                        if before_rerun_event {
                            self.launch_notice_order += 1;
                            attempt.notice_order = self.launch_notice_order;
                        }
                        self.retire_launch(token,
                            "host launch state unavailable; check receipt permissions and start a new launch", None, rerun)
                    }
                }
            }
            Event::CommandPaneReRun(pane, context) => {
                let Some(token) = context.get(launch::TOKEN) else { return false };
                if !self.begin_launch_rerun(token, pane) { return false; }
                self.advance_launch(token);
                true
            }
            Event::PaneClosed(PaneId::Terminal(pane)) => {
                self.cancelled_launches_without_pane.retain(|_, id| *id != Some(pane));
                let token = self.launches.iter().find(|(_, a)| a.pane == Some(pane)).map(|(t, _)| t.clone());
                let Some(token) = token else { return false };
                let attempt = self.launches.get_mut(&token).unwrap();
                if attempt.deadline.is_none() {
                    self.launches.remove(&token);
                } else {
                    attempt.closed = true;
                    attempt.exit(None);
                    self.advance_launch(&token);
                }
                false
            }
            Event::Timer(elapsed) if elapsed < 0.6 => {
                self.voice.poll_armed = false;
                if !self.voice.pending { self.voice_request(serde_json::json!({"action": "status"})); }
                false
            }
            Event::Timer(elapsed) if elapsed < 2.0 => {
                self.launch_poll_armed = false;
                self.advance_launches()
            }
            Event::Timer(_elapsed) => {
                self.apply_message_action(self.messages_browser.refresh_visible());
                if !self.messages_pending {
                    self.messages_pending = true;
                    messaging::poll(&self.agents);
                }
                if self.voice.snapshot.installed && self.config.voxcode_enabled && !self.voice.pending {
                    self.voice_request(serde_json::json!({"action": "status"}));
                }
                self.poll_hidden_panes();
                let mut needs_render = self.advance_launches();

                // Fallback: if PermissionRequestResult never fired (Zellij >= 0.44
                // auto-grants local plugins without emitting the event), retry init.
                if !self.init_kicked {
                    self.init_kicked = true;
                    detect_launch_context();
                    sandbox_backend::detect_backend_async();
                } else if self.launch_dir.is_none() && !self.cwd_retry_exhausted {
                    // CWD command was sent but no result yet — retry a few times
                    self.cwd_retries += 1;
                    if self.cwd_retries <= 3 {
                        detect_launch_context();
                    } else {
                        self.cwd_retry_exhausted = true;
                    }
                }

                // Config hot-reload: re-read via async run_command (std::fs unavailable in WASI).
                // Only re-load if we haven't loaded yet (config_mtime == 0).
                // Full hot-reload on every timer tick would be wasteful.
                if self.config_mtime == 0 {
                    if let Some(ref path) = self.config_path {
                        let script = format!("cat {} 2>/dev/null", config::shell_path_expr(path));
                        config::run_typed_command(&["sh", "-c", &script], CMD_LOAD_CONFIG);
                    }
                }

                // Status polling: kick off an async `cat` of the .state files.
                // `std::fs` can't reach the host filesystem from the WASI plugin
                // sandbox, so the read goes through a host shell command; results
                // land in the CMD_POLL_STATUS handler.
                //
                // Polling runs UNCONDITIONALLY, not just for `status_method =
                // "file"`. The hooks always write `.state` files to a host-shared
                // dir (/tmp/lince-dashboard), so polling is the one status channel
                // that reliably works. The `zellij pipe` fast-path runs from
                // *inside* the agent sandbox (bwrap) and can't reach Zellij's IPC
                // socket — the socket dir isn't bind-mounted, only /tmp is — so on
                // a sandboxed agent the pipe is silently dropped and the Status
                // column would otherwise stay "-" forever. The pipe still updates
                // status instantly when it does work (unsandboxed agents); polling
                // reconciles everything else within the timer period.
                config::poll_status_files_async(&self.config.status_file_dir);

                // Clear transient status messages after timeout
                if self.status_message.is_some() {
                    self.status_message = None;
                    needs_render = true;
                }

                set_timeout(5.0); // re-arm for config reload + polling
                needs_render
            }
            Event::RunCommandResult(exit_code, stdout, stderr, context) => {
                let cmd_type = context.get(config::CMD_TYPE_KEY).map(|s| s.as_str());
                match cmd_type {
                    Some(launch::READ) => self.receive_launch_result(&context, exit_code, &stdout),
                    Some(messaging::BROWSER_COMMAND) => {
                        let revision = context.get("revision").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                        let operation = context.get("operation").map(String::as_str).unwrap_or("");
                        let action = self.messages_browser.response(revision, operation, exit_code == Some(0), &stdout);
                        self.apply_message_action(action);
                        return true;
                    }
                    Some(messaging::SNAPSHOT_COMMAND) => {
                        self.messages_pending = false;
                        match serde_json::from_slice::<messaging::Snapshot>(&stdout) {
                            Ok(snapshot) if exit_code == Some(0) => {
                                self.messages = Some(snapshot);
                                self.messages_error = None;
                            }
                            _ => { self.messages_error = Some("Communication unavailable".into()); }
                        }
                        return true;
                    }
                    Some("voice") => {
                        return self.voice_response(exit_code, &stdout, &stderr);
                    }
                    Some("voice_quit") => { quit_zellij(); return false; }
                    Some("poll_hidden_panes") => {
                        self.hidden_poll_pending = false;
                        if !self.sidebar_visible && !self.statusbar_mode.visible() && exit_code == Some(0)
                            && context.get("generation").and_then(|v| v.parse::<u64>().ok()) == Some(self.ui_generation) {
                            if let Ok(items) = serde_json::from_slice::<Vec<serde_json::Value>>(&stdout) {
                                let mut manifest = PaneManifest::default();
                                for item in items {
                                    let tab = item.get("tab_position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                    if let Ok(pane) = serde_json::from_value::<PaneInfo>(item) {
                                        manifest.panes.entry(tab).or_default().push(pane);
                                    }
                                }
                                if !manifest.panes.is_empty() {
                                    // Retry only the current agent: pane commands and layout
                                    // bounds can settle after the previous update was consumed.
                                    self.pending_agent_geometry = self.focused_agent.as_ref()
                                        .and_then(|id| self.agents.iter().find(|a| &a.id == id))
                                        .and_then(|a| a.pane_id);
                                    return self.update(Event::PaneUpdate(manifest));
                                }
                            }
                        }
                        false
                    }
                    Some(CMD_LOAD_CONFIG) => {
                        if exit_code == Some(0) && !stdout.is_empty() {
                            let content = String::from_utf8_lossy(&stdout);
                            let (cfg, err) = DashboardConfig::parse_toml_for_view(&content, self.compact_default);
                            // Preserve async-loaded fields that config.toml doesn't contain.
                            let prev_agent_types = std::mem::take(&mut self.config.agent_types);
                            let prev_providers = std::mem::take(&mut self.config.providers_by_agent);
                            let prev_details = std::mem::take(&mut self.config.provider_details_by_agent);
                            let viewport = self.config.viewport;
                            let agent_borderless = self.config.agent_borderless;
                            self.config = cfg;
                            if !self.config.voxcode_enabled && self.voice.snapshot.active() {
                                self.voice_request(serde_json::json!({"action": "stop"}));
                            }
                            self.config.viewport = viewport;
                            self.config.agent_borderless = agent_borderless;
                            if let Some(layout) = &self.layout_override { self.config.agent_layout = layout.clone(); }
                            self.config_error = err;
                            if self.config.agent_types.is_empty() {
                                self.config.agent_types = prev_agent_types;
                            }
                            if self.config.providers_by_agent.is_empty() {
                                self.config.providers_by_agent = prev_providers;
                            }
                            if self.config.provider_details_by_agent.is_empty() {
                                self.config.provider_details_by_agent = prev_details;
                            }
                        }
                        // Mark as loaded so timer doesn't retry
                        self.config_mtime = 1;
                        true
                    }
                    Some(CMD_GET_CWD) if exit_code == Some(0) && self.launch_dir.is_none() => {
                        // Eager initialization and the permission callback can both
                        // return CWD. Restore agents and start voice discovery once.
                        self.voice_request(serde_json::json!({"action": "status"}));
                        if let Some((home, dir)) = std::str::from_utf8(&stdout).ok()
                            .and_then(|output| output.strip_suffix('\n')?.split_once('\0'))
                            .filter(|(_, dir)| std::path::Path::new(dir).is_absolute())
                        {
                            self.host_home = std::path::Path::new(home).is_absolute().then(|| home.into());
                            // Kick off the single async resolution call (#202):
                            // agent types + providers + sandbox levels all come
                            // from `lince-config resolve --json`.
                            config::resolve_config_async(Some(dir));
                            // Kick off async load of saved state.
                            self.loading_saved_state = true;
                            state_file::load_state_async(dir);
                            self.launch_dir = Some(dir.into());
                        }
                        true
                    }
                    Some(state_file::CMD_LOAD_STATE) => {
                        self.loading_saved_state = false;
                        if exit_code == Some(0) && !stdout.is_empty() {
                            match state_file::parse_loaded_state(&stdout) {
                                Ok(saved) => {
                                    self.manual_agent_order = saved.manual_agent_order;
                                    self.next_agent_id = self.next_agent_id.max(saved.next_agent_id);
                                    self.session_defaults = saved.session_defaults;
                                    self.pending_view = saved.view;
                                    self.restore_saved_view();
                                    if self.agent_types_loaded {
                                        // Agent types already available — restore immediately.
                                        self.restore_agents(saved.agents);
                                    } else {
                                        // Agent types not loaded yet — buffer for later.
                                        self.pending_restore = Some(saved.agents);
                                    }
                                }
                                Err(e) => {
                                    self.status_message = Some(format!("Restore: {}", e));
                                    set_timeout(5.0);
                                }
                            }
                        }
                        // exit_code != 0 means file not found — normal, ignore.
                        true
                    }
                    Some(state_file::CMD_SAVE_STATE) => {
                        if exit_code == Some(0) {
                            self.voice_quit();
                        } else {
                            let err = String::from_utf8_lossy(&stderr);
                            self.status_message = Some(format!("Save failed: {}", err.trim()));
                            set_timeout(5.0);
                        }
                        true
                    }
                    Some(state_file::CMD_DELETE_STATE) => {
                        // Nothing to do, just acknowledge.
                        false
                    }
                    Some(config::CMD_RESOLVE_CONFIG) => {
                        // Single resolution point (#202): agent types, providers,
                        // and custom sandbox levels all arrive in one JSON payload
                        // from `lince-config resolve --json`.
                        let mut applied = false;
                        if exit_code == Some(0) && !stdout.is_empty() {
                            let content = String::from_utf8_lossy(&stdout);
                            match config::apply_resolved_view(&mut self.config, &content) {
                                Ok(warnings) => {
                                    applied = true;
                                    if let Some(w) = warnings.first() {
                                        self.config_error =
                                            Some(format!("config: {}", w));
                                    }
                                }
                                Err(e) => {
                                    self.config_error = Some(format!(
                                        "lince-config resolve: {} — using built-in defaults",
                                        e
                                    ));
                                }
                            }
                        } else {
                            let err = String::from_utf8_lossy(&stderr);
                            self.config_error = Some(format!(
                                "lince-config resolve failed ({}) — using built-in defaults. \
                                 Install it: lince-config/install.sh",
                                err.trim().lines().last().unwrap_or("not found")
                            ));
                        }
                        if !applied && self.config.agent_types.is_empty() {
                            // Last-resort fallback (#198 precedent): compiled-in
                            // shipped defaults keep the dashboard usable.
                            self.config.agent_types = config::embedded_agent_types().clone();
                        }
                        self.agent_types_loaded = true;
                        // Flush any buffered restore that was waiting for agent types.
                        if let Some(saved_agents) = self.pending_restore.take() {
                            self.restore_agents(saved_agents);
                        }
                        // Refresh the wizard's level list ONLY if the user hasn't
                        // moved past SandboxLevel yet — otherwise we'd risk
                        // clobbering an already-confirmed choice if resolution
                        // shifted the list (e.g., profile file removed mid-wizard).
                        if applied {
                            if let Some(ref mut wizard) = self.wizard {
                                let on_or_before_level = matches!(
                                    wizard.step,
                                    WizardStep::AgentType
                                        | WizardStep::SandboxBackend
                                        | WizardStep::SandboxLevel
                                );
                                if on_or_before_level {
                                    let base = wizard.selected_base_agent().to_string();
                                    let backend = wizard.selected_sandbox_backend();
                                    let preserved = wizard.selected_sandbox_level().map(|s| s.to_string());
                                    wizard.available_sandbox_levels = self.config
                                        .supported_sandbox_levels(&base, backend.as_ref());
                                    wizard.sandbox_level_index = preserved
                                        .as_deref()
                                        .and_then(|p| wizard.available_sandbox_levels.iter().position(|l| l == p))
                                        .unwrap_or(0);
                                }
                            }
                        }
                        true
                    }
                    Some(sandbox_backend::CMD_DETECT_BACKEND) => {
                        if exit_code == Some(0) {
                            let detected = DetectedBackends::from_stdout(&stdout);
                            self.detected_backends = Some(detected);
                            // If a wizard is open, its `available_sandbox_backends` was
                            // computed against `None` detection (TOML-pin fallback) — refresh
                            // it now that we know what's actually installed. Re-clamp the
                            // selected index to keep it valid if the list shape changed.
                            if let Some(ref mut wizard) = self.wizard {
                                let base = wizard.selected_base_agent().to_string();
                                wizard.available_sandbox_backends = self.config
                                    .available_backends_for_base(&base, self.detected_backends.as_ref());
                                if wizard.sandbox_backend_index >= wizard.available_sandbox_backends.len() {
                                    wizard.sandbox_backend_index = self.config
                                        .default_backend_index_for_base(&base, &wizard.available_sandbox_backends);
                                }
                            }
                        }
                        true
                    }
                    Some(config::CMD_PATH_COMPLETE) => {
                        // #125: capture the launch dir before borrowing the
                        // wizard, to absolutize relative completer matches below.
                        let launch_dir = self.launch_dir.clone();
                        if let Some(ref mut wizard) = self.wizard {
                            // Discard stale results if the input changed since the request.
                            let expected = context.get("prefix").map(|s| s.as_str());
                            if expected.is_some() && expected != Some(&wizard.project_dir) {
                                return true; // stale — ignore
                            }

                            let output = String::from_utf8_lossy(&stdout);
                            let mut matches: Vec<String> = output
                                .lines()
                                .filter(|l| !l.is_empty())
                                // Normalize the trailing-slash inconsistency
                                // between the legacy glob path completer (which
                                // returns `path/`) and the multi-root `find`
                                // (which returns `path`). Otherwise two agents
                                // pointed at the same project but spawned from
                                // different code paths end up in distinct
                                // swimlanes — see also `sort_agents_by_dir`.
                                .map(|l| l.trim_end_matches('/').to_string())
                                // #125: resolve relative legacy-glob matches
                                // against the launch dir before collapsing, so
                                // every candidate is absolute and passes the
                                // ProjectDir absolute-path check. Runs before
                                // `collapse_tilde`, so a plain `/` test suffices
                                // — the raw completer output never contains `~`.
                                .map(|l| config::absolutize_under(launch_dir.as_deref(), &l))
                                .map(|l| config::collapse_tilde(&l))
                                .collect();
                            matches.sort();
                            matches.dedup();

                            if matches.len() == 1 {
                                // Single match: auto-fill directly.
                                wizard.project_dir = matches.remove(0);
                                wizard.clear_completions();
                            } else if matches.len() > 1 {
                                // Fill common prefix and show candidates.
                                let prefix = config::common_prefix(&matches);
                                if prefix.len() > wizard.project_dir.len() {
                                    wizard.project_dir = prefix;
                                }
                                wizard.completions = matches;
                                wizard.completion_index = None;
                            }
                            // If no matches, leave state unchanged.
                        }
                        true
                    }
                    Some(config::CMD_POLL_STATUS) if exit_code == Some(0) => {
                        // Output: one `<basename>\t<event>` line per .state file.
                        // The claude hook writes `claude-{id}.state` (basename
                        // `claude-{id}`); the agent wrapper writes `{id}.state`
                        // (basename `{id}`). Match both per agent.
                        let output = String::from_utf8_lossy(&stdout);
                        let mut file_events: std::collections::HashMap<&str, &str> =
                            std::collections::HashMap::new();
                        // Effective-policy records (#221): `POLICY\t<id>\t<json>`.
                        let mut policy_records: std::collections::HashMap<&str, &str> =
                            std::collections::HashMap::new();
                        for line in output.lines() {
                            if let Some(rest) = line.strip_prefix("POLICY\t") {
                                if let Some((id, json)) = rest.split_once('\t') {
                                    if !json.trim().is_empty() {
                                        policy_records.insert(id, json);
                                    }
                                }
                                continue;
                            }
                            if let Some((name, event)) = line.split_once('\t') {
                                let event = event.trim();
                                if !event.is_empty() {
                                    file_events.insert(name, event);
                                }
                            }
                        }
                        let mut changed = false;
                        for agent in self.agents.iter_mut() {
                            if self.launches.values().any(|a| a.rerun_row && a.info.id == agent.id) { continue; }
                            if let Some(json) = policy_records.get(agent.id.as_str()) {
                                if let Ok(p) = serde_json::from_str::<types::EnforcedPolicy>(json) {
                                    if agent.enforced.as_ref() != Some(&p) {
                                        agent.enforced = Some(p);
                                        changed = true;
                                    }
                                }
                            }
                            let claude_key = format!("claude-{}", agent.id);
                            let event = file_events
                                .get(claude_key.as_str())
                                .or_else(|| file_events.get(agent.id.as_str()))
                                .copied();
                            if let Some(event) = event {
                                if agent.last_polled_event.as_deref() == Some(event) {
                                    continue;
                                }
                                agent.last_polled_event = Some(event.to_string());
                                let msg = StatusMessage {
                                    agent_id: agent.id.clone(),
                                    event: event.to_string(),
                                    timestamp: None,
                                    error: None,
                                    session_id: None,
                                    transcript_path: None,
                                };
                                let new_status = msg.to_agent_status(
                                    self.config.event_map_for(&agent.agent_type),
                                );
                                if agent.status != new_status {
                                    agent.status = new_status;
                                    changed = true;
                                }
                            }
                        }
                        changed
                    }
                    Some(cmd_type) if cmd_type == config::CMD_EXTRACT_TRANSCRIPT => {
                        // Only process if relay is still in Extracting phase
                        let Some(ref rs) = self.relay_state else { return false };
                        let RelayPhase::Extracting { source_agent_id, source_agent_name, message_count } = &rs.phase else { return false };

                        let output = String::from_utf8_lossy(&stdout);
                        let source_name = source_agent_name.clone();
                        let source_id = source_agent_id.clone();
                        let count = *message_count;
                        let src_idx = rs.source_index;

                        if exit_code != Some(0) || output.contains("[error]") || output.trim().is_empty() {
                            self.relay_state = None;
                            self.status_message = Some("Transcript extraction failed".to_string());
                            set_timeout(3.0);
                            return true;
                        }

                        self.relay_state = Some(RelayState {
                            phase: RelayPhase::DeliveryPending {
                                source_agent_name: source_name,
                                captured_text: output.trim_end().to_string(),
                                message_count: count,
                            },
                            source_index: src_idx,
                        });
                        self.status_message = Some(format!(
                            "Extracted {} messages from {}. Select target (f/Enter/1-9), Esc cancel",
                            count, source_id
                        ));
                        true
                    }
                    Some(recents::CMD_LOAD_RECENTS) => {
                        self.recent_project_dirs = recents::parse_loaded_recents(&stdout);
                        // No re-render needed: recents are only consumed when
                        // the wizard opens, which seeds from this field.
                        false
                    }
                    Some(recents::CMD_SAVE_RECENTS) => {
                        // Fire-and-forget persistence; nothing to do on ack.
                        false
                    }
                    _ => false,
                }
            }
            _ => false,
        }
        })();
        post_message_to_plugin(PluginMessage::new_to_plugin("lince-ui-flush", ""));
        changed
    }

    fn render(&mut self, rows: usize, cols: usize) {
        dashboard::set_attention_phase(self.attention_tick % 2 == 1);
        dashboard::set_attention_blink(self.config.attention_blink);
        if self.passive_bar {
            theme::set(&self.snapshot.theme, self.inherited_style);
            if rows > 0 { self.snapshot.render(rows, cols, self.attention_tick % 2 == 1); }
            return;
        }
        if self.passive_dialog {
            if self.dialog_size != (rows, cols) {
                self.dialog_size = (rows, cols);
                post_message_to_plugin(PluginMessage::new_to_plugin("lince-dialog-size", ""));
            }
            print!("{}", self.dialog_frame.as_deref().unwrap_or(""));
            return;
        }
        if self.dialog_id.is_some() && self.has_dialog() {
            theme::set(&self.config.theme, self.inherited_style);
            dashboard::render_dashboard(&self.agents, self.selected_index,
                self.focused_agent.as_deref(), None, rows, cols, self.footer_status(),
                None, None, &self.config.agent_types, &self.config.sandbox_colors, self.managed_ui || self.config.compact, self.info_scroll);
        } else {
            self.render_controller(rows, cols);
        }
    }

    fn pipe(&mut self, pipe_message: PipeMessage) -> bool {
        // CLI pipes are identified by their source ID, not their message name.
        if let PipeSource::Cli(id) = &pipe_message.source {
            unblock_cli_pipe_input(id);
            cli_pipe_output(id, "");
        }
        if self.passive_dialog {
            if pipe_message.name == "lince-dialog-frame" {
                if let (PipeSource::Plugin(id), Some(payload)) = (&pipe_message.source, &pipe_message.payload) {
                    if Some(*id) == self.controller_id {
                        if let Ok((frame, return_to)) = serde_json::from_str::<(Option<String>, Option<u32>)>(payload) {
                            let compact = frame.as_ref().map_or(false, |value| value.contains("LINCE — Rename agent"));
                            if frame.is_some() && (!self.dialog_open || compact != self.dialog_compact) {
                                show_self(true);
                                let mut coords = if compact {
                                    FloatingPaneCoordinates::default().with_x_percent(25)
                                        .with_y_percent(32).with_width_percent(50).with_height_percent(30)
                                } else {
                                    FloatingPaneCoordinates::default().with_x_percent(10)
                                        .with_y_percent(3).with_width_percent(80).with_height_percent(90)
                                };
                                coords.borderless = Some(true);
                                change_floating_panes_coordinates(vec![(PaneId::Plugin(self.own_id), coords)]);
                            }
                            if frame.is_none() && self.dialog_open {
                                hide_self();
                                if let Some(target) = return_to {
                                    if let Some(pane) = get_pane_info(PaneId::Terminal(target)).filter(|p| !p.is_suppressed && !p.exited) {
                                        if !pane.is_floating { let _ = hide_floating_panes(self.voice.tab); }
                                        focus_terminal_pane(target, false, false);
                                    }
                                }
                            }
                            self.dialog_open = frame.is_some();
                            self.dialog_compact = compact;
                            self.dialog_frame = frame;
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        if self.passive_bar {
            if pipe_message.name == attention::SNAPSHOT {
                if let (PipeSource::Plugin(id), Some(payload)) = (&pipe_message.source, &pipe_message.payload) {
                    if Some(*id) == self.controller_id {
                        if let Ok(snapshot) = serde_json::from_str(payload) {
                            self.snapshot = snapshot;
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        let changed = (|| {
        match pipe_message.name.as_str() {
            "lince-pane-manifest" => {
                if let PipeSource::Plugin(id) = pipe_message.source {
                    if self.bar_ids.contains(&id) && (self.sidebar_visible || self.statusbar_mode.visible()) {
                        if let Some(payload) = pipe_message.payload {
                            if let Ok(manifest) = serde_json::from_str::<PaneManifest>(&payload) {
                                return self.update(Event::PaneUpdate(manifest));
                            }
                        }
                    }
                }
                false
            }
            "lince-dialog-size" | "lince-dialog-key" => {
                if let PipeSource::Plugin(id) = pipe_message.source {
                    if Some(id) == self.dialog_id {
                        if let Some(payload) = pipe_message.payload {
                            if pipe_message.name == "lince-dialog-size" {
                                if let Ok((rows, cols)) = serde_json::from_str::<(usize, usize)>(&payload) {
                                    self.dialog_size = (rows.min(200), cols.min(400));
                                }
                            } else if let Ok(key) = serde_json::from_str::<KeyWithModifier>(&payload) {
                                return self.handle_key(key);
                            }
                        }
                    }
                }
                true
            }
            attention::REFRESH => { self.last_snapshot = None; self.dialog_dirty = true; false }
            "lince-voice-ptt" => {
                if !self.voice_current_tab() { return false; }
                if !self.config.voxcode_enabled { self.status_message = Some("VoxCode disabled: set dashboard.voxcode_enabled=true".into()); return true; }
                self.remember_voice_target();
                if !self.voice.snapshot.settings.configured { self.open_ui("voice"); }
                else { self.voice_request(serde_json::json!({"action": "ptt",
                    "target": self.voice.target,
                    "submit": pipe_message.payload.as_deref() == Some("submit")})); }
                true
            }
            "lince-voice-mute" => {
                if !self.voice_current_tab() { return false; }
                if !self.config.voxcode_enabled {
                    self.status_message = Some("VoxCode disabled: set dashboard.voxcode_enabled=true".into());
                    return true;
                }
                if !self.voice.snapshot.settings.configured { self.open_ui("voice"); }
                else { self.voice_request(serde_json::json!({"action": "mute"})); }
                true
            }
            attention::OPEN => {
                if pipe_message.payload.as_deref() == Some("voice") && !self.voice_current_tab() { return false; }
                self.remember_voice_target();
                self.open_ui(pipe_message.payload.as_deref().unwrap_or("menu"));
                true
            }
            "lince-save-quit" => {
                self.open_ui("menu");
                self.save_and_quit();
                true
            }
            "lince-quit" => {
                self.voice_quit();
                true
            }
            "lince-voice-wake" => {
                if pipe_message.payload.as_deref() == Some(&self.own_id.to_string()) && !self.voice.pending {
                    self.voice_request(serde_json::json!({"action": "status"}));
                }
                false
            }
            "lince-poll-hidden" => {
                if self.config.voxcode_enabled && (self.voice.snapshot.active() || self.voice.open) && !self.voice.pending {
                    self.voice_request(serde_json::json!({"action": "status"}));
                }
                if let Some(tick) = pipe_message.payload.as_deref().and_then(|v| v.parse::<u8>().ok()) {
                    self.attention_tick = tick % 8;
                }
                self.refresh_agent_geometry();
                self.poll_hidden_panes();
                self.sidebar_visible && self.config.attention_blink && self.agents.iter().any(|a| dashboard::needs_attention(&a.status))
            }
            "lince-statusbar-toggle" => {
                if self.managed_ui { self.set_statusbar_mode(self.statusbar_mode.next()); }
                true
            }
            "lince-sidebar-toggle" => {
                if self.managed_ui { self.set_sidebar_visible(!self.sidebar_visible); }
                true
            }
            PIPE_FOCUS_AGENT => {
                if let Some(payload) = &pipe_message.payload {
                    if let Ok(idx) = payload.parse::<usize>() {
                        if idx > 0 && idx <= self.agents.len() {
                            self.focus_agent_by_index(idx - 1);
                            return true;
                        }
                    }
                }
                false
            }
            PIPE_CYCLE_AGENT => {
                if let Some(payload) = &pipe_message.payload {
                    let next = match payload.as_str() {
                        "next" => true,
                        "prev" => false,
                        _ => return false,
                    };
                    if self.agents.is_empty() {
                        return false;
                    }
                    let new_idx = if next {
                        (self.selected_index + 1) % self.agents.len()
                    } else {
                        if self.selected_index == 0 {
                            self.agents.len() - 1
                        } else {
                            self.selected_index - 1
                        }
                    };
                    self.focus_agent_by_index(new_idx);
                    return true;
                }
                false
            }
            PIPE_KILL_FOCUSED_AGENT => {
                if let Some(index) = self.agents.iter().position(|agent| {
                    Some(&agent.id) == self.focused_agent.as_ref()
                }) {
                    self.selected_index = index;
                    self.kill_selected_agent(true);
                    return true;
                }
                false
            }
            PIPE_RENAME_FOCUSED_AGENT => {
                if let Some(index) = self.agents.iter().position(|agent| {
                    Some(&agent.id) == self.focused_agent.as_ref()
                }) {
                    self.selected_index = index;
                    self.open_rename_selected();
                    return true;
                }
                false
            }
            PIPE_CLAUDE_STATUS | PIPE_LINCE_STATUS => {
                if let Some(payload) = pipe_message.payload {
                    self.handle_status_message(&payload);
                    return true;
                }
                false
            }
            PIPE_VOXCODE_TEXT => {
                if let Some(payload) = pipe_message.payload {
                    self.handle_voxcode_text(&payload);
                    return true;
                }
                false
            }
            _ => false,
        }
        })();
        post_message_to_plugin(PluginMessage::new_to_plugin("lince-ui-flush", ""));
        changed
    }

}

/// Group/sort key for agent workdirs. Strips a trailing `/` so paths that
/// differ only by that (e.g. `synoptic/` from the legacy glob completer vs
/// `synoptic` from the multi-root `find`) land in the same swimlane in the
/// dashboard. Doesn't mutate `agent.project_dir` — only the comparison.
fn workdir_key(s: &str) -> &str {
    s.trim_end_matches('/')
}

impl State {
    /// Record a freshly-spawned agent's project dir into the global recents
    /// (MRU), then persist asynchronously. Only fires on user-initiated spawns
    /// — never on session restore (#127).
    fn record_recent_project_dir(&mut self, dir: &str) {
        if recents::push_recent(&mut self.recent_project_dirs, dir) {
            recents::save_recents_async(&self.recent_project_dirs);
        }
    }

    /// Apply the default directory/name order unless the user has moved agents.
    /// Preserve selection; manual mode uses insertion order (saved ranks for restore).
    fn sort_agents_by_dir(&mut self) {
        if self.manual_agent_order { return; }
        let selected_id = self.agents.get(self.selected_index).map(|a| a.id.clone());

        self.agents.sort_by(|a, b| {
            workdir_key(&a.project_dir).cmp(workdir_key(&b.project_dir))
                .then(a.name.cmp(&b.name))
        });

        if let Some(id) = selected_id {
            if let Some(pos) = self.agents.iter().position(|a| a.id == id) {
                self.selected_index = pos;
            }
        }
    }

    /// Move one slot without wrapping, keeping selection and focus on the same agent.
    fn move_selected_agent(&mut self, down: bool) {
        let from = self.selected_index;
        let to = if down { from.checked_add(1) } else { from.checked_sub(1) };
        if let Some(to) = to.filter(|&to| from < self.agents.len() && to < self.agents.len()) {
            self.agents.swap(from, to);
            self.selected_index = to;
            self.manual_agent_order = true;
        }
    }

    fn handle_key(&mut self, key: KeyWithModifier) -> bool {
        if self.voice.open { return self.handle_voice_key(key); }
        if self.messages_browser.open {
            if !key.key_modifiers.is_empty() { return false; }
            let action = self.messages_browser.key(&key.bare_key, self.messages.as_ref());
            self.apply_message_action(action);
            return true;
        }
        // If wizard is active, route all keys there
        if self.wizard.is_some() {
            return self.handle_wizard_key(key);
        }

        // If name prompt is active, route keys there (LINCE-55)
        if self.name_prompt.is_some() {
            return self.handle_name_prompt_key(key);
        }

        // If relay is active, route all keys there
        if self.relay_state.is_some() {
            return self.handle_relay_key(key);
        }

        let bare = &key.bare_key;
        let no_mods = key.key_modifiers.is_empty();

        if !no_mods {
            return false;
        }

        match bare {
            BareKey::Char('m') if self.menu_open && !self.show_detail => {
                self.messages_browser.open = true;
                self.messages_browser.detail = false;
                self.messages_browser.scroll = 0;
                self.apply_message_action(self.messages_browser.refresh());
                true
            }
            BareKey::PageDown if self.show_detail => {
                self.info_scroll = self.info_scroll.saturating_add(8);
                true
            }
            BareKey::PageUp if self.show_detail => {
                self.info_scroll = self.info_scroll.saturating_sub(8);
                true
            }
            BareKey::Char('N') => {
                // gh#62: when session_defaults is set, use the session's agent_type
                // to seed the default name; otherwise fall back to the static default.
                let effective_type: String = match self.session_defaults.as_ref() {
                    Some(sd) if self.config.agent_types.contains_key(&sd.agent_type) => {
                        sd.agent_type.clone()
                    }
                    _ => self.effective_default_agent_type().to_string(),
                };
                let base = agent::agent_type_base_name(&effective_type);
                // #167: derive the default name from the working-directory
                // basename. Mirror the spawn's own dir resolution so the name
                // matches where the agent actually starts: session default dir →
                // config default → dashboard launch dir → ".".
                let default_dir = self
                    .session_defaults
                    .as_ref()
                    .map(|sd| sd.project_dir.clone())
                    .filter(|d| !d.is_empty())
                    .or_else(|| self.config.default_project_dir.clone().filter(|d| !d.is_empty()))
                    .or_else(|| self.launch_dir.clone().filter(|d| !d.is_empty()))
                    .unwrap_or_else(|| String::from("."));
                let default_name =
                    agent::suggest_agent_name(&default_dir, &self.agents, self.next_agent_id, base);
                self.name_prompt = Some(NamePromptState {
                    input: String::new(),
                    default_name,
                    label: "Name",
                });
                true
            }
            BareKey::Char('K') => {
                self.move_selected_agent(false);
                true
            }
            BareKey::Char('J') => {
                self.move_selected_agent(true);
                true
            }
            BareKey::Char('a') => {
                self.manual_agent_order = false;
                self.sort_agents_by_dir();
                true
            }
            BareKey::Char('r') => {
                self.open_rename_selected();
                true
            }
            BareKey::Char('s') => {
                self.start_relay(1);
                true
            }
            BareKey::Char('S') => {
                self.start_relay_with_prompt();
                true
            }
            BareKey::Char('n') => {
                // #168: pre-fill the project dir from the selected agent when
                // there is one; otherwise fall back to the config default.
                let mut default_dir = self.config.default_project_dir.clone()
                    .unwrap_or_default();
                let mut project_dir_suggested = false;
                if let Some(sel) = self.agents.get(self.selected_index) {
                    if !sel.project_dir.is_empty() {
                        default_dir = sel.project_dir.clone();
                        project_dir_suggested = true;
                    }
                }
                // Step 1 list: deduplicated base agents (e.g. "claude", not "claude-unsandboxed").
                let agent_type_list = self.config.base_agents();
                // Prefer the configured default_agent_type's base (gh#62) when it
                // appears in the list; fall back to DEFAULT_AGENT_TYPE; fall back to 0.
                let configured_base = self.config.default_agent_type.as_deref()
                    .map(agent::agent_type_base_name);
                let default_at_index = configured_base
                    .and_then(|base| agent_type_list.iter().position(|(k, _)| k == base))
                    .or_else(|| agent_type_list.iter().position(|(k, _)| k == DEFAULT_AGENT_TYPE))
                    .unwrap_or(0);
                let default_base = agent_type_list.get(default_at_index)
                    .map(|(k, _)| k.as_str())
                    .unwrap_or(DEFAULT_AGENT_TYPE);
                // Step 2 list: backends available for the default base on this host.
                let available_sandbox_backends = self.config.available_backends_for_base(
                    default_base,
                    self.detected_backends.as_ref(),
                );
                let sandbox_backend_index = self.config
                    .default_backend_index_for_base(default_base, &available_sandbox_backends);
                // Resolve initial effective agent_type (depends on backend choice).
                let effective_type = if available_sandbox_backends
                    .get(sandbox_backend_index)
                    .map_or(false, |b| matches!(b, sandbox_backend::SandboxBackend::None))
                {
                    format!("{}-unsandboxed", default_base)
                } else {
                    default_base.to_string()
                };
                let available_providers = self.config.providers_for_agent_type(&effective_type);
                let default_provider_index = self.config.default_provider.as_ref()
                    .and_then(|dp| available_providers.iter().position(|p| p == dp))
                    .unwrap_or(0);
                // Sandbox levels follow the canonical sandboxed entry (skipped when backend = None).
                // Levels are backend-aware: custom levels discovered by the resolver
                // (lince-config resolve --json) are merged with the standard 3.
                // Resolution is async — the cache may be empty at this point;
                // the CMD_RESOLVE_CONFIG handler refreshes the wizard when results arrive.
                let default_backend = available_sandbox_backends.get(sandbox_backend_index);
                let available_sandbox_levels = self.config.supported_sandbox_levels(default_base, default_backend);
                let sandbox_level_index = {
                    let pinned = self.config.agent_types.get(default_base)
                        .and_then(|c| c.sandbox_level.as_deref());
                    pinned
                        .and_then(|p| available_sandbox_levels.iter().position(|l| l == p))
                        .unwrap_or(0)
                };
                // Re-run resolution as a refresh (covers custom levels added since boot).
                config::resolve_config_async(self.launch_dir.as_deref());
                // #167: seed the default name from the (possibly pre-filled)
                // project dir basename. Recomputed when the user changes the
                // ProjectDir field (which now precedes the Name step).
                let default_name = agent::suggest_agent_name(
                    &default_dir,
                    &self.agents,
                    self.next_agent_id,
                    default_base,
                );
                // Seed the project-dir picker from the global recents, then bias
                // toward the focused/selected agent's workdir by moving it to the
                // front so it's pre-highlighted (context default, cf. #168).
                let mut seed_project_dirs = self.recent_project_dirs.clone();
                if let Some(dir) = self
                    .focused_agent
                    .as_ref()
                    .and_then(|name| self.agents.iter().find(|a| &a.name == name))
                    .or_else(|| self.agents.get(self.selected_index))
                    .map(|a| a.project_dir.clone())
                {
                    recents::push_recent(&mut seed_project_dirs, &dir);
                }
                // The editable field owns focus initially; recents remain visible
                // below it and Down moves into that list.
                let project_dir_mode = ProjectDirMode::Input;
                // Build state, then derive the first step from active_steps() so the
                // skip rules don't drift between init and key handlers.
                let mut state = WizardState {
                    step: WizardStep::AgentType, // placeholder — replaced below
                    available_agent_types: agent_type_list,
                    agent_type_index: default_at_index,
                    available_sandbox_backends,
                    sandbox_backend_index,
                    available_sandbox_levels,
                    sandbox_level_index,
                    name: String::new(),
                    default_name,
                    available_providers,
                    provider_index: default_provider_index,
                    project_dir: default_dir,
                    completions: Vec::new(),
                    completion_index: None,
                    project_dir_error: None,
                    project_dir_suggested,
                    available_project_dirs: seed_project_dirs,
                    project_dir_index: 0,
                    project_dir_filter: String::new(),
                    project_dir_mode,
                };
                state.step = state.active_steps().into_iter().next().unwrap_or(WizardStep::Name);
                self.wizard = Some(state);
                self.wizard_quick_start = true;
                true
            }
            BareKey::Char('x') => {
                self.kill_selected_agent(false);
                true
            }
            BareKey::Char('X') if !self.show_help && !self.show_detail => {
                self.cancel_pending_launches();
                true
            }
            BareKey::Char('j') | BareKey::Down => {
                self.selected_index = wrap_next(self.selected_index, self.agents.len());
                true
            }
            BareKey::Char('k') | BareKey::Up => {
                self.selected_index = wrap_prev(self.selected_index, self.agents.len());
                true
            }
            BareKey::Char('f') | BareKey::Enter => {
                self.focus_selected();
                true
            }
            BareKey::Char('h') | BareKey::Esc => {
                // Layered dismissal: help > unfocus (detail is toggled only by 'i')
                if self.show_help {
                    self.show_help = false;
                } else if self.show_detail {
                    self.show_detail = false;
                } else if self.menu_open {
                    self.menu_open = false;
                    self.focus_selected();
                } else {
                    self.unfocus_current();
                }
                self.status_message = None;
                true
            }
            BareKey::Char('i') => {
                // Toggle auto-detail panel (show/hide for selected agent)
                self.show_detail = !self.show_detail;
                self.info_scroll = 0;
                true
            }
            BareKey::Char('?') => {
                self.show_help = !self.show_help;
                true
            }
            // Number keys 1-9: quick select + focus agent
            BareKey::Char(c @ '1'..='9') => {
                let idx = (*c as u8 - b'1') as usize;
                if idx < self.agents.len() {
                    self.focus_agent_by_index(idx);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Handle keyboard input while the inline name prompt is active.
    fn handle_name_prompt_key(&mut self, key: KeyWithModifier) -> bool {
        let bare = key.bare_key;
        let no_mods = key.key_modifiers.is_empty();

        if !no_mods {
            return false;
        }

        let prompt = match self.name_prompt.as_mut() {
            Some(p) => p,
            None => return false,
        };

        match bare {
            BareKey::Esc => {
                self.name_prompt = None;
                self.rename_target = None;
                return true;
            }
            BareKey::Enter => {
                let name = if prompt.input.is_empty() {
                    prompt.default_name.clone()
                } else {
                    prompt.input.clone()
                };
                self.name_prompt = None;

                if let Some(agent_id) = self.rename_target.take() {
                    // Rename mode: update agent name + Zellij pane title.
                    if let Some(agent) = self.agents.iter_mut().find(|a| a.id == agent_id) {
                        agent.name = name.clone();
                        if let Some(pid) = agent.pane_id {
                            let title = agent::pane_title(&name, &agent.agent_type, &self.config.agent_types, agent.sandbox_level.as_deref(), &agent.icon);
                            rename_pane_with_id(PaneId::Terminal(pid), &title);
                        }
                        self.status_message = Some(format!("Renamed to {}", name));
                    }
                    messaging::poll(&self.agents);
                    self.sort_agents_by_dir();
                } else {
                    // New agent mode (gh#62): session_defaults wins over static config.
                    // Use the saved wizard choices verbatim (agent_type, provider,
                    // project_dir, sandbox_level, sandbox_backend); fall back to
                    // the static `[dashboard].default_*` chain otherwise.
                    let (effective_type, provider, project_dir, sandbox_level, sandbox_backend) =
                        match self.session_defaults.as_ref() {
                            Some(sd) if self.config.agent_types.contains_key(&sd.agent_type) => (
                                sd.agent_type.clone(),
                                sd.provider.clone(),
                                sd.project_dir.clone(),
                                sd.sandbox_level.clone(),
                                sd.sandbox_backend.clone(),
                            ),
                            _ => (
                                self.effective_default_agent_type().to_string(),
                                self.config.default_provider.clone(),
                                self.config.default_project_dir.clone().unwrap_or_default(),
                                None,
                                None,
                            ),
                        };
                    self.spawn_wizard_agent(name, &effective_type, provider, project_dir, sandbox_level, sandbox_backend);
                }
                return true;
            }
            BareKey::Backspace => {
                prompt.input.pop();
            }
            BareKey::Char(c) => {
                prompt.input.push(c);
            }
            _ => {}
        }
        true
    }

    /// Handle keyboard input while the wizard overlay is active.
    fn handle_wizard_key(&mut self, key: KeyWithModifier) -> bool {
        let bare = key.bare_key;
        let no_mods = key.key_modifiers.is_empty();

        if !no_mods {
            return false;
        }

        let quick_start = std::mem::take(&mut self.wizard_quick_start);
        if bare == BareKey::Char('N') && (quick_start || self.wizard.as_ref().is_some_and(|w|
            !matches!(w.step, WizardStep::Name | WizardStep::ProjectDir))) {
            self.wizard = None;
            return self.handle_key(KeyWithModifier::new(BareKey::Char('N')));
        }
        let wizard = match self.wizard.as_mut() {
            Some(w) => w,
            None => return false,
        };

        match bare {
            BareKey::Esc => {
                // If completions are showing, dismiss them instead of closing the wizard.
                if !wizard.completions.is_empty() {
                    wizard.clear_completions();
                    return true;
                }
                self.wizard = None;
                self.status_message = Some("Wizard cancelled".to_string());
                set_timeout(3.0);
                return true;
            }
            _ => {}
        }

        match wizard.step {
            WizardStep::AgentType => match bare {
                BareKey::Enter | BareKey::Tab => {
                    let base = wizard.selected_base_agent().to_string();
                    // Re-resolve sandbox backends for the selected base BEFORE advancing.
                    wizard.available_sandbox_backends = self.config
                        .available_backends_for_base(&base, self.detected_backends.as_ref());
                    wizard.sandbox_backend_index = self.config
                        .default_backend_index_for_base(&base, &wizard.available_sandbox_backends);
                    // Re-resolve sandbox levels (backend-aware: includes custom levels
                    // discovered for the freshly-resolved backend index).
                    let backend_for_levels = wizard.available_sandbox_backends
                        .get(wizard.sandbox_backend_index);
                    wizard.available_sandbox_levels = self.config
                        .supported_sandbox_levels(&base, backend_for_levels);
                    wizard.sandbox_level_index = {
                        let pinned = self.config.agent_types.get(&base)
                            .and_then(|c| c.sandbox_level.as_deref());
                        pinned
                            .and_then(|p| wizard.available_sandbox_levels.iter().position(|l| l == p))
                            .unwrap_or(0)
                    };
                    // Resolve profiles against the effective agent_type *now* — if the
                    // SandboxBackend step is skipped (single backend), its resolution
                    // hook never fires and the wizard would carry the previous agent's
                    // profile list. The SandboxBackend Enter handler still re-resolves
                    // when shown, which is fine and cheap.
                    let effective = wizard.effective_agent_type();
                    wizard.available_providers = self.config.providers_for_agent_type(&effective);
                    wizard.provider_index = self.config.default_provider.as_ref()
                        .and_then(|dp| wizard.available_providers.iter().position(|p| p == dp))
                        .unwrap_or(0);
                    // #167: keep the default name dir-derived (the basename
                    // doesn't depend on agent type). `base` only matters as the
                    // fallback when project_dir has no usable basename. Skipped
                    // if the user already typed a custom name.
                    if wizard.name.is_empty() {
                        wizard.default_name = agent::suggest_agent_name(
                            &wizard.project_dir,
                            &self.agents,
                            self.next_agent_id,
                            &base,
                        );
                    }
                    if let Some(next) = wizard.next_step() {
                        wizard.step = next;
                    }
                }
                BareKey::Up | BareKey::Char('k') => {
                    if wizard.agent_type_index > 0 {
                        wizard.agent_type_index -= 1;
                    } else {
                        wizard.agent_type_index = wizard.available_agent_types.len().saturating_sub(1);
                    }
                }
                BareKey::Down | BareKey::Char('j') => {
                    let len = wizard.available_agent_types.len();
                    if len > 0 {
                        wizard.agent_type_index = (wizard.agent_type_index + 1) % len;
                    }
                }
                _ => {}
            },
            WizardStep::SandboxBackend => match bare {
                BareKey::Enter | BareKey::Tab => {
                    // Resolve profiles against the *effective* agent_type now that the
                    // user has committed to a backend (sandboxed canonical vs unsandboxed).
                    let effective = wizard.effective_agent_type();
                    wizard.available_providers = self.config.providers_for_agent_type(&effective);
                    wizard.provider_index = self.config.default_provider.as_ref()
                        .and_then(|dp| wizard.available_providers.iter().position(|p| p == dp))
                        .unwrap_or(0);
                    // Re-resolve sandbox levels for the just-chosen backend (custom levels
                    // are backend-specific: nono profile dirs differ from agent-sandbox).
                    let base = wizard.selected_base_agent().to_string();
                    let backend_for_levels = wizard.selected_sandbox_backend();
                    let preserved = wizard.selected_sandbox_level().map(|s| s.to_string());
                    wizard.available_sandbox_levels = self.config
                        .supported_sandbox_levels(&base, backend_for_levels.as_ref());
                    wizard.sandbox_level_index = preserved
                        .as_deref()
                        .and_then(|p| wizard.available_sandbox_levels.iter().position(|l| l == p))
                        .or_else(|| {
                            let pinned = self.config.agent_types.get(&base)
                                .and_then(|c| c.sandbox_level.as_deref());
                            pinned.and_then(|p| wizard.available_sandbox_levels.iter().position(|l| l == p))
                        })
                        .unwrap_or(0);
                    if let Some(next) = wizard.next_step() {
                        wizard.step = next;
                    }
                }
                BareKey::Backspace => {
                    if let Some(prev) = wizard.prev_step() {
                        wizard.step = prev;
                    }
                }
                BareKey::Up | BareKey::Char('k') => {
                    let len = wizard.available_sandbox_backends.len();
                    if len > 0 {
                        wizard.sandbox_backend_index = if wizard.sandbox_backend_index == 0 {
                            len - 1
                        } else {
                            wizard.sandbox_backend_index - 1
                        };
                    }
                }
                BareKey::Down | BareKey::Char('j') => {
                    let len = wizard.available_sandbox_backends.len();
                    if len > 0 {
                        wizard.sandbox_backend_index = (wizard.sandbox_backend_index + 1) % len;
                    }
                }
                _ => {}
            },
            WizardStep::SandboxLevel => match bare {
                BareKey::Enter | BareKey::Tab => {
                    if let Some(next) = wizard.next_step() {
                        wizard.step = next;
                    }
                }
                BareKey::Backspace => {
                    if let Some(prev) = wizard.prev_step() {
                        wizard.step = prev;
                    }
                }
                BareKey::Up | BareKey::Char('k') => {
                    let len = wizard.available_sandbox_levels.len();
                    if len > 0 {
                        wizard.sandbox_level_index = if wizard.sandbox_level_index == 0 {
                            len - 1
                        } else {
                            wizard.sandbox_level_index - 1
                        };
                    }
                }
                BareKey::Down | BareKey::Char('j') => {
                    let len = wizard.available_sandbox_levels.len();
                    if len > 0 {
                        wizard.sandbox_level_index = (wizard.sandbox_level_index + 1) % len;
                    }
                }
                _ => {}
            },
            WizardStep::Name => match bare {
                BareKey::Enter | BareKey::Tab => {
                    if let Some(next) = wizard.next_step() {
                        wizard.step = next;
                    }
                }
                BareKey::Backspace => {
                    if wizard.name.is_empty() {
                        if let Some(prev) = wizard.prev_step() {
                            wizard.step = prev;
                        }
                    } else {
                        wizard.name.pop();
                    }
                }
                BareKey::Char(c) => {
                    wizard.name.push(c);
                }
                _ => {}
            },
            WizardStep::Provider => match bare {
                BareKey::Enter | BareKey::Tab => {
                    if let Some(next) = wizard.next_step() {
                        wizard.step = next;
                    }
                }
                BareKey::Backspace => {
                    if let Some(prev) = wizard.prev_step() {
                        wizard.step = prev;
                    }
                }
                BareKey::Up | BareKey::Char('k') => {
                    if wizard.provider_index > 0 {
                        wizard.provider_index -= 1;
                    } else {
                        wizard.provider_index = wizard.available_providers.len().saturating_sub(1);
                    }
                }
                BareKey::Down | BareKey::Char('j') => {
                    let len = wizard.available_providers.len();
                    if len > 0 {
                        wizard.provider_index = (wizard.provider_index + 1) % len;
                    }
                }
                _ => {}
            },
            // Dual-mode (#127): a navigable recents picker (List) with a
            // free-text escape hatch (Input). When there are no recents the
            // wizard opens straight in Input mode (legacy behavior intact).
            WizardStep::ProjectDir => match wizard.project_dir_mode {
                // ── Recents picker (#127) ──────────────────────────────
                ProjectDirMode::List => match bare {
                    BareKey::Down => {
                        let len = wizard.filtered_project_dirs().len();
                        if len > 0 {
                            wizard.project_dir_index = (wizard.project_dir_index + 1) % len;
                        }
                    }
                    BareKey::Up => {
                        if wizard.project_dir_index == 0 {
                            wizard.project_dir_mode = ProjectDirMode::Input;
                        } else {
                            wizard.project_dir_index -= 1;
                        }
                    }
                    BareKey::Enter => {
                        let selected = wizard
                            .filtered_project_dirs()
                            .get(wizard.project_dir_index)
                            .map(|s| s.to_string());
                        if let Some(dir) = selected {
                            wizard.project_dir = dir;
                            wizard.project_dir_error = None;
                            wizard.project_dir_suggested = false;
                            // #167: refresh the dir-derived default name unless the
                            // user already typed a custom one.
                            if wizard.name.is_empty() {
                                let base = wizard.selected_base_agent().to_string();
                                wizard.default_name = agent::suggest_agent_name(
                                    &wizard.project_dir,
                                    &self.agents,
                                    self.next_agent_id,
                                    &base,
                                );
                            }
                            if let Some(next) = wizard.next_step() {
                                wizard.step = next;
                            }
                        } else {
                            // Filter matched nothing → hand the typed text over to
                            // free-text input so the user can finish a fresh path
                            // instead of hitting a dead end.
                            wizard.project_dir = wizard.project_dir_filter.trim().to_string();
                            wizard.project_dir_filter.clear();
                            wizard.project_dir_index = 0;
                            wizard.project_dir_suggested = false;
                            wizard.project_dir_mode = ProjectDirMode::Input;
                        }
                    }
                    BareKey::Tab => {
                        wizard.project_dir_mode = ProjectDirMode::Input;
                        wizard.project_dir_suggested = false;
                        config::complete_path_async(
                            &wizard.project_dir,
                            &self.config.project_search_roots,
                            self.config.project_search_max_depth,
                        );
                    }
                    BareKey::Char(c) => {
                        wizard.project_dir_mode = ProjectDirMode::Input;
                        wizard.project_dir_suggested = false;
                        wizard.project_dir.push(c);
                        wizard.project_dir_filter = wizard.project_dir.clone();
                        wizard.clear_completions();
                        wizard.project_dir_error = None;
                        wizard.project_dir_index = 0;
                    }
                    BareKey::Backspace => {
                        wizard.project_dir_mode = ProjectDirMode::Input;
                    }
                    _ => {}
                },
                // ── Free-text input (legacy escape hatch) ──────────────
                ProjectDirMode::Input => match bare {
                    BareKey::Down if !wizard.filtered_project_dirs().is_empty() => {
                        wizard.project_dir_mode = ProjectDirMode::List;
                        wizard.project_dir_index = 0;
                    }
                    BareKey::Enter => {
                        // If completions are showing and one is highlighted, accept it first.
                        if let Some(idx) = wizard.completion_index {
                            if let Some(selected) = wizard.completions.get(idx).cloned() {
                                wizard.project_dir = selected;
                            }
                            wizard.clear_completions();
                            wizard.project_dir_error = None;
                            wizard.project_dir_suggested = false;
                        } else {
                            // Validate BEFORE advancing. Sandbox backends (nono on
                            // macOS, agent-sandbox/bwrap on Linux) require absolute
                            // paths — catch typos here so the user sees the cause
                            // and can correct without spawning a doomed agent.
                            //
                            // Tilde handling: the path completer collapses absolute
                            // matches back to `~/...` for readability. Expand it
                            // transparently here so the wizard accepts `~/...` input.
                            let trimmed_owned = wizard.project_dir.trim().to_string();
                            if trimmed_owned.starts_with('~') {
                                let expanded = config::expand_tilde(&trimmed_owned);
                                if expanded.starts_with('/') {
                                    wizard.project_dir = expanded;
                                }
                            }
                            let trimmed = wizard.project_dir.trim();
                            let err = if trimmed.is_empty() {
                                Some("Project dir is required.")
                            } else if trimmed.starts_with('~') {
                                // Tilde survived expansion → $HOME unavailable in
                                // this plugin process. Ask for the full path.
                                Some("Project dir does not expand `~`. Use the full /Users/... path (Tab to autocomplete).")
                            } else if !trimmed.starts_with('/') {
                                Some("Project dir must be an absolute path (Tab to autocomplete).")
                            } else {
                                None
                            };
                            if let Some(msg) = err {
                                wizard.project_dir_error = Some(msg.to_string());
                                // Stay on ProjectDir — Backspace to edit, Tab to autocomplete.
                                return true;
                            }
                            wizard.project_dir_error = None;
                            // #167: refresh the dir-derived default name unless the
                            // user already typed a custom one.
                            if wizard.name.is_empty() {
                                let base = wizard.selected_base_agent().to_string();
                                wizard.default_name = agent::suggest_agent_name(
                                    &wizard.project_dir,
                                    &self.agents,
                                    self.next_agent_id,
                                    &base,
                                );
                            }
                            if let Some(next) = wizard.next_step() {
                                wizard.step = next;
                            }
                        }
                    }
                    BareKey::Tab => {
                        wizard.project_dir_suggested = false;
                        if wizard.completions.is_empty() {
                            // First Tab press: request completions from the shell.
                            config::complete_path_async(
                                &wizard.project_dir,
                                &self.config.project_search_roots,
                                self.config.project_search_max_depth,
                            );
                        } else {
                            // Subsequent Tab presses: cycle through suggestions.
                            let len = wizard.completions.len();
                            wizard.completion_index = Some(match wizard.completion_index {
                                Some(i) => (i + 1) % len,
                                None => 0,
                            });
                        }
                    }
                    BareKey::Backspace => {
                        if wizard.project_dir_suggested && !wizard.project_dir.is_empty() {
                            // #168: first Backspace on a pristine pre-fill clears the
                            // whole field (ready for a fresh path) instead of deleting
                            // one char or navigating back.
                            wizard.project_dir = String::new();
                            wizard.project_dir_suggested = false;
                            wizard.clear_completions();
                            wizard.project_dir_error = None;
                        } else if wizard.project_dir.is_empty() {
                            // Back out to the recents list if we have any (#127),
                            // else step backward through the wizard.
                            if wizard.available_project_dirs.is_empty() {
                                if let Some(prev) = wizard.prev_step() {
                                    wizard.step = prev;
                                }
                            } else {
                                wizard.project_dir_mode = ProjectDirMode::List;
                                wizard.clear_completions();
                                wizard.project_dir_error = None;
                            }
                        } else {
                            wizard.project_dir.pop();
                            wizard.project_dir_filter = wizard.project_dir.clone();
                            wizard.clear_completions();
                            wizard.project_dir_error = None;
                        }
                    }
                    BareKey::Char(c) => {
                        wizard.project_dir_suggested = false;
                        wizard.project_dir.push(c);
                        wizard.project_dir_filter = wizard.project_dir.clone();
                        wizard.clear_completions();
                        wizard.project_dir_error = None;
                    }
                    _ => {}
                },
            },
            WizardStep::Confirm => match bare {
                BareKey::Enter | BareKey::Char('!') => {
                    // Clone values out before dropping the borrow.
                    // #167: an empty Name field uses the dir-derived default the
                    // wizard advertised (e.g. `myPrj-1`), NOT the legacy
                    // `<type>-<id>` — spawn_agent_custom only falls back to the
                    // latter when this string is also empty.
                    let name = if wizard.name.is_empty() {
                        wizard.default_name.clone()
                    } else {
                        wizard.name.clone()
                    };
                    let agent_type = wizard.effective_agent_type();
                    let provider = wizard.selected_provider().map(|s| s.to_string());
                    let project_dir = wizard.project_dir.clone();
                    let backend_choice = wizard.selected_sandbox_backend();
                    // Skip level when the chosen backend is `None` (unsandboxed) — it's a no-op.
                    let sandbox_level = if matches!(backend_choice, Some(sandbox_backend::SandboxBackend::None)) {
                        None
                    } else {
                        wizard.selected_sandbox_level().map(|s| s.to_string())
                    };
                    let sandbox_backend = backend_choice;
                    // gh#62: `!` makes these choices the active `N` quick-spawn
                    // defaults for the rest of the session and persists them in
                    // `.lince-dashboard` on the next `Q`.
                    let save_defaults = matches!(bare, BareKey::Char('!'));
                    if save_defaults {
                        self.session_defaults = Some(SessionDefaults {
                            agent_type: agent_type.clone(),
                            provider: provider.clone(),
                            project_dir: project_dir.clone(),
                            sandbox_level: sandbox_level.clone(),
                            sandbox_backend: sandbox_backend.clone(),
                        });
                    }
                    self.wizard = None;
                    self.spawn_wizard_agent(
                        name,
                        &agent_type,
                        provider,
                        project_dir,
                        sandbox_level,
                        sandbox_backend,
                    );
                    if save_defaults {
                        // Append the defaults-saved note to whatever spawn_wizard_agent
                        // wrote to keep both signals visible.
                        let prev = self.status_message.take().unwrap_or_default();
                        self.status_message = Some(if prev.is_empty() {
                            "Defaults saved for n".to_string()
                        } else {
                            format!("{} · defaults saved for n", prev)
                        });
                    }
                    return true;
                }
                BareKey::Backspace => {
                    if let Some(prev) = wizard.prev_step() {
                        wizard.step = prev;
                    }
                }
                _ => {}
            },
        }
        true
    }

    /// Spawn an agent using custom values from the wizard.
    fn spawn_wizard_agent(
        &mut self,
        name: String,
        agent_type: &str,
        provider: Option<String>,
        project_dir: String,
        sandbox_level_override: Option<String>,
        sandbox_backend_override: Option<sandbox_backend::SandboxBackend>,
    ) {
        match self.queue_launch(SavedAgentInfo {
            name, agent_type: agent_type.into(), provider, project_dir, group: None,
            sandbox_level: sandbox_level_override, sandbox_backend: sandbox_backend_override,
        }, false) {
            Ok(()) => self.status_message = Some("Opening agent pane…".into()),
            Err(e) => {
                self.status_message = Some(e);
            }
        }
    }

    /// Focus the currently selected agent's pane.
    fn focus_selected(&mut self) {
        self.voice.open = false;
        self.voice.restore_target = None;
        self.sidebar_restore_focus = None;
        self.ui_generation = self.ui_generation.wrapping_add(1);
        if let Some(agent) = self.agents.get(self.selected_index) {
            if pane_manager::focus_agent(
                agent, &self.agents, &self.config.focus_mode, &self.config.agent_layout, self.config.viewport, self.config.agent_borderless,
            ) {
                self.menu_open = false;
                self.show_detail = false;
                self.show_help = false;
                self.focused_agent = Some(agent.id.clone());
                self.pending_agent_geometry = agent.pane_id;
                self.status_message = Some(format!("Focused {}", agent.name));
            }
        }
    }

    /// Focus agent by 0-based index, unfocusing the current one first.
    /// Used by both the 1-9 key handler (dashboard focus) and the Alt+1-9
    /// pipe message (global keybinding via Zellij config.kdl MessagePlugin).
    fn focus_agent_by_index(&mut self, idx: usize) {
        if idx >= self.agents.len() {
            return;
        }
        // Unfocus current agent if any.
        self.unfocus_current();
        self.selected_index = idx;
        if self.agents[idx].pane_id.is_none() {
            // Agent terminals can appear before their first manifest reaches us,
            // especially when restoring a session with both bars suppressed.
            self.pending_focus_agent = Some(self.agents[idx].id.clone());
        } else {
            self.focus_selected();
        }
    }

    fn start_rename_selected(&mut self) {
        if let Some(agent) = self.agents.get(self.selected_index) {
            self.rename_target = Some(agent.id.clone());
            self.name_prompt = Some(NamePromptState {
                input: String::new(),
                default_name: agent.name.clone(),
                label: "Rename",
            });
        }
    }

    /// Open a focused, compact name editor for the selected agent.
    fn open_rename_selected(&mut self) {
        self.voice.open = false;
        if self.dialog_frame.is_some() {
            if let Some(id) = self.dialog_id { focus_plugin_pane(id, true, false); }
        }
        self.menu_open = false;
        self.show_help = false;
        self.show_detail = false;
        self.wizard = None;
        self.name_prompt = None;
        self.rename_target = None;
        self.relay_state = None;
        self.start_rename_selected();
        // Direct KDL users may not have a passive popup installed.
        if self.dialog_id.is_none() { show_self(false); }
    }

    /// Stop and remove the selected agent. A global kill keeps work flowing by
    /// focusing the next entry when one exists; list-local removal stays in the
    /// dashboard so the user can continue managing the list.
    fn kill_selected_agent(&mut self, focus_successor: bool) {
        if self.selected_index >= self.agents.len() { return; }

        let agent = self.agents.remove(self.selected_index);
        self.launches.retain(|_, attempt| !(attempt.rerun_row && attempt.info.id == agent.id));
        let name = agent.name.clone();
        let was_focused = self.focused_agent.as_deref() == Some(agent.id.as_str());
        agent::stop_agent(&agent);

        if was_focused {
            self.focused_agent = None;
            self.pending_focus_agent = None;
            self.pending_agent_geometry = None;
        }

        let has_successor = self.selected_index < self.agents.len();
        if !has_successor {
            self.selected_index = self.agents.len().saturating_sub(1);
        }
        self.status_message = Some(format!("Killed {name}"));

        if focus_successor && has_successor {
            self.focus_agent_by_index(self.selected_index);
        }
    }

    /// Unfocus the currently focused agent (hide its pane).
    fn unfocus_current(&mut self) {
        self.sidebar_restore_focus = None;
        self.pending_focus_agent = None;
        self.ui_generation = self.ui_generation.wrapping_add(1);
        self.pending_agent_geometry = None;
        if let Some(focused_id) = self.focused_agent.take() {
            if let Some(agent) = self.agents.iter().find(|a| a.id == focused_id) {
                pane_manager::unfocus_agent(agent, &self.config.focus_mode, &self.config.agent_layout);
            }
        }
    }


    /// Handle a "claude-status" pipe message (LINCE-42, LINCE-48, LINCE-53).
    fn handle_status_message(&mut self, payload: &str) {
        let msg: StatusMessage = match serde_json::from_str(payload) {
            Ok(m) => m,
            Err(_) => return, // silently ignore malformed messages
        };

        // Early hooks for a rerun must not promote the previous stopped row.
        let pending = self.launches.values_mut().find(|a| a.deadline.is_some() && a.info.id == msg.agent_id);
        let agent = match pending {
            Some(a) if a.rerun_row => Some(&mut a.info),
            other => self.agents.iter_mut().find(|a| a.id == msg.agent_id).or_else(|| other.map(|a| &mut a.info)),
        };
        let Some(agent) = agent else { return };

        // LINCE-118 + LINCE-119: legacy event handling removed.
        // - `ignore_wrapper_start` / `start` aliases: gone, alongside the
        //   `Starting` state and the wrapper-start suppression hack.
        // - `subagent_start` / `subagent_stop`: rich subagent counter gone
        //   together with `AgentInfo.running_subagents`.
        // - `tokens_in`/`tokens_out`, `tool_name`, `model`: dropped from
        //   both `StatusMessage` and `AgentInfo`.
        // Everything funnels through the canonical 5-state mapping now.
        let new_status = msg.to_agent_status(self.config.event_map_for(&agent.agent_type));
        agent.status = new_status;

        if let Some(e) = msg.error {
            agent.last_error = Some(e);
        }

        // Forward transcript_path from hook events to agent state.
        // Updated on every hook event (not just SessionStart) for robustness —
        // the field is stable within a session so repeated writes are benign.
        if let Some(tp) = msg.transcript_path {
            if !tp.is_empty() {
                agent.transcript_path = Some(tp);
            }
        }
    }

    /// Handle a "voxcode-text" pipe message — relay text to active agent (LINCE-43).
    fn handle_voxcode_text(&mut self, text: &str) {
        // Find the target agent index: focused > selected > none
        let target_idx = if let Some(ref focused_id) = self.focused_agent {
            self.agents.iter().position(|a| &a.id == focused_id)
        } else if self.selected_index < self.agents.len() {
            Some(self.selected_index)
        } else {
            None
        };

        let Some(idx) = target_idx else {
            self.status_message = Some("No agent to receive text".to_string());
            set_timeout(3.0);
            return;
        };

        let Some(pid) = self.agents[idx].pane_id else {
            self.status_message = Some("Agent has no pane".to_string());
            set_timeout(3.0);
            return;
        };

        // A voxcode "send" means the user wants it gone: same paste-safe
        // delivery as the managed voice path, always with a final Enter (#379).
        if let Some((payload, enter)) = voice::voice_delivery(text, true) {
            write_chars_to_pane_id(&payload, PaneId::Terminal(pid));
            if let Some(bytes) = enter {
                write_to_pane_id(bytes, PaneId::Terminal(pid));
            }
        }

        // Show the agent pane after delivering text
        if pane_manager::focus_agent(
            &self.agents[idx], &self.agents,
            &self.config.focus_mode, &self.config.agent_layout, self.config.viewport, self.config.agent_borderless,
        ) {
            self.focused_agent = Some(self.agents[idx].id.clone());
            self.selected_index = idx;
        }
    }

    /// Start relay: extract last `count` messages from selected agent's transcript.
    /// LINCE-87/88/89 inter-agent message relay.
    fn start_relay(&mut self, count: usize) {
        let agent = match self.agents.get(self.selected_index) {
            Some(a) => a,
            None => {
                self.status_message = Some("No agent selected".to_string());
                set_timeout(3.0);
                return;
            }
        };

        let tp = match &agent.transcript_path {
            Some(p) if !p.is_empty() => p.clone(),
            _ => {
                self.status_message = Some(format!(
                    "Transcript not available for {}",
                    agent.name
                ));
                set_timeout(3.0);
                return;
            }
        };

        if self.agents.len() < 2 {
            self.status_message = Some("Need 2+ agents to relay".to_string());
            set_timeout(3.0);
            return;
        }

        let source_id = agent.id.clone();
        let source_name = agent.name.clone();
        let source_index = self.selected_index;

        config::extract_transcript_async(&source_id, &tp, count);

        self.relay_state = Some(RelayState {
            phase: RelayPhase::Extracting {
                source_agent_id: source_id,
                source_agent_name: source_name,
                message_count: count,
            },
            source_index,
        });
        self.status_message = Some("Extracting...".to_string());
    }

    /// Enter relay MessagePrompt phase so user can pick count 1-9.
    fn start_relay_with_prompt(&mut self) {
        let agent = match self.agents.get(self.selected_index) {
            Some(a) => a,
            None => {
                self.status_message = Some("No agent selected".to_string());
                set_timeout(3.0);
                return;
            }
        };

        if agent.transcript_path.as_deref().unwrap_or("").is_empty() {
            self.status_message = Some(format!(
                "Transcript not available for {}",
                agent.name
            ));
            set_timeout(3.0);
            return;
        }

        if self.agents.len() < 2 {
            self.status_message = Some("Need 2+ agents to relay".to_string());
            set_timeout(3.0);
            return;
        }

        let source_index = self.selected_index;
        self.relay_state = Some(RelayState {
            phase: RelayPhase::MessagePrompt { input: String::new() },
            source_index,
        });
    }

    /// Handle keyboard input while relay state machine is active.
    fn handle_relay_key(&mut self, key: KeyWithModifier) -> bool {
        let bare = key.bare_key;
        let no_mods = key.key_modifiers.is_empty();

        if !no_mods {
            return false;
        }

        // Take ownership of the current relay state for processing.
        let rs = match self.relay_state.take() {
            Some(rs) => rs,
            None => return false,
        };

        match &rs.phase {
            RelayPhase::MessagePrompt { .. } => {
                match bare {
                    BareKey::Char(c @ '1'..='9') => {
                        let digit = c.to_string();
                        self.relay_state = Some(RelayState {
                            phase: RelayPhase::MessagePrompt { input: digit },
                            source_index: rs.source_index,
                        });
                    }
                    BareKey::Enter => {
                        let input = match &rs.phase {
                            RelayPhase::MessagePrompt { input } => input.clone(),
                            _ => String::new(),
                        };
                        let count = if input.is_empty() { 1 } else { input.parse::<usize>().unwrap_or(1) };
                        // Restore relay_state so start_relay can validate the agent.
                        self.relay_state = Some(rs);
                        self.start_relay(count);
                    }
                    BareKey::Esc => {
                        // Clear relay_state (already taken).
                    }
                    _ => {
                        // Unrecognized key: put state back.
                        self.relay_state = Some(rs);
                    }
                }
            }
            RelayPhase::Extracting { .. } => {
                match bare {
                    BareKey::Esc => {
                        // Clear relay_state (already taken).
                    }
                    _ => {
                        // Ignore all other keys during extraction.
                        self.relay_state = Some(rs);
                    }
                }
            }
            RelayPhase::DeliveryPending { .. } => {
                let max_idx = self.agents.len().saturating_sub(1);
                match bare {
                    BareKey::Char('f') | BareKey::Enter => {
                        // Restore state for deliver_relay_to_selected.
                        self.relay_state = Some(rs);
                        self.deliver_relay_to_selected();
                    }
                    BareKey::Char('j') => {
                        let new_idx = rs.source_index.saturating_sub(1);
                        self.relay_state = Some(RelayState {
                            phase: rs.phase,
                            source_index: new_idx,
                        });
                    }
                    BareKey::Char('k') => {
                        let new_idx = if rs.source_index < max_idx {
                            rs.source_index + 1
                        } else {
                            max_idx
                        };
                        self.relay_state = Some(RelayState {
                            phase: rs.phase,
                            source_index: new_idx,
                        });
                    }
                    BareKey::Char(c @ '1'..='9') => {
                        let target_idx = (c as u8 - b'1') as usize;
                        self.relay_state = Some(RelayState {
                            phase: rs.phase,
                            source_index: target_idx.min(max_idx),
                        });
                        self.deliver_relay_to_selected();
                    }
                    BareKey::Esc => {
                        // Clear relay_state (already taken).
                    }
                    _ => {
                        self.relay_state = Some(rs);
                    }
                }
            }
        }
        true
    }

    /// Deliver relayed text to the target agent pane.
    fn deliver_relay_to_selected(&mut self) {
        let rs = match self.relay_state.take() {
            Some(rs) => rs,
            None => return,
        };

        let (source_name, captured_text, message_count) = match &rs.phase {
            RelayPhase::DeliveryPending { source_agent_name, captured_text, message_count } => {
                (source_agent_name.clone(), captured_text.clone(), *message_count)
            }
            _ => {
                // Should not happen — put state back.
                self.relay_state = Some(rs);
                return;
            }
        };

        // Validate target index.
        let target_idx = rs.source_index;
        if target_idx >= self.agents.len() {
            self.relay_state = Some(RelayState {
                phase: RelayPhase::DeliveryPending {
                    source_agent_name: source_name,
                    captured_text,
                    message_count,
                },
                source_index: target_idx,
            });
            self.status_message = Some("Invalid target index".to_string());
            set_timeout(3.0);
            return;
        }

        let target = &self.agents[target_idx];

        // Prevent self-relay.
        let source_agent = self.agents.iter().find(|a| a.name == source_name);
        if let Some(src) = source_agent {
            if src.id == target.id {
                self.relay_state = Some(RelayState {
                    phase: RelayPhase::DeliveryPending {
                        source_agent_name: source_name,
                        captured_text,
                        message_count,
                    },
                    source_index: target_idx,
                });
                self.status_message = Some("Cannot relay to self — select another agent".to_string());
                set_timeout(3.0);
                return;
            }
        }

        // Validate target has a pane.
        let target_pid = match target.pane_id {
            Some(pid) => pid,
            None => {
                self.relay_state = Some(RelayState {
                    phase: RelayPhase::DeliveryPending {
                        source_agent_name: source_name,
                        captured_text,
                        message_count,
                    },
                    source_index: target_idx,
                });
                self.status_message = Some(format!("{} has no pane", target.name));
                set_timeout(3.0);
                return;
            }
        };

        let target_name = target.name.clone();
        let target_id = target.id.clone();

        // Wrap text with header/footer.
        let wrapped = format!(
            "--- Relay from {} ({} messages) ---\n{}\n--- End relay ---\n",
            source_name, message_count, captured_text
        );

        write_chars_to_pane_id(&wrapped, PaneId::Terminal(target_pid));

        // Focus target agent pane.
        if let Some(target_agent) = self.agents.get(target_idx) {
            if pane_manager::focus_agent(
                target_agent,
                &self.agents,
                &self.config.focus_mode,
                &self.config.agent_layout,
                self.config.viewport,
                self.config.agent_borderless,
            ) {
                self.focused_agent = Some(target_id);
                self.selected_index = target_idx;
            }
        }

        self.relay_state = None;
        self.status_message = Some(format!(
            "Relayed {} messages from {} to {}",
            message_count, source_name, target_name
        ));
        set_timeout(3.0);
    }

    /// Poll status files for all agents (file-based fallback, LINCE-42).
    /// Returns true if any agent state changed.
    // Status-file polling is now async — see `config::poll_status_files_async`
    // (kicked off from the Timer handler) and the `CMD_POLL_STATUS` arm in
    // `update()`. The previous synchronous `poll_status_files()` used
    // `std::fs::read_to_string`, which silently reads nothing from a WASI
    // plugin sandbox: the host `/tmp` is not on the plugin's virtual fs.

    /// Save current agent state and quit Zellij.
    /// The actual quit happens in the RunCommandResult handler after
    /// the save command completes successfully.
    fn save_and_quit(&mut self) {
        if self.cancelled_saved_restore {
            self.status_message = Some(self.cancelled_restore_message());
            set_timeout(3.0);
            return;
        }
        if self.loading_saved_state || self.pending_restore.is_some()
            || self.launches.values().any(|attempt| attempt.deadline.is_some())
        {
            self.status_message = Some(if self.launches.values().any(launch::Attempt::can_cancel) {
                "Launches pending; X cancels pending launches, or retry save-and-quit shortly"
            } else {
                "Launch checks pending; retry save-and-quit shortly"
            }.into());
            set_timeout(3.0);
            return;
        }
        let dir = match self.launch_dir.as_deref() {
            Some(d) => d,
            None => {
                self.status_message = Some("CWD not detected yet, try again".to_string());
                set_timeout(3.0);
                return;
            }
        };

        let saved: Vec<SavedAgentInfo> = self.agents.iter()
            .filter(|a| a.status != AgentStatus::Stopped)
            .map(SavedAgentInfo::from)
            .collect();

        match state_file::save_state_async(dir, saved, self.next_agent_id, self.session_defaults.clone(), self.manual_agent_order,
            self.managed_ui.then(|| SavedView { sidebar_visible: self.sidebar_visible, statusbar_mode: self.statusbar_mode })) {
            Ok(()) => {
                self.status_message = Some("Saving state...".to_string());
            }
            Err(e) => {
                self.status_message = Some(format!("Save failed: {}", e));
                set_timeout(5.0);
            }
        }
    }

    fn cancelled_restore_message(&self) -> String {
        format!("{}+Q quits without saving; cancelled restore entries are kept in the saved file",
            self.config.keybinding_style.modifier())
    }

    fn cancel_pending_launches(&mut self) {
        let tokens: Vec<_> = self.launches.iter().filter(|(_, attempt)| attempt.can_cancel())
            .map(|(token, _)| token.clone()).collect();
        for token in &tokens {
            let attempt = self.discard_launch(token).unwrap();
            self.cancelled_saved_restore |= attempt.restore && !attempt.is_rerun();
            if attempt.pane.is_none() && !attempt.closed {
                // The pane-open notification may arrive after the cancel.
                self.cancelled_launches_without_pane.insert(token.clone(), None);
            }
        }
        self.status_message = Some(if self.cancelled_saved_restore {
            self.cancelled_restore_message()
        } else if tokens.is_empty() {
            "No pending setup to cancel".into()
        } else {
            "Pending launches cancelled; retry save-and-quit".into()
        });
        set_timeout(3.0);
    }

    /// Re-spawn agents from saved state.
    fn restore_agents(&mut self, saved_agents: Vec<SavedAgentInfo>) {
        for saved in saved_agents {
            if let Err(e) = self.queue_launch(saved, true) {
                self.restore_failures.push((false, format!("Restore: {e}")));
            }
        }
    }

    fn insert_launched_agent(&mut self, info: AgentInfo) -> usize {
        // Insert ahead of a later saved entry without rearranging any rows
        // already visible to the user. Ordinary new launches still append.
        let index = if self.manual_agent_order {
            self.restore_order.iter().position(|id| id == &info.id).and_then(|rank| {
                self.agents.iter().position(|a| self.restore_order[rank + 1..].contains(&a.id))
            })
        } else { None }.unwrap_or(self.agents.len());
        if index <= self.selected_index && self.selected_index < self.agents.len() {
            self.selected_index += 1;
        }
        self.agents.insert(index, info);
        index
    }

    fn queue_launch(&mut self, saved: SavedAgentInfo, restore: bool) -> Result<(), String> {
        // Reserve the capacity and icon of in-flight launches, without adding
        // them to the dashboard or letting normal pane reconciliation claim them.
        let mut reserved = self.agents.clone();
        for attempt in self.launches.values() {
            if attempt.deadline.is_some() && !self.agents.iter().any(|a| a.id == attempt.info.id) {
                reserved.push(attempt.info.clone());
            }
        }
        if reserved.len() >= self.config.max_agents {
            return Err(format!("Max agents reached ({}). Kill one or increase max_agents in config.", self.config.max_agents));
        }
        let agent::Launch { mut info, command, token } = agent::spawn_agent_custom(
            &self.config, &mut self.next_agent_id, &reserved, saved.name, &saved.agent_type,
            saved.provider, saved.project_dir, self.launch_dir.as_deref(), self.host_home.as_deref(),
            saved.sandbox_level, saved.sandbox_backend,
        )?;
        info.group = saved.group;
        if restore { self.restore_order.push(info.id.clone()); }
        if !restore { self.ui_generation = self.ui_generation.wrapping_add(1); }
        let mut attempt = launch::Attempt::new(info, restore, self.ui_generation);
        if !restore {
            self.launch_notice_order += 1;
            attempt.notice_order = self.launch_notice_order;
        }
        self.launches.insert(token.clone(), attempt);
        // Suppressed at creation, not "open and hide": a rejected attempt
        // must not switch the user's focus even for one Zellij frame.
        if let Some(PaneId::Terminal(pane)) = open_command_pane_background(
            command, BTreeMap::from([(launch::TOKEN.into(), token.clone())]),
        ) {
            self.launches.get_mut(&token).unwrap().bind(pane);
        }
        self.advance_launch(&token);
        Ok(())
    }

    fn receive_launch_result(&mut self, context: &BTreeMap<String, String>, code: Option<i32>, output: &[u8]) -> bool {
        let Some(token) = context.get(launch::TOKEN) else { return false };
        let Some(epoch) = context.get("epoch").and_then(|s| s.parse().ok()) else { return false };
        let Some(attempt) = self.launches.get_mut(token) else { return false };
        match attempt.receive(token, epoch, code, output) {
            Ok(Some(launch::Decision::Rejected { reason, reason_kind })) => self.fail_launch(token, &reason, Some(reason_kind)),
            Ok(decision) => {
                if decision == Some(launch::Decision::Accepted) { attempt.accepted = true; }
                self.advance_launch(token)
            }
            Err(()) => self.fail_launch(token, "host launch guard unavailable; reinstall the dashboard or check its Python runtime", None),
        }
    }

    fn begin_launch_rerun(&mut self, token: &str, pane: u32) -> bool {
        let Some(attempt) = self.launches.get_mut(token) else { return false };
        if !attempt.bind(pane) { return false; }
        if let Some(row) = self.agents.iter_mut().find(|a| a.id == attempt.info.id) {
            // Keep the previous row and its manual slot until this generation
            // is verified. Buffer new runtime signals on the attempt instead.
            row.status = AgentStatus::Stopped;
            attempt.info = row.clone();
            attempt.rerun_row = true;
        }
        attempt.info.status = AgentStatus::Unknown;
        attempt.info.last_error = None;
        attempt.info.exit_code = None;
        attempt.info.transcript_path = None;
        attempt.info.enforced = None;
        attempt.info.last_polled_event = None;
        attempt.info.started_at = Some(config::now_secs());
        attempt.rerun();
        self.launch_notice_order += 1;
        attempt.notice_order = self.launch_notice_order;
        true
    }

    fn advance_launches(&mut self) -> bool {
        self.close_late_cancelled_panes();
        let tokens: Vec<_> = self.launches.iter().filter(|(_, a)| a.deadline.is_some())
            .map(|(token, _)| token.clone()).collect();
        let mut changed = false;
        for token in tokens { changed |= self.advance_launch(&token); }
        changed
    }

    fn close_late_cancelled_panes(&mut self) {
        self.cancelled_launches_without_pane.retain(|_, id| {
            if let Some(id) = *id {
                if get_pane_info(PaneId::Terminal(id)).is_some() {
                    close_terminal_pane(id);
                    return false;
                }
            }
            true
        });
    }

    fn advance_launch(&mut self, token: &str) -> bool {
        let Some(attempt) = self.launches.get_mut(token) else { return false };
        if attempt.deadline.is_none() { return false; }
        let pane = attempt.pane.and_then(|id| get_pane_info(PaneId::Terminal(id)));
        if attempt.accepted {
            if attempt.closed {
                if self.agents.iter().any(|a| a.id == attempt.info.id) {
                    // The user closed a previously registered pane during its
                    // final read; normal reconciliation owns the stopped row.
                    self.launches.remove(token);
                    return false;
                }
                return self.fail_launch(token, "command pane closed before verification", None);
            }
            if let Some(pane) = &pane {
                if pane.exited && attempt.exited.is_none() {
                    // The screen can learn about the exit before this plugin
                    // receives CommandPaneExited. Don't focus a held pane.
                    attempt.exit(pane.exit_status);
                } else {
                    return self.register_launch(token, pane.id);
                }
            }
        }
        if attempt.expired(std::time::Instant::now(), pane.as_ref().is_some_and(|p| !p.exited)) {
            let reason = if attempt.accepted { "policy accepted, but no command pane could be verified" }
                else if attempt.read_failed { "launch unverified: could not read a valid host guard result" }
                else { "launch unverified: no fresh host guard result" };
            return self.fail_launch(token, reason, None);
        }
        if !self.launch_poll_armed {
            self.launch_poll_armed = true;
            set_timeout(launch::POLL_SECONDS);
        }
        if let Some(home) = &self.host_home {
            if let Some(guard) = agent::guard_path(home).to_str() {
                attempt.read(guard, token);
            }
        }
        false
    }

    fn register_launch(&mut self, token: &str, pid: u32) -> bool {
        let attempt = self.launches.get_mut(token).unwrap();
        attempt.deadline = None;
        let mut info = attempt.info.clone();
        info.pane_id = Some(pid);
        if let Some(exit) = attempt.exited {
            info.status = AgentStatus::Stopped;
            info.exit_code = exit;
            info.last_error = exit.filter(|&c| c != 0).map(|c| format!("Process exited with code {c}"));
        }
        if let Some(a) = self.agents.iter_mut().find(|a| a.id == info.id) {
            if std::mem::take(&mut attempt.rerun_row) {
                // A rename while waiting belongs to the retained row.
                info.name = std::mem::take(&mut a.name);
                *a = info;
                return true;
            }
            // Exit recheck of an already registered command; don't discard
            // newer metadata (e.g. an edit/hook) from the visible row.
            a.status = info.status;
            a.exit_code = info.exit_code;
            a.last_error = info.last_error;
            return true;
        }
        // Only a newly verified interactive launch can resolve this notice.
        // Late outcomes must neither clear nor revive a newer decision.
        if !attempt.restore && !attempt.is_rerun() && matches!(attempt.exited, None | Some(Some(0)))
            && attempt.notice_order >= self.interactive_notice_order
        {
            self.interactive_notice_order = attempt.notice_order;
            self.launch_rejection = None;
        }
        let focus = attempt.focus_at == Some(self.ui_generation) && attempt.exited.is_none()
            && self.wizard.is_none() && self.name_prompt.is_none() && !self.messages_browser.open
            && !self.voice.open && self.relay_state.is_none() && !self.show_help
            && (!attempt.restore || (self.agents.is_empty() && !self.menu_open && !self.show_detail
                && self.focused_agent.is_none() && self.pending_focus_agent.is_none()));
        let recent = (!attempt.restore && attempt.focus_at.is_some()).then(|| info.project_dir.clone());
        let restore = attempt.restore;
        let title = agent::pane_title(&info.name, &info.agent_type, &self.config.agent_types, info.sandbox_level.as_deref(), &info.icon);
        rename_pane_with_id(PaneId::Terminal(pid), &title);
        let index = self.insert_launched_agent(info);
        if focus {
            if restore {
                // Automatic focus must not obscure a refusal or feedback
                // from a user action during the same restore batch.
                let status = self.status_message.take();
                self.focus_agent_by_index(index);
                self.status_message = status;
            } else {
                self.focus_agent_by_index(index);
            }
        }
        if let Some(dir) = recent { self.record_recent_project_dir(&dir); }
        self.sort_agents_by_dir();
        true
    }

    fn fail_launch(&mut self, token: &str, reason: &str, rejection: Option<launch::RejectionKind>) -> bool {
        let rerun = self.launches.get(token).is_some_and(launch::Attempt::is_rerun);
        self.retire_launch(token, reason, rejection, rerun)
    }

    fn retire_launch(&mut self, token: &str, reason: &str, rejection: Option<launch::RejectionKind>, rerun: bool) -> bool {
        let Some(attempt) = self.discard_launch(token) else { return false };
        let rejected = rejection.is_some();
        // Prefix the reason (not a potentially long user-provided name) for
        // narrow compact footers. Strip control characters from host output.
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ")
            .replace(|c: char| c.is_control(), "�");
        let name = attempt.info.name.replace(|c: char| c.is_control(), "�");
        let label = if rerun { "Rerun" } else if attempt.restore { "Restore" } else { "Launch" };
        let status = if rejected { " rejected" } else { "" };
        let message = format!("{label}{status}: {reason} ({name})");
        if rerun {
            if self.rerun_failure.as_ref().is_none_or(|(order, _)| attempt.notice_order >= *order) {
                self.rerun_failure = Some((attempt.notice_order, message));
            }
        } else if attempt.restore {
            self.restore_failures.push((rejected, message));
        } else if rejection == Some(launch::RejectionKind::MountPolicy) {
            if attempt.notice_order >= self.interactive_notice_order {
                if attempt.notice_order == self.launch_notice_order { self.status_message = None; }
                self.interactive_notice_order = attempt.notice_order;
                self.launch_rejection = Some(message);
            }
        } else { self.status_message = Some(message); }
        self.sort_agents_by_dir();
        true
    }

    fn discard_launch(&mut self, token: &str) -> Option<launch::Attempt> {
        let attempt = self.launches.remove(token)?;
        if let Some(index) = self.agents.iter().position(|a| a.id == attempt.info.id) {
            self.agents.remove(index);
            if index < self.selected_index { self.selected_index -= 1; }
            self.selected_index = self.selected_index.min(self.agents.len().saturating_sub(1));
        }
        if self.focused_agent.as_ref() == Some(&attempt.info.id) {
            self.focused_agent = None;
            self.pending_agent_geometry = None;
        }
        if let Some(pid) = attempt.pane.filter(|_| !attempt.closed) { close_terminal_pane(pid); }
        Some(attempt)
    }

    fn restore_failure(&self) -> Option<&str> {
        // A later generic error shouldn't cover a policy rejection in a
        // mixed restore. Reasons survive transient footer status timeouts.
        self.restore_failures.iter().rev().find(|(rejected, _)| *rejected)
            .or_else(|| self.restore_failures.last()).map(|(_, reason)| reason.as_str())
    }

    fn recent_launch_notices(&self) -> [Option<(&str, &'static str)>; 2] {
        let interactive = self.launch_rejection.as_deref().map(|msg| (msg, "Launch refused"));
        let rerun = self.rerun_failure.as_ref().map(|(_, msg)| (msg.as_str(), "Rerun issue"));
        if interactive.is_none() || self.rerun_failure.as_ref().is_some_and(|(order, _)| *order > self.interactive_notice_order) {
            [rerun, interactive]
        } else {
            [interactive, rerun]
        }
    }

    fn footer_status(&self) -> dashboard::Footer<'_> {
        let recent = self.recent_launch_notices().map(|notice| notice.map(|(message, _)| message));
        let mut notices = recent.into_iter().chain([self.restore_failure()]).flatten();
        let durable = notices.clone().next().is_some();
        let primary = self.status_message.as_deref().or_else(|| notices.next()).or(self.config_error.as_deref());
        dashboard::Footer {
            primary,
            additional_notices: std::array::from_fn(|_| notices.next()),
            launch_notice: durable,
        }
    }
}

impl State {
    fn publish_ui(&mut self, force: bool) {
        if self.bar_ids.is_empty() { return; }
        let mut snapshot = attention::Snapshot::from_agents(&self.agents,
            self.focused_agent.as_deref(), &self.config, self.config_error.as_deref());
        snapshot.launch_notice = if let Some((_, label)) = self.recent_launch_notices()[0] {
            Some(label.into())
        } else if self.restore_failures.iter().any(|(rejected, _)| *rejected) {
            Some("Restore refused".into())
        } else if !self.restore_failures.is_empty() {
            Some("Restore issue".into())
        } else { None };
        if self.messages_error.is_some() {
            snapshot.mailbox = "Communication unavailable".into();
        } else if let Some(messages) = &self.messages {
            messages.decorate(&mut snapshot, &self.agents, self.config.messaging_ascii);
        }
        if self.config.voxcode_enabled && self.voice.snapshot.installed {
            snapshot.voice = Some(self.voice.snapshot.indicator());
        }
        snapshot.summary_only = self.statusbar_mode == StatusBarMode::Summary;
        snapshot.agents_only = self.statusbar_mode == StatusBarMode::Agents;
        if !force && self.last_snapshot.as_ref() == Some(&snapshot) { return; }
        if let Ok(payload) = serde_json::to_string(&snapshot) {
            for &id in &self.bar_ids { attention::send(id, attention::SNAPSHOT, &payload); }
            self.last_snapshot = Some(snapshot);
        }
    }

    fn update_bar(&mut self, event: Event) -> bool {
        match event {
            Event::CustomMessage(name, _) if name == "lince-dialog-size" => {
                if let Some(id) = self.controller_id {
                    attention::send(id, "lince-dialog-size", &serde_json::to_string(&self.dialog_size).unwrap());
                }
                false
            }
            Event::ModeUpdate(info) => { self.inherited_style = Some(info.style); true }
            Event::PaneUpdate(manifest) => {
                self.voice.tab = manifest.panes.iter().find(|(_, panes)| panes.iter().any(|p| p.is_plugin && p.id == self.own_id)).map(|(tab, _)| *tab);
                if self.passive_dialog && !self.dialog_open && manifest.panes.values().flatten()
                    .any(|p| p.is_plugin && p.id == self.own_id && !p.is_suppressed) { hide_self(); }
                let id = attention::controller_for(&manifest, self.own_id);
                // Zellij stops delivering pane updates to suppressed plugins.
                // The always-visible status line keeps its hidden controller in sync.
                if self.passive_bar {
                    if let Some(controller) = id {
                        if manifest.panes.values().flatten().any(|p|
                            p.is_plugin && p.id == controller && p.is_suppressed) {
                            if let Ok(payload) = serde_json::to_string(&manifest) {
                                attention::send(controller, "lince-pane-manifest", &payload);
                            }
                        }
                    }
                }
                if self.controller_id != id {
                    self.controller_id = id;
                    self.snapshot = attention::Snapshot::default();
                    if let Some(id) = id { attention::send(id, attention::REFRESH, ""); }
                }
                true
            }
            Event::Timer(_) => {
                self.attention_tick = (self.attention_tick + 1) % 8;
                if self.passive_bar {
                    if let Some(id) = self.controller_id { attention::send(id, "lince-poll-hidden", &self.attention_tick.to_string()); }
                }
                if !self.passive_bar || self.attention_tick == 0 {
                    if let Some(id) = self.controller_id { attention::send(id, attention::REFRESH, ""); }
                }
                set_timeout(if self.passive_bar { 0.75 } else { 5.0 });
                self.passive_bar && self.snapshot.agents.iter().any(|a| a.status == 'R' || a.attention)
            }
            Event::PermissionRequestResult(PermissionStatus::Granted) => {
                if let Some(id) = self.controller_id { attention::send(id, attention::REFRESH, ""); }
                false
            }
            Event::Key(key) if self.passive_dialog => {
                if let Some(id) = self.controller_id {
                    if let Ok(payload) = serde_json::to_string(&key) { attention::send(id, "lince-dialog-key", &payload); }
                }
                true
            }
            Event::Key(key) if key.key_modifiers.is_empty() => {
                if let Some(id) = self.controller_id {
                    match key.bare_key {
                        BareKey::Char(c @ '1'..='9') => attention::send(id, PIPE_FOCUS_AGENT, &c.to_string()),
                        BareKey::Left => attention::send(id, PIPE_CYCLE_AGENT, "prev"),
                        BareKey::Right => attention::send(id, PIPE_CYCLE_AGENT, "next"),
                        BareKey::Char(c @ ('i' | 'n' | 'N')) => attention::send(id, attention::OPEN, &c.to_string()),
                        BareKey::Char('?') => attention::send(id, attention::OPEN, "help"),
                        BareKey::Enter => attention::send(id, attention::OPEN, "menu"),
                        _ => {}
                    }
                }
                false
            }
            _ => false,
        }
    }
}

impl State {
    fn render_controller(&mut self, rows: usize, cols: usize) {
        theme::set(&self.config.theme, self.inherited_style);
        if self.voice.open { self.voice.render(rows, cols, self.config.voxcode_enabled); return; }
        if self.messages_browser.open { self.messages_browser.render(self.messages.as_ref(), rows, cols); return; }
        // If help overlay is active, render it and return
        if self.show_help {
            dashboard::render_help_overlay(rows, cols, self.config.keybinding_style.modifier());
            return;
        }

        // If wizard is active, render the wizard overlay instead of the dashboard
        if let Some(ref wizard) = self.wizard {
            dashboard::render_wizard(
                wizard,
                rows,
                cols,
                &self.config.agent_types,
                &self.config.sandbox_colors,
                self.wizard_quick_start,
            );
            return;
        }

        // Renaming an existing agent is intentionally a small, dedicated form.
        // The regular name prompt is still embedded in the new-agent flow.
        if self.rename_target.is_some() {
            if let Some(prompt) = self.name_prompt.as_ref() {
                dashboard::render_rename_prompt(prompt, rows, cols);
                return;
            }
        }

        let effective_status = self.footer_status();

        let detail_id = if self.show_detail {
            self.agents.get(self.selected_index).map(|a| a.id.as_str())
        } else {
            None
        };

        dashboard::render_dashboard(
            &self.agents,
            self.selected_index,
            self.focused_agent.as_deref(),
            detail_id,
            rows,
            cols,
            effective_status,
            self.name_prompt.as_ref(),
            self.relay_state.as_ref().map(|r| &r.phase),
            &self.config.agent_types,
            &self.config.sandbox_colors,
            if self.has_dialog() { false } else { self.managed_ui || self.config.compact },
            self.info_scroll,
        );
    }
}

impl State {
    fn apply_message_action(&mut self, action: messaging::Action) {
        match action {
            messaging::Action::None => {},
            messaging::Action::Close => { self.menu_open = true; },
            messaging::Action::Rpc(operation, args) => self.messages_browser.command(operation, args),
            messaging::Action::Navigate(instance_id) => {
                let pane = self.messages.as_ref().and_then(|snapshot| snapshot.instances.iter()
                    .find(|instance| instance.id == instance_id && instance.live == 1))
                    .and_then(|instance| instance.pane_ref.parse::<u32>().ok());
                let index = pane.and_then(|pane| self.agents.iter().position(|agent| agent.pane_id == Some(pane)));
                if let Some(index) = index {
                    self.messages_browser.open = false;
                    self.menu_open = false;
                    self.focus_agent_by_index(index);
                } else {
                    self.messages_browser.error = Some("The original instance has closed; no replacement pane was selected".into());
                }
            }
        }
    }

    fn has_dialog(&self) -> bool {
        self.messages_browser.open || self.voice.open || self.menu_open || self.show_detail || self.show_help || self.wizard.is_some()
            || self.name_prompt.is_some() || self.relay_state.is_some()
    }
    fn sync_dialog(&mut self) {
        let Some(id) = self.dialog_id else { return; };
        let frame = if self.has_dialog() {
            let title = if self.messages_browser.open { "LINCE — Conversations" } else if self.voice.open { "LINCE — VoxCode" } else if self.show_help { "LINCE — Help" } else if self.show_detail { "LINCE — Agent info" }
                else if self.rename_target.is_some() && self.name_prompt.is_some() { "LINCE — Rename agent" }
                else if self.wizard.is_some() || self.name_prompt.is_some() { "LINCE — New agent" } else { "LINCE — Agents" };
            Some(render_output::bordered(self.dialog_size.0, self.dialog_size.1, title,
                |rows, cols| self.render_controller(rows, cols)))
        } else { None };
        // A refresh must resend even a closed dialog. Clearing the cached frame
        // would lose the close message when refresh races with Escape.
        if self.dialog_dirty || frame != self.dialog_frame {
            let return_to = if frame.is_none() { self.voice.restore_target.take() } else { None };
            attention::send(id, "lince-dialog-frame", &serde_json::to_string(&(frame.clone(), return_to)).unwrap());
            self.dialog_frame = frame;
            self.dialog_dirty = false;
        }
    }
}

impl State {
    fn open_ui(&mut self, action: &str) {
        self.messages_browser.open = false;
        self.voice.open = false;
        if self.dialog_frame.is_some() {
            if let Some(id) = self.dialog_id { focus_plugin_pane(id, true, false); }
        }
        self.menu_open = false;
        self.show_help = false;
        self.show_detail = false;
        self.wizard = None;
        self.name_prompt = None;
        self.rename_target = None;
        self.relay_state = None;
        if action == "voice" {
            self.voice.open = true;
            self.voice.draft = self.voice.snapshot.settings.clone();
            self.voice.dirty = false;
            self.voice.editing = false;
            self.voice_request(serde_json::json!({"action": "devices"}));
        } else if matches!(action, "i" | "info") {
            if let Some(index) = self.agents.iter().position(|a| Some(&a.id) == self.focused_agent.as_ref()) {
                self.selected_index = index;
            }
            self.show_detail = true;
            self.info_scroll = 0;
        } else if matches!(action, "help" | "?") {
            self.show_help = true;
        } else if matches!(action, "wizard" | "n") {
            self.handle_key(KeyWithModifier::new(BareKey::Char('n')));
        } else if matches!(action, "defaults" | "N") {
            self.handle_key(KeyWithModifier::new(BareKey::Char('N')));
        } else {
            self.menu_open = true;
        }
        // Direct KDL users may not have a passive popup installed.
        if self.dialog_id.is_none() { show_self(false); }
    }

    fn restore_saved_view(&mut self) {
        if !self.managed_ui || !self.sidebar_initialized || self.bar_ids.is_empty() { return; }
        if let Some(view) = self.pending_view.take() {
            self.sidebar_visible = view.sidebar_visible;
            self.statusbar_mode = view.statusbar_mode;
            self.restore_chrome_layout();
        }
    }

    fn refresh_agent_geometry(&mut self) {
        if !self.config.agent_layout.is_tiled() { return; }
        let Some(viewport_id) = self.viewport_id else { return; };
        let Some(viewport) = get_pane_info(PaneId::Terminal(viewport_id)) else { return; };
        if viewport.is_suppressed || viewport.is_floating { return; }
        let rect = pane_manager::Viewport { x: viewport.pane_x, y: viewport.pane_y,
            width: viewport.pane_columns, height: viewport.pane_rows };
        self.config.viewport = Some(rect);
        let Some(pid) = self.focused_agent.as_ref()
            .and_then(|id| self.agents.iter().find(|a| &a.id == id)).and_then(|a| a.pane_id) else { return; };
        let Some(pane) = get_pane_info(PaneId::Terminal(pid)) else { return; };
        // Never trust a queued manifest to reveal or resize an old selection.
        // GetPaneInfo intentionally has no client focus context in Zellij.
        // Query the focused ID separately instead of using its is_focused flag.
        if !pane.is_floating || pane.is_suppressed
            || get_focused_pane_info().map_or(true, |(_, id)| id != PaneId::Terminal(pid)) { return; }
        self.pending_agent_geometry = None;
        if pane.pane_x != rect.x || pane.pane_y != rect.y
            || pane.pane_columns != rect.width || pane.pane_rows != rect.height {
            // Suppressing fixed chrome leaves Zellij's floating viewport stale.
            // Recompute bounds after the layout has settled, before resizing.
            set_selectable(true);
            change_floating_panes_coordinates(vec![(PaneId::Terminal(pid), pane_manager::agent_coordinates(Some(rect), self.config.agent_borderless))]);
        }
    }

    fn poll_hidden_panes(&mut self) {
        if !self.managed_ui || self.sidebar_visible || self.statusbar_mode.visible() || self.hidden_poll_pending { return; }
        // Suppressed plugins receive timers but no PaneUpdate. The CLI queries
        // the live screen, including newly spawned agents not yet known to us.
        self.hidden_poll_pending = true;
        config::run_typed_command_with(&["sh", "-c",
            "zellij -s \"$ZELLIJ_SESSION_NAME\" action list-panes --json --all"], "poll_hidden_panes",
            &[("generation", &self.ui_generation.to_string())]);
    }

    fn restore_chrome_layout(&mut self) {
        self.chrome_restoring = true;
        self.restored_viewport = None;
        self.sidebar_restore_focus = if self.has_dialog() {
            self.dialog_id.map(PaneId::Plugin)
        } else {
            self.focused_agent.as_ref()
                .and_then(|id| self.agents.iter().find(|a| &a.id == id))
                .and_then(|agent| agent.pane_id).map(PaneId::Terminal)
        };
        // The swap template contains both bars. Restore it with all its panes,
        // then suppress whichever surface the user wants hidden.
        show_pane_with_id(PaneId::Plugin(self.own_id), false, false);
        for &id in &self.sidebar_aux { show_pane_with_id(id, false, false); }
        for &id in &self.bar_ids { show_pane_with_id(PaneId::Plugin(id), false, false); }
        focus_plugin_pane(self.own_id, false, false);
        next_swap_layout();
    }

    fn set_statusbar_mode(&mut self, mode: StatusBarMode) {
        self.ui_generation = self.ui_generation.wrapping_add(1);
        let was_visible = self.statusbar_mode.visible();
        self.statusbar_mode = mode;
        if mode.visible() && !was_visible {
            self.restore_chrome_layout();
        } else if !mode.visible() {
            for &id in &self.bar_ids { hide_pane_with_id(PaneId::Plugin(id)); }
            // Suppressing a fixed UI pane does not refresh Zellij's floating
            // viewport. Reasserting selectability recomputes its usable bounds.
            set_selectable(true);
            self.poll_hidden_panes();
        }
    }

    fn set_sidebar_visible(&mut self, visible: bool) {
        self.ui_generation = self.ui_generation.wrapping_add(1);
        self.sidebar_visible = visible;
        if visible {
            self.restore_chrome_layout();
        } else {
            for &id in &self.sidebar_aux { hide_pane_with_id(id); }
            hide_self();
            // Suppressing a fixed UI pane does not refresh Zellij's floating
            // viewport. Reasserting selectability recomputes its usable bounds.
            set_selectable(true);
            self.poll_hidden_panes();
        }
    }

}

#[cfg(test)]
mod managed_ui_tests {
    use super::*;

    #[test]
    fn cancelled_restore_ignores_late_receipts_and_preserves_saved_file() {
        let mut state = State::default();
        let info = dashboard::preview_agent("starting", AgentStatus::Unknown);
        state.launches.insert("cancelled-token".into(), launch::Attempt::new(info, true, 0));
        assert!(state.handle_key(KeyWithModifier::new(BareKey::Char('X'))));
        assert!(state.cancelled_launches_without_pane.contains_key("cancelled-token"));
        assert!(!state.receive_launch_result(&BTreeMap::from([
            (launch::TOKEN.into(), "cancelled-token".into()), ("epoch".into(), "0".into()),
        ]), Some(0), b"{}"));
        assert!(state.agents.is_empty());
        state.save_and_quit();
        assert!(state.status_message.as_deref().unwrap().starts_with("Alt+Q quits without saving"));
    }

    #[test]
    fn rerun_updates_the_manually_moved_row_in_place_after_verification() {
        let mut state = State::default();
        let mut first = dashboard::preview_agent("first", AgentStatus::Stopped);
        first.pane_id = Some(7);
        let second = dashboard::preview_agent("second", AgentStatus::Running);
        state.restore_order = vec![first.id.clone(), second.id.clone()];
        state.agents = vec![first.clone(), second];
        state.move_selected_agent(true);
        state.launches.insert("first-token".into(), launch::Attempt::new(first, true, 0));

        assert!(state.begin_launch_rerun("first-token", 7));
        assert_eq!(state.selected_index, 1);
        assert_eq!(state.agents[1].name, "first");
        assert_eq!(state.agents[1].status, AgentStatus::Stopped);
        state.register_launch("first-token", 7);
        assert_eq!(state.agents[0].name, "second");
        assert_eq!(state.agents[state.selected_index].name, "first");
        assert_eq!(state.agents[1].status, AgentStatus::Unknown);
    }

    #[test]
    fn late_saved_entry_inserts_before_later_entry_without_moving_selection() {
        let mut state = State::default();
        state.manual_agent_order = true;
        state.restore_order = vec!["first".into(), "second".into()];
        let mut first = dashboard::preview_agent("Z first", AgentStatus::Unknown);
        first.id = "first".into();
        let mut second = dashboard::preview_agent("A second", AgentStatus::Unknown);
        second.id = "second".into();
        let mut first = launch::Attempt::new(first, true, 0);
        first.focus_at = None;
        let mut second = launch::Attempt::new(second, true, 0);
        second.focus_at = None;
        second.exit(Some(2));
        state.launches.insert("first-token".into(), first);
        state.launches.insert("second-token".into(), second);

        state.register_launch("second-token", 2);
        assert_eq!(state.agents[0].status, AgentStatus::Stopped);
        state.register_launch("first-token", 1);
        assert_eq!(state.agents[0].id, "first");
        assert_eq!(state.agents[0].status, AgentStatus::Unknown);
        assert_eq!(state.agents[state.selected_index].id, "second");
    }

    #[test]
    fn refused_restore_keeps_the_footer_reason_after_transient_status_clears() {
        let mut state = State::default();
        state.config.compact = true;
        state.focused_agent = Some("different-pane".into());
        let info = dashboard::preview_agent("refused", AgentStatus::Unknown);
        state.launches.insert("token".into(), launch::Attempt::new(info, true, 0));
        assert!(state.fail_launch("token", "mask_mount_points requires bwrap", Some(launch::RejectionKind::MountPolicy)));
        assert!(state.agents.is_empty());
        assert!(state.launches.is_empty());
        assert_eq!(state.focused_agent.as_deref(), Some("different-pane"));
        state.status_message = Some("Later quick-launch feedback".into());
        let frame = render_output::capture(|| state.render_controller(24, 90));
        assert!(frame.contains("Later quick-launch feedback"));
        assert!(!frame.contains("Restore rejected"));
        state.status_message = None;
        let frame = render_output::capture(|| state.render_controller(24, 90));
        assert!(frame.contains("Restore rejected: mask_mount_points requires bwrap"));
        assert!(!frame.contains("Spawned") && !frame.contains("Restored"));
    }

    #[test]
    fn refused_interactive_launch_keeps_its_reason_after_unrelated_feedback() {
        let mut state = State::default();
        state.config.compact = true;
        let info = dashboard::preview_agent("refused", AgentStatus::Unknown);
        state.launches.insert("token".into(), launch::Attempt::new(info, false, 0));
        state.status_message = Some("Opening agent pane…".into());
        assert!(state.fail_launch("token", "mask_mount_points requires bwrap", Some(launch::RejectionKind::MountPolicy)));

        let reason = "Launch rejected: mask_mount_points requires bwrap (refused)";
        assert_eq!(state.footer_status().primary, Some(reason));
        assert!(state.agents.is_empty() && state.restore_failures.is_empty());
        state.status_message = Some("Focused another agent".into());
        assert_eq!(state.footer_status().primary, Some("Focused another agent"));
        state.status_message = None;
        assert_eq!(state.footer_status().primary, Some(reason));
        assert!(state.footer_status().launch_notice);
    }

    fn notice_attempt(state: &mut State, token: &str, order: u64, restore: bool, rerun: bool) {
        let mut info = dashboard::preview_agent(token, AgentStatus::Unknown);
        info.id = token.into();
        let mut attempt = launch::Attempt::new(info, restore, 0);
        if rerun { attempt.rerun(); }
        attempt.focus_at = None;
        attempt.notice_order = order;
        state.launches.insert(token.into(), attempt);
    }

    #[test]
    fn interactive_policy_notice_follows_request_order_across_rejections_and_successes() {
        let mut state = State::default();
        let policy = Some(launch::RejectionKind::MountPolicy);
        notice_attempt(&mut state, "old-success", 1, false, false);
        notice_attempt(&mut state, "old-rejection", 2, false, false);
        notice_attempt(&mut state, "current", 3, false, false);
        notice_attempt(&mut state, "broken-profile", 4, false, false);
        notice_attempt(&mut state, "bad-exit", 5, false, false);
        notice_attempt(&mut state, "late-rejection", 6, false, false);
        notice_attempt(&mut state, "retry", 7, false, false);
        assert!(state.fail_launch("current", "policy issue", policy));
        assert!(state.register_launch("old-success", 1));
        assert!(state.fail_launch("old-rejection", "out of order", policy));
        assert!(state.footer_status().primary.unwrap().contains("policy issue"));

        assert!(state.fail_launch("broken-profile", "missing profile", Some(launch::RejectionKind::Other)));
        assert!(state.footer_status().primary.unwrap().contains("missing profile"));
        state.status_message = None;
        assert!(state.footer_status().primary.unwrap().contains("policy issue"));

        state.launches.get_mut("bad-exit").unwrap().exit(Some(7));
        assert!(state.register_launch("bad-exit", 2));
        assert!(state.footer_status().primary.unwrap().contains("policy issue"));
        assert!(state.register_launch("retry", 3));
        assert!(state.footer_status().primary.is_none());
        assert!(state.fail_launch("late-rejection", "late", policy));
        assert!(state.footer_status().primary.is_none());
    }

    #[test]
    fn full_agents_shows_restore_and_both_interactive_notices_in_request_order() {
        let mut state = State::default();
        let policy = Some(launch::RejectionKind::MountPolicy);
        notice_attempt(&mut state, "saved", 0, true, false);
        notice_attempt(&mut state, "manual", 1, false, false);
        notice_attempt(&mut state, "old-rerun", 2, true, true);
        notice_attempt(&mut state, "new-rerun", 3, true, true);
        assert!(state.fail_launch("saved", "original restore reason", policy));
        assert!(state.fail_launch("new-rerun", "new rerun reason", None));
        assert!(state.fail_launch("old-rerun", "out of order", None));
        assert!(state.fail_launch("manual", "older policy reason", policy));
        assert_eq!(state.recent_launch_notices()[0].unwrap().1, "Rerun issue");
        assert!(state.footer_status().primary.unwrap().contains("new rerun reason"));

        state.menu_open = true;
        state.status_message = Some("Focused another agent".into());
        let frame = render_output::capture(|| state.render_controller(24, 80));
        let markers = ["Focused another agent", "new rerun reason", "older policy reason", "original restore reason"];
        let positions = markers.map(|message| frame.find(message).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));

        notice_attempt(&mut state, "new-manual", 4, false, false);
        state.status_message = None;
        assert!(state.fail_launch("new-manual", "newer policy reason", policy));
        assert_eq!(state.recent_launch_notices()[0].unwrap().1, "Launch refused");
        assert!(state.footer_status().primary.unwrap().contains("newer policy reason"));
    }

    #[test]
    fn repeated_permission_cwd_reply_does_not_restart_initialization() {
        let mut state = State::default();
        state.launch_dir = Some("/already-initialized".into());
        state.next_agent_id = 7;
        let context = std::collections::BTreeMap::from([
            (config::CMD_TYPE_KEY.to_owned(), CMD_GET_CWD.to_owned()),
        ]);
        state.update(Event::RunCommandResult(Some(0), b"/duplicate-home\0/duplicate-reply\n".to_vec(), vec![], context));
        assert_eq!(state.launch_dir.as_deref(), Some("/already-initialized"));
        assert!(!state.voice.pending);
        assert_eq!(state.next_agent_id, 7);
    }
    fn controller() -> State {
        let mut state = State::default();
        state.managed_ui = true;
        state.dialog_id = Some(99);
        state.config.agent_types = config::embedded_agent_types().clone();
        state.config.compact = true;
        state.agents = vec![dashboard::preview_agent("first-agent", types::AgentStatus::Running),
            dashboard::preview_agent("second-agent", types::AgentStatus::WaitingForInput)];
        state
    }
    #[test]
    fn agent_moves_preserve_identity_across_directories_and_reset_to_default() {
        let mut state = controller();
        state.agents[1].project_dir = "/other/project".into();
        state.focused_agent = Some("first-agent".into());
        state.handle_key(KeyWithModifier::new(BareKey::Char('J')));
        assert_eq!(state.selected_index, 1);
        assert_eq!(state.agents[1].id, "first-agent");
        assert_eq!(state.focused_agent.as_deref(), Some("first-agent"));
        assert!(state.manual_agent_order);

        // Renaming and adding agents must not undo the user's arrangement.
        state.agents[1].name = "aaa-renamed".into();
        state.agents.push(dashboard::preview_agent("aaa-new", AgentStatus::Running));
        state.sort_agents_by_dir();
        assert_eq!(state.agents[1].id, "first-agent");
        assert_eq!(state.agents[2].id, "aaa-new");

        state.handle_key(KeyWithModifier::new(BareKey::Char('K')));
        assert_eq!(state.selected_index, 0);
        assert_eq!(state.agents[0].id, "first-agent");
        state.handle_key(KeyWithModifier::new(BareKey::Char('a')));
        assert!(!state.manual_agent_order);
        assert_eq!(state.agents.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["second-agent", "aaa-new", "first-agent"]);
        assert_eq!(state.selected_index, 2);
    }

    #[test]
    fn agent_moves_at_boundaries_do_not_wrap_or_enable_manual_order() {
        let mut state = State::default();
        for names in [vec![], vec!["one"], vec!["one", "two"]] {
            state.agents = names.iter().map(|name| dashboard::preview_agent(name, AgentStatus::Running)).collect();
            state.selected_index = 0;
            state.move_selected_agent(false);
            assert_eq!(state.selected_index, 0);
            state.selected_index = state.agents.len().saturating_sub(1);
            state.move_selected_agent(true);
            assert_eq!(state.selected_index, state.agents.len().saturating_sub(1));
            assert!(!state.manual_agent_order);
            assert_eq!(state.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), names);
        }
    }

    #[test]
    fn global_kill_removes_the_focused_agent_and_selects_its_successor() {
        let mut state = controller();
        state.agents.push(dashboard::preview_agent("third-agent", AgentStatus::Running));
        state.focused_agent = Some("first-agent".into());
        state.selected_index = 0;

        state.kill_selected_agent(true);

        assert_eq!(state.agents.iter().map(|agent| agent.id.as_str()).collect::<Vec<_>>(),
            vec!["second-agent", "third-agent"]);
        assert_eq!(state.selected_index, 0);
        assert_eq!(state.pending_focus_agent.as_deref(), Some("second-agent"));
        assert!(state.focused_agent.is_none());
    }

    #[test]
    fn startup_focus_queues_the_first_agent_until_its_pane_is_available() {
        let mut state = controller();
        state.selected_index = 1;

        state.focus_agent_by_index(0);

        assert_eq!(state.selected_index, 0);
        assert_eq!(state.pending_focus_agent.as_deref(), Some("first-agent"));
    }

    #[test]
    fn global_rename_targets_the_focused_agent() {
        let mut state = controller();
        state.focused_agent = Some("second-agent".into());
        let selected = state.agents.iter().position(|agent| agent.id == "second-agent").unwrap();
        state.selected_index = selected;
        state.open_rename_selected();

        assert_eq!(state.rename_target.as_deref(), Some("second-agent"));
        assert_eq!(state.name_prompt.as_ref().map(|prompt| prompt.default_name.as_str()), Some("second-agent"));
        assert_eq!(state.name_prompt.as_ref().map(|prompt| prompt.label), Some("Rename"));
        assert!(!state.menu_open);
        let frame = render_output::capture(|| state.render_controller(12, 60));
        assert!(frame.contains("Rename agent"));
        assert!(frame.contains("Name:"));
        assert!(!frame.contains("first-agent"));
    }

    #[test]
    fn saved_manual_order_survives_reload_and_sort() {
        let mut state = controller();
        state.move_selected_agent(true);
        let saved = types::SavedState {
            version: 3, manual_agent_order: state.manual_agent_order,
            agents: state.agents.iter().map(SavedAgentInfo::from).collect(),
            next_agent_id: 2, session_defaults: None, view: None,
        };
        let loaded = state_file::parse_loaded_state(&serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut restored = State::default();
        restored.manual_agent_order = loaded.manual_agent_order;
        restored.agents = loaded.agents.iter()
            .map(|a| dashboard::preview_agent(&a.name, AgentStatus::Running)).collect();
        restored.sort_agents_by_dir();
        assert_eq!(restored.agents[0].name, "second-agent");
        assert_eq!(restored.agents[1].name, "first-agent");
    }

    #[test]
    fn global_list_is_full_and_info_targets_the_focused_agent() {
        let mut state = controller();
        state.open_ui("menu");
        let frame = render_output::capture(|| state.render_controller(20, 100));
        assert!(frame.contains("first-agent"));
        assert!(!state.handle_key(KeyWithModifier::new(BareKey::Char('d'))));
        assert!(state.config.compact);
        state.focused_agent = Some("second-agent".into());
        state.open_ui("info");
        assert_eq!(state.selected_index, 1);
        assert!(state.show_detail && !state.menu_open);
        state.open_ui("help");
        assert!(state.show_help && !state.show_detail);
    }
    #[test]
    fn wizard_and_defaults_shortcuts_follow_the_documented_case() {
        let mut state = controller();
        state.open_ui("wizard");
        assert!(state.wizard.is_some());
        state.handle_key(KeyWithModifier::new(BareKey::Char('N')));
        assert!(state.wizard.is_none() && state.name_prompt.is_some());
        state.open_ui("wizard");
        state.wizard.as_mut().unwrap().step = WizardStep::Name;
        state.wizard_quick_start = false;
        state.handle_key(KeyWithModifier::new(BareKey::Char('N')));
        assert_eq!(state.wizard.as_ref().unwrap().name, "N");
        assert!(state.name_prompt.is_none());

        let mut direct_wizard = controller();
        direct_wizard.handle_key(KeyWithModifier::new(BareKey::Char('n')));
        assert!(direct_wizard.wizard.is_some() && direct_wizard.name_prompt.is_none());
        let mut direct_defaults = controller();
        direct_defaults.handle_key(KeyWithModifier::new(BareKey::Char('N')));
        assert!(direct_defaults.wizard.is_none() && direct_defaults.name_prompt.is_some());
        let mut global_defaults = controller();
        global_defaults.open_ui("defaults");
        assert!(global_defaults.wizard.is_none() && global_defaults.name_prompt.is_some());
    }

    #[test]
    fn quit_without_saving_is_global_only() {
        let mut state = controller();
        state.launch_dir = Some("/tmp/project".into());
        assert!(!state.handle_key(KeyWithModifier::new(BareKey::Char('Q'))));
        assert!(state.status_message.is_none());
        assert!(state.pipe(PipeMessage::new(PipeSource::Keybind, "lince-quit", &None, &None, false)));
    }

    #[test]
    fn project_directory_input_and_recents_share_keyboard_focus() {
        let mut state = controller();
        state.recent_project_dirs = vec!["/work/alpha".into(), "/work/beta".into()];
        state.open_ui("wizard");
        let wizard = state.wizard.as_mut().unwrap();
        wizard.step = WizardStep::ProjectDir;
        wizard.project_dir = "/work".into();
        assert_eq!(wizard.project_dir_mode, ProjectDirMode::Input);

        state.handle_key(KeyWithModifier::new(BareKey::Down));
        assert_eq!(state.wizard.as_ref().unwrap().project_dir_mode, ProjectDirMode::List);
        state.handle_key(KeyWithModifier::new(BareKey::Char('x')));
        let wizard = state.wizard.as_ref().unwrap();
        assert_eq!(wizard.project_dir_mode, ProjectDirMode::Input);
        assert_eq!(wizard.project_dir, "/workx");
        assert_eq!(wizard.project_dir_filter, "/workx");
    }
}

impl State {
    fn voice_current_tab(&self) -> bool {
        get_focused_pane_info().map_or(false, |(tab, _)| self.voice.tab == Some(tab))
    }
    fn remember_voice_target(&mut self) {
        if self.voice.restore_target.is_some() { return; }
        if !self.voice_current_tab() { return; }
        if let Ok((_, PaneId::Terminal(id))) = get_focused_pane_info() {
            if get_pane_info(PaneId::Terminal(id)).map_or(false, |p| !p.is_suppressed) {
                self.voice.target = Some(id);
            }
        }
    }
    fn deliver_voice_text(&mut self, event: &voice::TextEvent) -> bool {
        let Some(id) = (if event.pinned { event.target } else { self.voice.target }) else {
            self.voice.snapshot.error = "Focus a visible agent or shell before inserting text".into();
            return false;
        };
        if get_pane_info(PaneId::Terminal(id)).map_or(true, |p| (!event.pinned && p.is_suppressed) || p.exited) {
            self.voice.snapshot.error = if event.pinned {
                "PTT target was closed; transcription retained and not redirected".into()
            } else {
                "Voice target was closed or hidden; focus a terminal and try again".into()
            };
            return false;
        }
        if let Some((payload, enter)) = voice::voice_delivery(&event.text, event.submit) {
            write_chars_to_pane_id(&payload, PaneId::Terminal(id));
            if let Some(bytes) = enter {
                write_to_pane_id(bytes, PaneId::Terminal(id));
            }
        }
        true
    }
    fn voice_request(&mut self, request: serde_json::Value) {
        if self.voice.pending {
            if request["action"] != "status" { self.voice.queue.push_back(request); }
            return;
        }
        let mut request = request;
        request["ack"] = self.voice.ack.into();
        self.voice.pending = true;
        config::run_typed_command(&["sh", "-c", "exec lince-voice \"$@\"", "sh", "--controller", &self.own_id.to_string(),
            "--request", &request.to_string()], "voice");
    }
    fn voice_response(&mut self, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> bool {
        let before = self.voice.snapshot.clone();
        self.voice.pending = false;
        if code == Some(0) {
            match serde_json::from_slice::<voice::Snapshot>(stdout) {
                Ok(snapshot) => {
                    if !self.voice.dirty { self.voice.draft = snapshot.settings.clone(); }
                    self.voice.snapshot = snapshot;
                    if !self.voice.snapshot.events.is_empty() { self.remember_voice_target(); }
                    for event in std::mem::take(&mut self.voice.snapshot.events) {
                        if event.sequence > self.voice.ack {
                            if !self.deliver_voice_text(&event) { break; }
                            self.voice.ack = event.sequence;
                        }
                    }

                }
                Err(e) => self.voice.snapshot.error = format!("Invalid voice response: {e}"),
            }
        } else {
            self.voice.snapshot.error = format!("Voice adapter unavailable: {}{}",
                String::from_utf8_lossy(stdout), String::from_utf8_lossy(stderr));
        }
        if !self.voice.snapshot.error.is_empty() && self.voice.snapshot.error != self.voice.error_seen {
            self.voice.queue.clear();
            self.voice.error_seen = self.voice.snapshot.error.clone();
            if self.config.voxcode_enabled && (self.voice.snapshot.installed || self.voice.open) { self.open_ui("voice"); }
        } else if self.voice.snapshot.error.is_empty() { self.voice.error_seen.clear(); }
        if let Some(request) = self.voice.queue.pop_front() { self.voice_request(request); }
        else if self.voice.snapshot.installed && self.config.voxcode_enabled
            && (self.voice.snapshot.active() || self.voice.open) {
            // Separate subsecond timer: do not run agent/config polling at meter frequency.
            self.schedule_voice_poll();
        }
        self.voice.snapshot != before
    }
    fn handle_voice_key(&mut self, key: KeyWithModifier) -> bool {
        if self.voice.edit_key(&key) { return true; }
        if !key.key_modifiers.is_empty() { return false; }
        match key.bare_key {
            BareKey::Esc => {
                self.voice.open = false;
                self.voice.restore_target = self.voice.target;
            }
            BareKey::Char('s') => {
                self.voice.dirty = false;
                self.voice_request(serde_json::json!({"action": "save", "settings": self.voice.draft}));
            }
            BareKey::Char('a') if self.config.voxcode_enabled => {
                if self.voice.dirty || !self.voice.snapshot.settings.configured {
                    self.voice.dirty = false;
                    self.voice_request(serde_json::json!({"action": "save", "settings": self.voice.draft}));
                }
                self.voice_request(serde_json::json!({"action": "start"}));
            }
            BareKey::Char('m') => self.voice_request(serde_json::json!({"action": "mute"})),
            BareKey::Char('x') => self.voice_request(serde_json::json!({"action": "stop"})),
            BareKey::Char('i') => self.voice_request(serde_json::json!({"action": "send"})),
            BareKey::Char('c') => self.voice_request(serde_json::json!({"action": "clear"})),
            BareKey::Char('r') => self.voice_request(serde_json::json!({"action": "devices"})),
            _ => (),
        }
        true
    }
    fn schedule_voice_poll(&mut self) {
        if !self.voice.poll_armed {
            self.voice.poll_armed = true;
            set_timeout(0.25);
        }
    }
    fn voice_quit(&mut self) {
        config::run_typed_command(&["sh", "-c", "exec lince-voice \"$@\"", "sh", "--controller", &self.own_id.to_string(),
            "--request", "{\"action\":\"shutdown\"}"], "voice_quit");
    }
}
