## 2026-11-30 (pathvectord: define what survives a restart — issue #237)

Only `AddPeer` and `RemovePeer` were saved, to an unversioned
`dynamic_peers.toml` that was not flushed to disk. A sidecar that was damaged,
empty, newer or misspelled started the daemon without some or all of its dynamic
peers, with at most a log line.

The sidecar now has `version = 1`, is flushed (file and directory) around the
atomic rename, and is read all or nothing. The unversioned format still loads and
is migrated by the next write.
[`pathvectord/PERSISTENCE.md`](pathvectord/PERSISTENCE.md) gives the matrix for
every mutating RPC, the controller replay procedure and backup and restore. No
RFC governs the file.

**Behaviour changes:**

- Startup **fails** on a sidecar it cannot honour in full, including one with an
  invalid entry, which was previously skipped. The error names the problem; fix
  the file, `pathvectord sidecar restore` a backup, or move it aside.
- New offline commands `pathvectord sidecar check|export|restore`.
- Every mutating response has a `persistence` field (ephemeral, durable or none),
  and `ListOriginatedRoutesResponse` has `daemon_instance_id`, different after
  every restart. Originated routes are still not saved.
- `pathvector-client`: `DaemonClient` has a new required method,
  `originated_routes()`, so other implementations of the trait must add it.
- The CLI notes on stderr whether a change survives a restart.
- New counter `pathvectord_sidecar_write_failures_total`.

A write now takes about 10 ms instead of 0.2 ms on an Apple M2 Max (APFS), on a
blocking thread; it delays the next `AddPeer` / `RemovePeer`, not the BGP event
loop. Linux was not measured.

Documented, not changed: after a restart a Graceful Restart peer removes the
routes it retained as soon as the session returns, because the F bit is clear
(RFC 4724 §4.2), so a controller's replay does not close the gap by being
followed by End-of-RIB.

Tests: `pathvectord/tests/restart.rs` (real binary, SIGKILL and restart),
`persistence::*::tests`, `owner_only_file::tests`, `grpc::persistence_tests`.
