## 2026-12-18 (container image: the health check finds the default management API port — issue #516)

The published image exposed and health-checked management API port 51200, while
ironbgpd's `grpc_port` defaults to 50051. A container with neither `grpc_port` nor
`health_port` in its configuration was reported unhealthy for as long as it ran.

**If you run the published image:**

- **The default configuration is now healthy**, and the image exposes 50051. The daemon's
  default did not change.
- **`grpc_port = 51200` keeps working**, in the configuration, in published ports and in the
  health check. Only `docker run -P`, which publishes what the image exposes, now
  publishes 50051 instead: name the port with `-p`.
- **Any other `grpc_port` without a health listener** was always unhealthy, and still is
  until the new variable `IRONBGP_GRPC_PORT` names it. The check's output says so.
  `health_port = 9180` makes the port irrelevant to the check and is what we recommend.
- **Not ready is no longer unhealthy by default.** With `health_port = 9180` the check asked
  `/readyz`, so missing RPKI data or a busy event loop made the container unhealthy. Docker
  and Compose only mark such a container, but Docker Swarm and some other tools replace or
  restart it, which drops every session. The check now asks `/livez`, is healthy once startup
  is complete, and prints `healthy, but not ready: <reasons>` (see `docker inspect`).
- **To keep the old verdict, set `IRONBGP_HEALTHCHECK=ready`.** Do that if you alert on the
  container's health for readiness, or if Compose's `condition: service_healthy` should wait
  for a ready daemon. Degraded but ready is healthy, as before. It needs `health_port`.
- **Listening is no longer enough.** Without a health listener the check needs an answer
  from the management API (its HTTP/2 SETTINGS, or a TLS alert with mutual TLS), so a
  frozen daemon is now unhealthy.

The check is a script in the image, `ironbgpd-healthcheck`. It runs inside the container:
the management API still listens on loopback by default, and nothing needs to be published.
The Compose example and the e2e Compose file use 50051 and `health_port = 9180`.

Tests: `ironbgp-e2e/tests/health.rs`.
