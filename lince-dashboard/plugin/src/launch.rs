//! Correlation for dashboard command panes. A pane token is immutable;
//! Zellij reuses it on Enter/rerun, but the host issues a new execution ID.
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use serde::Deserialize;
use zellij_tile::prelude::*;

use crate::types::AgentInfo;

pub const TOKEN: &str = "lince-launch-token";
pub const READ: &str = "dashboard_launch_read";
pub const POLL_SECONDS: f64 = 0.8;
const DEADLINE: Duration = Duration::from_secs(8);
const INIT_FAILED_EXIT: i32 = 105; // lince-dashboard-guard, before exec

#[derive(Debug, PartialEq, Eq)]
pub enum PaneExit {
    Recorded,
    Retire { rerun: bool, before_rerun_event: bool },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RejectionKind {
    MountPolicy,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Decision {
    Accepted,
    Rejected { reason: String, #[serde(default)] reason_kind: RejectionKind },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AgentStatus;

    const FIRST: &str = "11111111111111111111111111111111";
    const SECOND: &str = "22222222222222222222222222222222";

    fn attempt() -> Attempt {
        Attempt::new(crate::dashboard::preview_agent("same name", AgentStatus::Unknown), true, 0)
    }

    fn reply(a: &mut Attempt, id: &str, token: &str, generation: Option<u64>, reject: bool) -> Option<Decision> {
        let mut json = serde_json::json!({"token": token, "execution": id, "status": "accepted"});
        if let Some(generation) = generation { json["generation"] = generation.into(); }
        if reject {
            json["status"] = "rejected".into();
            json["reason"] = "mask_mount_points requires bwrap".into();
        }
        a.reading = true;
        a.receive("pane-token", a.read_epoch, Some(0), json.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn optional_reason_kind_keeps_old_and_future_receipts_usable() {
        for (kind, expected) in [(None, RejectionKind::Other), (Some("future_kind"), RejectionKind::Other),
                                 (Some("mount_policy"), RejectionKind::MountPolicy)] {
            let mut json = serde_json::json!({"status": "rejected", "reason": "arbitrary diagnostic"});
            if let Some(kind) = kind { json["reason_kind"] = kind.into(); }
            assert_eq!(serde_json::from_value::<Decision>(json).unwrap(), Decision::Rejected {
                reason: "arbitrary diagnostic".into(), reason_kind: expected,
            });
        }
    }

    #[test]
    fn rerun_discards_old_callbacks_and_old_receipts_even_if_read_again() {
        let mut a = attempt();
        assert!(a.bind(7));
        assert!(!a.bind(8));
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), Some(Decision::Accepted));
        let old_epoch = a.read_epoch;
        a.rerun();
        a.reading = true;
        assert_eq!(a.receive("pane-token", old_epoch, Some(127), b""), Ok(None));
        assert!(a.reading, "a late callback must not consume the new read");
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), None);
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(2), false), None);
        assert_eq!(reply(&mut a, SECOND, "concurrent-token", Some(2), false), None);
        assert!(matches!(reply(&mut a, SECOND, "pane-token", Some(2), true), Some(Decision::Rejected { .. })));
    }

    #[test]
    fn fast_rerun_is_correlated_even_when_no_predecessor_receipt_was_observed() {
        let mut a = attempt();
        // A callback can see the new receipt before Zellij sends CommandPaneReRun.
        assert_eq!(reply(&mut a, SECOND, "pane-token", Some(2), true), None);
        a.rerun();
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), None);
        assert_eq!(reply(&mut a, FIRST, "pane-token", None, false), None);
        assert_eq!(reply(&mut a, SECOND, "pane-token", Some(2), false), Some(Decision::Accepted));
    }

    #[test]
    fn terminal_recheck_accepts_a_replacement_rejection_only_for_the_same_execution() {
        let mut a = attempt();
        // A v1 reader without ordinals can still verify a never-used token.
        assert_eq!(reply(&mut a, FIRST, "pane-token", None, false), Some(Decision::Accepted));
        a.exit(Some(1));
        assert_eq!(reply(&mut a, SECOND, "pane-token", Some(1), false), None);
        assert!(matches!(reply(&mut a, FIRST, "pane-token", Some(1), true), Some(Decision::Rejected { .. })));
    }

    #[test]
    fn init_failure_retires_in_either_event_order_but_confirmed_agent_exit_does_not() {
        let mut initial = attempt();
        assert_eq!(initial.pane_exit(Some(INIT_FAILED_EXIT)), PaneExit::Retire { rerun: false, before_rerun_event: false });
        for rerun_event_first in [false, true] {
            let mut a = attempt();
            assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), Some(Decision::Accepted));
            // Screen state can expose the real agent exit before the event.
            a.exit(Some(INIT_FAILED_EXIT));
            assert_eq!(a.pane_exit(Some(INIT_FAILED_EXIT)), PaneExit::Recorded);
            if rerun_event_first { a.rerun(); }
            assert_eq!(a.pane_exit(Some(INIT_FAILED_EXIT)),
                PaneExit::Retire { rerun: true, before_rerun_event: !rerun_event_first });
        }
    }

    #[test]
    fn a_live_pane_extends_waiting_but_an_exit_keeps_a_bounded_deadline() {
        let mut a = attempt();
        let past_initial_deadline = a.deadline.unwrap() + Duration::from_secs(1);
        assert!(!a.expired(past_initial_deadline, true));
        assert!(!a.accepted);
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), Some(Decision::Accepted));
        a.exit(Some(0));
        let terminal_deadline = a.deadline.unwrap();
        assert!(!a.expired(terminal_deadline - Duration::from_secs(1), false));
        assert!(a.expired(terminal_deadline, true), "a stale live snapshot must not ignore a recorded exit");
    }

    #[test]
    fn cancellation_excludes_confirmed_finishing_generations() {
        let mut a = attempt();
        assert!(a.can_cancel());
        assert_eq!(reply(&mut a, FIRST, "pane-token", Some(1), false), Some(Decision::Accepted));
        a.exit(Some(0));
        assert!(a.deadline.is_some() && !a.accepted);
        assert!(!a.can_cancel());
        a.rerun();
        assert!(a.can_cancel());
    }
}

#[derive(Deserialize)]
struct Receipt {
    token: String,
    execution: String,
    generation: Option<u64>,
    #[serde(flatten)]
    decision: Decision,
}

pub struct Attempt {
    pub info: AgentInfo,
    pub pane: Option<u32>,
    pub restore: bool,
    pub focus_at: Option<u64>,
    pub notice_order: u64,
    pub exited: Option<Option<i32>>,
    exit_event_seen: bool,
    pub closed: bool,
    pub deadline: Option<Instant>,
    pub accepted: bool,
    /// The previous execution's stopped row still occupies its list slot.
    pub rerun_row: bool,
    read_epoch: u64,
    reading: bool,
    next_read: Instant,
    execution: Option<String>,
    older_executions: HashSet<String>,
    generation: u64,
    pub read_failed: bool,
}

impl Attempt {
    pub fn new(info: AgentInfo, restore: bool, focus_at: u64) -> Self {
        Self {
            info, pane: None, restore, focus_at: Some(focus_at), notice_order: 0,
            exited: None, exit_event_seen: false, closed: false,
            deadline: Some(Instant::now() + DEADLINE), accepted: false, rerun_row: false, read_epoch: 0,
            reading: false, next_read: Instant::now(), execution: None, older_executions: HashSet::new(), generation: 1,
            read_failed: false,
        }
    }

    pub fn bind(&mut self, pane: u32) -> bool {
        if self.pane.is_some_and(|old| old != pane) { return false; }
        self.pane = Some(pane);
        true
    }

    fn invalidate_read(&mut self) {
        self.read_epoch += 1;
        self.reading = false;
        self.next_read = Instant::now();
        self.accepted = false;
        self.read_failed = false;
    }

    pub fn rerun(&mut self) {
        self.generation += 1;
        if let Some(execution) = self.execution.take() {
            self.older_executions.insert(execution);
        }
        self.invalidate_read();
        self.focus_at = None;
        self.exited = None;
        self.exit_event_seen = false;
        self.deadline = Some(Instant::now() + DEADLINE);
    }

    pub fn is_rerun(&self) -> bool {
        self.generation > 1
    }

    pub fn can_cancel(&self) -> bool {
        // `execution` stays set through a final recheck, even though
        // invalidating the pending read clears `accepted`.
        self.deadline.is_some() && self.execution.is_none()
    }

    pub fn pane_exit(&mut self, code: Option<i32>) -> PaneExit {
        // Zellij sends Exited before holding the pane for Enter, but the next
        // Exited can beat ReRun. A second exit event therefore cannot be for
        // the confirmed execution, even when the old receipt is intact.
        if code == Some(INIT_FAILED_EXIT) && (self.exit_event_seen || self.execution.is_none()) {
            return PaneExit::Retire { rerun: self.exit_event_seen || self.is_rerun(), before_rerun_event: self.exit_event_seen };
        }
        self.exit_event_seen = true;
        self.exit(code);
        PaneExit::Recorded
    }

    pub fn exit(&mut self, code: Option<i32>) {
        if self.exited.is_some() { return; }
        self.exited = Some(code);
        // An immediate exec error can replace an accepted receipt with a
        // rejection with the same ID. Read again after exit, even for a row.
        self.invalidate_read();
        self.deadline = Some(Instant::now() + DEADLINE);
    }

    pub fn expired(&mut self, now: Instant, pane_live: bool) -> bool {
        let Some(deadline) = self.deadline else { return false };
        if pane_live && self.exited.is_none() && !self.closed {
            // Setup (e.g. synchronous snapshots) can take arbitrarily long.
            // A live pane keeps the attempt pending, not policy-accepted.
            self.deadline = Some(now + DEADLINE);
            false
        } else {
            now >= deadline
        }
    }

    pub fn read(&mut self, guard: &str, token: &str) {
        let now = Instant::now();
        if self.reading || self.accepted || self.deadline.is_none() || now < self.next_read { return; }
        self.reading = true;
        self.read_epoch += 1;
        self.next_read = now + Duration::from_secs_f64(POLL_SECONDS);
        let context = BTreeMap::from([
            (crate::config::CMD_TYPE_KEY.into(), READ.into()),
            (TOKEN.into(), token.into()),
            ("epoch".into(), self.read_epoch.to_string()),
        ]);
        // Positional args keep paths/token literal. The shell supplies an
        // unambiguous 126/127 when the installed guard cannot be executed.
        run_command(&["sh", "-c", "exec \"$1\" read \"$2\"", "lince-launch-read", guard, token], context);
    }

    pub fn receive(&mut self, token: &str, epoch: u64, code: Option<i32>, output: &[u8]) -> Result<Option<Decision>, ()> {
        if epoch != self.read_epoch || !self.reading || self.deadline.is_none() {
            return Ok(None);
        }
        self.reading = false;
        match code {
            Some(126 | 127) => return Err(()), // helper or interpreter unavailable
            Some(3) => return Ok(None),
            Some(0) => {},
            _ => {
                self.read_failed = true;
                return Ok(None);
            }
        }
        let Ok(receipt) = serde_json::from_slice::<Receipt>(output) else {
            self.read_failed = true;
            return Ok(None);
        };
        if receipt.token != token || receipt.execution.len() != 32
            || !receipt.execution.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            self.read_failed = true;
            return Ok(None);
        }
        // Match the ordinal on both sides, even if the previous receipt
        // was never read. An old guard is usable only for a fresh token.
        if receipt.generation.unwrap_or(1) != self.generation || self.older_executions.contains(&receipt.execution)
            || self.execution.as_ref().is_some_and(|seen| *seen != receipt.execution)
        {
            return Ok(None);
        }
        self.execution = Some(receipt.execution);
        Ok(Some(receipt.decision))
    }
}
