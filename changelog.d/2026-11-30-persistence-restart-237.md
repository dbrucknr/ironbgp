## 2026-11-30 (pathvectord: define what survives a restart, and keep policy restrictions — issue #237)

Only `AddPeer` and `RemovePeer` were saved, to an unversioned
`dynamic_peers.toml` that was not flushed to disk. A policy restriction made at
runtime was silently undone by a restart, and a sidecar that was damaged, empty,
newer or misspelled started the daemon without some or all of its dynamic peers.

`SetImportDefault` and `SetExportDefault` are now saved before they succeed and
are in force from the start after a restart; a write that fails fails the call
and changes nothing. A client that gives up part way cannot leave the file and
the running policy different, and `ListStoredPolicies` waits for a write in
progress rather than answer from the middle of it. A stored change overrides the config file; if the file's
value has changed since, reject wins, per address family. The sidecar has
`version = 1`, is flushed around the atomic rename and is read all or nothing.
[`pathvectord/PERSISTENCE.md`](pathvectord/PERSISTENCE.md) gives the matrix, the
rules, the controller reconcile loop and backup and restore. No RFC governs the
file.

**Behaviour changes:**

- Policy changes made over the API now **outlive the process**. `policy list`
  and `policy clear` show and remove them. With a read-only config directory they
  now fail.
- Startup **fails** on a sidecar it cannot honour in full, including one with an
  invalid entry, which was previously skipped.
- Rolling back to an earlier release drops stored policy.
- `ListOriginatedRoutes` includes IPv6, returns each route as originated rather
  than the best path, and can be paged (issue #120). A page also ends by encoded
  size, so it can hold fewer routes than asked for; `pathvector-client` accepts
  origination replies up to 8 MiB. IPv6 local routes report `peer_address`
  "local".
- New RPCs `ListStoredPolicies` and `ClearStoredPolicy`; every mutating response
  has a `persistence` field; `ListOriginatedRoutesResponse` has
  `daemon_instance_id`.
- `pathvector-client`: `DaemonClient` has new required methods
  (`originated_routes`, `list_stored_policies`, `clear_stored_policy`).
- New commands `pathvectord sidecar check|export|restore`; new counter
  `pathvectord_sidecar_write_failures_total`.

A sidecar write takes about 10 ms instead of 0.2 ms on an Apple M2 Max (APFS), on
a blocking thread, and now also precedes the reply to a policy change. It delays
later peer and policy changes, not the BGP event loop. Linux was not measured.

**Not changed:** originated routes are not preserved across a restart. The first
OPEN has the F bit clear, so a peer following RFC 4724 §4.2 removes them as the
session returns (seen with BIRD 2.0.12); GoBGP 4.5.0 keeps them until
End-of-RIB. A design is proposed in `PERSISTENCE.md`.

Tests: `pathvectord/tests/restart.rs`, `reconcile.rs`, `gr_restart_gobgp.rs`
(needs `gobgpd`, ignored by default), `persistence::*::tests`,
`daemon::policy_store::tests` and `cancel_tests`, `grpc::persistence_tests`.
