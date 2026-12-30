## 2026-12-24 (ironbgpd: **breaking**: the originated-route store is removed — issue #569)

`forwarding_state_after_crash = "replay"` replaced the store's mode and has been shown at a
virtual router, so the store is gone (ADR-073, amended).

**Before you upgrade,** run the new binary's `ironbgpd check`. A configuration with one of these is
refused, there and at startup:

- `forwarding_state_after_crash = "store"` or `true`. Set it to `"replay"`. The difference: `"store"`
  set the Forwarding State bit however long the controller's replay took. `"replay"` clears it if
  `replay_timeout` passes before `CompleteReplay`, and the router then drops what it kept. Check
  that `replay_timeout` covers a whole replay.
- `originated_route_store`. Remove the line.

**The old store file is left alone.** Startup and `check` warn while one is at the old default path,
`<config>.originated`. Delete it, and in any case before a rollback: the earlier version could
believe the stale file and claim preserved forwarding state after a crash.

Also gone: the `/readyz` reasons `originated_store_corrupt`, `originated_store_unusable` and
`originated_store_failed`, and the metrics `ironbgpd_originated_store_journal_wait_seconds`,
`ironbgpd_originated_store_syncs_total`, `ironbgpd_originated_store_writes_per_sync` and
`ironbgpd_single_change_waited_past_one_hold_total`. Remove them from alerts and dashboards.
`ironbgpd_state_lock_wait_seconds` still shows how long a single change waits.

Unchanged: the bit is set after a crash only with the setting and a replay completed before any
session (RFC 4724 §4.1, "Unless allowed via configuration"), and End-of-RIB is never sent without
`CompleteReplay` (ADR-062). Tests: `tests/forwarding_state_after_crash_replay.rs` (now also
consecutive crashes, a planned restart, and a leftover store file, which must stay byte for byte as
it was) and `tests/check_command.rs` (the refused settings).
