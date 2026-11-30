## 2026-11-30 (pathvectord: supervise background tasks, expose liveness and readiness — issue #235)

Most long-lived tasks were spawned and forgotten, so the daemon could run on without
them and still pass its container health check, which only opened the gRPC port. With
both BGP ports already taken it ran dial-only and "healthy"; with the gRPC port taken it
ran with no management API, or, with no peers configured, exited with status 0.

Failures now fall in three classes. A **startup failure** exits with status 1 and is
never ready. A **long-lived task that ends** while running, by panic, return or
cancellation, ends the process if it is required and otherwise leaves it degraded. A
**failing backend** (netlink, RPKI cache) never exits: it holds back readiness if
required and is degraded otherwise. Nothing is restarted; recovering a dead session task
is issue #223.

**Behaviour changes:**

- A gRPC port that cannot be bound is a startup failure.
- So is being unable to bind any BGP listener; the daemon no longer runs dial-only with
  neither. The default port 179 needs `CAP_NET_BIND_SERVICE` on Linux.
- With `[daemon.rpki] reject_invalid = true` (the default), the daemon is not ready until
  it has validation data.

New `[daemon]` settings: `fib_required` (default `false`) for deployments that forward
through the installed routes, and `health_port` with `health_address` (loopback by
default), which serve `/livez` and `/readyz` with a JSON body. Readiness does not require
Established peers. New metrics: `pathvectord_health_ready`,
`pathvectord_health_degraded{reason}`, `pathvectord_health_unmet_requirement{reason}` and
`pathvectord_task_failures_total{task}`. The metrics exporter is built with
`PrometheusBuilder::build()` so that its task can be watched.

The container `HEALTHCHECK` asks `/readyz` when a health listener is on port 9180
(`PATHVECTOR_HEALTH_PORT`), at the address it is bound to, and otherwise asks whether something listens on gRPC port
51200. The latter no longer connects to 127.0.0.1, so a container whose
`[daemon.management] address` does not include it is not reported unhealthy.

Tests: `daemon/supervision_tests.rs` (the real composition root, including ending each
watched task of a running daemon), `supervision/` unit tests (a return and a panic of
every watched task), `tests/startup_failure.rs` (exit status of the real binary) and
`pathvector-e2e/tests/health.rs`.
