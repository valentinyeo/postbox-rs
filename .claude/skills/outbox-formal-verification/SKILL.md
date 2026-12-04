---
name: outbox-formal-verification
description: Formally verify Postbox's durable outbox send queue (single in-flight send, crash recovery, bounded retries, no silent loss, and no silent auto-duplication) with TLA+ TLC before shipping changes to outbox state transitions.
---

# Outbox Formal Verification

Model-checks Postbox's durable SQLite outbox state machine (`SendQueue.tla`, `SendQueue.cfg`) with TLA+ TLC.

## Verified properties and harm prevented
- `SingleInflight`: At most one outbox row is `uncertain` at a time, preventing concurrent overlapping sends and head-of-line corruption.
- `InflightIsUncertain`: Every in-flight HTTP dispatch matches a durably committed `uncertain` row with the same `attempt_serial`.
- `UncertainHasSerial`: Every `uncertain` row has `attempt_serial >= 1`, matching `validate_record`.
- `NoSilentAutoDouble`: Automatic retries and crash recovery never deliver a message twice on an idempotent Hub without an explicit user retry.
- `NoSilentLoss`: An outbox row is never acknowledged and deleted unless the Hub confirmed delivery.
- `AutoSendsBounded`: Automatic send attempts never exceed `MAX_ATTEMPTS` (`4`).
- `NoDeadlock`: Every queue state can make progress until all messages settle in `done`, `held`, or `discarded`.

## Coverage record
- **Sync commit:** `a8574adccd281bf03a7760e637d721a514129a9d`
- **Covered files and functions:**
  - `crates/postbox-store/src/outbox.rs`: `Store::enqueue_outbox`, `Store::claim_next_ready_outbox`, `Store::acknowledge_outbox`, `Store::mark_outbox_retryable`, `Store::mark_outbox_held`, `Store::mark_outbox_attachment_unavailable`, `Store::recover_uncertain_on_startup`, `Store::user_retry_outbox_with_new_client_id`, `Store::discard_outbox`
  - `crates/postbox-core/src/outbox.rs`: `OutboxPhase`, `SendOutcome`, `MAX_ATTEMPTS`, `retry_delay_ms`, `validate_record`, `apply_outcome`
- Move the sync commit forward only after confirming that `SendQueue.tla` still describes the code at the new commit and TLC passes.

## When to run
Run whenever a change touches `crates/postbox-store/src/outbox.rs`, `crates/postbox-core/src/outbox.rs`, or the outbox dispatch/recovery calls in `crates/postbox-hub`.

## How to run
Use the pstack `/statechart` skill on `.claude/skills/outbox-formal-verification/SendQueue.tla` with config `.claude/skills/outbox-formal-verification/SendQueue.cfg` (writing output to a scratch directory outside the repo). On this host, pass `TLA2TOOLS=$HOME/.cache/postbox-formal/tla2tools.jar` if TLC is not on `PATH`.

## Interpreting results
- **All 8 rules hold (90,895 reachable states under `Messages = {m1, m2}`, `MaxAttempts = 4`, `MaxSerial = 5`):** The modeled transitions preserve every outbox invariant within bounds.
- **Invariant violation:** Read the shortest counterexample path from `/statechart` in plain code terms and replay the step sequence against `crates/postbox-store/src/outbox.rs`. If the real code allows that sequence, it is a real bug; fix the code, never weaken the invariant. If the code forbids one step in the counterexample, update `SendQueue.tla` so the action guard matches the real code, then re-run.

## Scope and bounds
- Verified over 2 concurrent messages, up to 4 automatic attempts, 1 explicit user retry per message, and `attempt_serial <= 5`, including ambiguous failures and process crashes mid-dispatch.
- Out of scope: wall-clock backoff durations (`3s/10s/30s`), SQLite disk corruption, Hub-side deduplication storage bugs, and attachment file-hash verification (`verify_attachment_bytes`).
