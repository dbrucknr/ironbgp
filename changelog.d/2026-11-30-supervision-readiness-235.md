## 2026-11-30 (pathvectord: supervise background tasks, expose liveness and readiness — issue #235)

Most long-lived tasks were spawned and forgotten, so the daemon could run on without
them and still pass its container health check, which only opened the gRPC port. With
both BGP ports already taken it ran dial-only and "healthy"; with the gRPC port taken it
ran with no management API, or, with no peers configured, exited with status 0.

Every long-lived task is now watched. Losing the event loop, the command processor, the
management gRPC server, the FIB writer or the health listener ends the process with
status 1. Losing a BGP listener family, the RPKI cache or its tasks, kernel route
integration, the metrics exporter or a peer's session task leaves it running, degraded,
with a stable reason code. Nothing is restarted.

**Behaviour change:** a gRPC port that cannot be bound is now a startup failure
(status 1).

New, optional `[daemon] health_port` (and `health_address`, loopback by default) serves
`/livez` and `/readyz` with a JSON body. Readiness requires completed startup, a bound
BGP listener and an event loop that has made progress within 10 seconds; it does not
require Established peers. New metrics: `pathvectord_health_ready`,
`pathvectord_health_degraded{reason}` and `pathvectord_task_failures_total{task}`. The
metrics exporter is built with `PrometheusBuilder::build()` so that its task can be
watched.

The container `HEALTHCHECK` asks `/readyz` when a health listener is on port 9180
(`PATHVECTOR_HEALTH_PORT`), and otherwise probes gRPC as before.

Tests: `daemon/supervision_tests.rs` (the real composition root with occupied ports, a
lost RPKI cache, a dead session task, a command processor panic, a FIB writer panic and
an event loop that cannot take the state lock), `supervision/` unit tests, and
`pathvector-e2e/tests/health.rs`.
