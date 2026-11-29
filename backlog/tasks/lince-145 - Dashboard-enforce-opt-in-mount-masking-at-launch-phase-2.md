---
id: LINCE-145
title: 'Dashboard: enforce opt-in mount masking at launch (phase 2)'
status: Done
assignee:
  - '@codex'
created_date: '2026-11-26 22:43'
updated_date: '2026-11-27 10:12'
labels: []
dependencies: []
references:
  - 'https://github.com/RisorseArtificiali/lince/issues/400'
  - 'https://github.com/RisorseArtificiali/lince/pull/398'
  - 'https://github.com/RisorseArtificiali/lince/issues/399'
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Complete Phase 2 of the mount-masking PRD. Phase 1 (PR #398, merged at d8d6508) enforces the global policy only for direct agent-sandbox bwrap run/learn. Dashboard-managed starts must preserve project access and sibling masking and report refusals accurately. Seatbelt enforcement belongs to #399; alias discovery, future mounts, and new dashboard learn UX are out of scope.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 With no configured list, existing dashboard launches behave as before. Global Config v2 wins over legacy even when empty; invalid v2 does not fall back.
- [x] #2 Wizard, quick spawn, and saved-session restore read the current policy at each start. Already-running agents retain their own filesystem view.
- [x] #3 Every available dashboard bwrap level preserves workdir read/write and hides sibling data through the configured paths. Direct learn remains covered.
- [x] #4 Unsupported backends are rejected with a visible reason and are never reported as spawned. Both local config formats are checked at dashboard launch dir and agent workdir even when the local list is empty.
- [x] #5 The runner pane shows requested paths, the re-exposed workdir, unmounted paths, and active experimental overrides, without claiming alias or override guarantees.
- [x] #6 Real dashboard integration tests and user documentation cover activation, reload, refusals, runner summary, and v1 limitations.
<!-- AC:END -->

## Implementation Plan

<!-- SECTION:PLAN:BEGIN -->
Approved slice: add and run a focused integration test, without implementing the enforcement change. Start the real dashboard WASM and repository agent-sandbox in isolated Zellij sessions, restoring one harmless agent from saved state with distinct dashboard/agent directories. Prove normal bwrap preserves the project, hides a sibling and writes a host marker with the opt-in list. Compare backend None with and without that list: assert no marker plus an explicit policy/backend reason in the dashboard and no success count. Run both controls and capture the expected failing assertion on the pre-implementation baseline.

2026-11-27: approved implementation slice after RED. Implement a versioned dashboard-shipped host dispatch guard using the Phase 1 reader; guard authorizes only at execution with both roots, separate from cached lince-config. A compatible typed runner route owns masking and actual backend refusal, while unknown/legacy/direct routes require an empty valid policy. Install host artifacts before the WASM, preserving standalone empty-policy starts. Correlate outcomes in the restore UI, display refusals without a live row or success count, and verify all three real restore cases plus policy and packaging checks. Implementation starts with shared launcher and runner contract, then UI and integration.

2026-11-27: continue the remaining Phase 2 slice. Task 3 exercises actual wizard and quick-spawn launch/reload, both local roots, bwrap levels and visible refusals while confirming already-running agents retain their view. Task 4 adds the runner summary from the actual policy decision (requested paths, writable project, unmounted and experimental overrides), verifies terminal output and refreshes user/config docs. Keep release criteria scoped to verified Linux and Phase 1 learn, with Seatbelt support separate. Run the locked WASM build, private mount suites, focused Zellij and appropriate unit/docs checks; log unrelated baseline smoke failure distinctly.
<!-- SECTION:PLAN:END -->

## Implementation Notes

<!-- SECTION:NOTES:BEGIN -->
Preparation (2026-11-26): draft in ../.reviews/plans/2026-11-26-mount-masking-dashboard-phase-2.md relative to repo root, branch feat/mount-masking-dashboard at d8d6508. Phase 1: 58 unit tests and real private-mount gate pass; offline WASM builds. Baseline Zellij minimal UI smoke timed out waiting for the dialog to hide, after launch of restored fixtures. First checkpoint: confirm route classification and a per-attempt launch result with a focused disposable-session probe; record the approved implementation plan before coding.

Checkpoint 1 spike: verified Zellij runtime 0.45.1 with SDK 0.44. Two panes with the same display name have correctly correlated open/exit contexts including immediate refusal. Native rerun reuses pane ID and original context; its result must have a fresh execution identity. A temporary fixture proved structured reason round-trip via host read and RunCommandResult; policy enforcement, production result location and deployment/version-skew contract are still open. Route audit: synthesized bwrap is unpinned, Seatbelt is pinned, Nono/None skip the runner; shipped sandboxed static templates use agent-sandbox run; legacy executable is configurable. See the checkpoint evidence in the local plan.

2026-11-27, focused integration regression added: python3 lince-dashboard/tests/check-mount-masking.py. Real Zellij saved-session restore, real agent-sandbox and tmpfs fixture, distinct launch/project directories. On the unchanged dashboard WASM: PASS bwrap (read/write project, sibling hidden), PASS no-opt-in (backend none reads sibling), expected FAIL rejected (backend none runs with active legacy mount policy, and footer says Restored 1 agents). The test requires a visible policy/backend refusal, no agent marker and no success message to pass. No feature acceptance criteria checked yet; the next implementation slice is the per-launch policy guard and outcome reporting.

Subagent checks (read-only): dashboard standalone and dashboard-first upgrades require a dashboard-shipped host guard that reuses the Phase 1 reader; stage the guard before the WASM and explicitly handle older/missing runner compatibility. UI: correlate per-execution results, keep a refusal visible in the controller, and do not count rejected restores. Proposed implementation slice is documented in the local plan, section Proposed first implementation slice after RED; currently the approved and executed plan is the regression-test slice.

2026-11-27: approved restore implementation slice complete and review findings resolved. Dashboard-shipped host guard applies the Phase 1 policy at execution, with both roots; native pane reruns get fresh decisions. Active policy + unsupported backend restores report a refusal without starting or counting the agent, including in the minimal preset. Empty policy and real bwrap controls pass. Verification: locked WASM build, 133 Rust tests (1 ignored), all 14 real Zellij mount-masking integration cases (re-run by controller), Phase 1 namespace gate and relevant host/installer/policy suites. Broad UI smoke remains non-green at the pre-existing minimal preset dialog timeout. Remaining: focused wizard/quick-spawn and configuration-change coverage, runner summary, documentation/release validation. LINCE-145 remains In Progress; no full-phase acceptance criteria checked.

Final independent review and scoped follow-up complete. Confirmed configured-path and symlink visibility with active and empty policy, all four successfully requested launches in the live reload test registered and focusable, and all four restored bwrap levels registered, focusable and included in Save and Quit. A separate quick recovery case checks a named live pane and refusal clearing rather than duplicating the focus assertion. Broader pre-existing minimal popup timeout, baseline shipped-config/X11 test failures and missing NumPy voice dependency are recorded in the reports. No staging, commits, or upstream publication.
<!-- SECTION:NOTES:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
Dashboard-managed wizard, quick-spawn, restore and rerun attempts now enforce current global mount policy in the host at each execution. An unsupported or invalid launch never counts as started; refusals stay visible. bwrap preserves the writable project and reports requested mount paths, unmounted points and applicable experimental overrides in the runner pane. Running agents keep their original view. Updated dashboard, sandbox and generated config docs. Verified 28 real Linux/Zellij cases, 137 Rust tests (one existing ignored), locked WASM build, Phase 1 namespace run/learn suite, and focused Python/installer/reference/schema gates. Seatbelt masking remains #399; non-Linux backend behavior is not release-verified here.
<!-- SECTION:FINAL_SUMMARY:END -->
