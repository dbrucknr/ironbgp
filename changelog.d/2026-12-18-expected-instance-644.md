## 2026-12-18 (ironbgpd, ironbgp-client: a controller notices a restart by its next write or its watch stream — issue #644, ADR-100)

A gRPC channel reconnects by itself. After a daemon restart a controller's next
write could succeed on the new process, while every route it had originated
before was gone.

- **`expect_daemon_instance_id`**, optional, on `OriginateRoute`,
  `OriginateRoutes`, `WithdrawOriginatedRoute` and `WithdrawOriginatedRoutes`.
  Another process refuses the request whole with `FAILED_PRECONDITION` and the
  status detail `WrongDaemonInstance`, which carries its own ID. Set but empty,
  or set on an entry of a batch, is `INVALID_ARGUMENT`. Left out, nothing
  changes. `FEATURE_EXPECT_DAEMON_INSTANCE` announces it.
- **`CompleteReplay`** carries the same detail when it is for another process.
- **`WatchRoutes` and `WatchPeers`** name the process on their first event
  (`daemon_instance_id`), also with no routes or no peers.
- **`ironbgp-client`:** `expect_daemon_instance()`, a new required method of
  `DaemonClient`; `ClientError::wrong_daemon_instance()`; a first event
  `Instance` on both streams. It also sends HTTP/2 PINGs while a call is open,
  so a stream from a host that died ends within 50 seconds.
- **`ironbgp watch`** prints the ID on standard error.
