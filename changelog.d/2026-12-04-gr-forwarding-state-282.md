## 2026-12-04 (pathvectord: opt-in Forwarding State bit after a planned restart — issue #282, ADR-027)

After a restart the first OPEN had the Graceful Restart Forwarding State (F) bit clear, so a
router following RFC 4724 §4.2 removed the blocks it had kept for us as the session returned: at
3M routes and one BIRD receiver it was short of the table for 6.84 s even with
`shutdown_mode = "retain"`.

New `[daemon] forwarding_state_after_restart`, off by default. When on, the first OPEN to each
peer after a **planned** restart (a SIGTERM/SIGINT stop with `shutdown_mode = "retain"`) sets F
for IPv4 and IPv6 unicast. RFC 4724 §4.1 allows this "via configuration", and names the split:
"set the Forwarding State bit to 1 after a planned restart, and to 0 in all other cases". The
stop records the restart in `[daemon] planned_restart_record` (by default
`<config file>.planned-restart`); every start removes that file before any session, so a crash, a
kill or any other stop leaves F clear. If the record's directory is not writable, startup warns
and `/readyz` reports `planned_restart_record_unwritable` as degraded; the daemon still runs, as
with the setting off. A record that exists and cannot be removed does not stop the daemon: that
start clears F, reports `planned_restart_record_stuck` as degraded for its lifetime, and taints
the record in place so that a later start does not reuse it. If neither removal nor taint works
(a read-only filesystem), the reason says "NOT tainted" and an operator must delete the record:
ADR-027 records this as an accepted limitation. Nothing at the record's path is followed. A
symlink or other non-file is not a record: it is left untouched and reported
(`planned_restart_record_not_a_file`), and `pathvectord check` warns on it. A removal is flushed
to disk before the record is believed (`planned_restart_record_not_durable` if that fails). A record older than the Restart Time is
not believed. The record's path and its temporary file may not be the configuration file, the
sidecar or the FIB journal, whatever the setting, compared on resolved paths.

The replay hold makes End-of-RIB follow the controller's replay, so the router's End-of-RIB sweep
(§4.2) removes exactly the blocks not replayed. The cost: a block withdrawn while the daemon was
down lingers until End-of-RIB.

Validation refuses the setting unless `graceful_restart_time > 0`, `replay_timeout > 0` and below
the advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`, one error
each. `pathvector-stress` `capacity` gains `--daemon-setting` for extra `[daemon]` lines.

Tests: `pathvectord/tests/forwarding_state_after_restart.rs` (the bit on the wire after a planned
stop, a crash, a crash after a planned restart and with the setting off; End-of-RIB after exactly
the replayed set); `pathvector-e2e/tests/forwarding_state_bird.rs` (BIRD 3.4.1 keeps the blocks
throughout with the setting, flushes them without it or after a crash, and drops the block
withdrawn while down by End-of-RIB); unit tests for the capability bytes and each refusal.
