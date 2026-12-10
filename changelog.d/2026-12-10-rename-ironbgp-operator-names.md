## 2026-12-10 (all crates, image, lab: operator-facing names renamed to ironbgp — ADR-081, stage 2)

The names an operator or integrator configures, scrapes or calls are renamed from
`pathvector` to `ironbgp`, the second of the three stages in ADR-081. There are no
compatibility aliases: the old names stop working with this change.

What an existing user must change:

- **Container image.** `ghcr.io/dbrucknr/pathvector` is now `ghcr.io/dbrucknr/ironbgp`,
  with the same tags (`:latest`, `:vX.Y.Z`, `:vX.Y`, `:sha-<short>`). The old package is
  no longer pushed; images already there stay pullable by tag and digest.
- **Metrics.** Every metric is renamed: the daemon's `pathvectord_*` are `ironbgpd_*` and
  the session library's `pathvector_session_*` are `ironbgp_session_*`; labels and types
  are unchanged. The lab's Prometheus scrape job is `ironbgpd` (was `pathvectord`). To
  update dashboards, alert and recording rules and queries:

  ```sh
  sed -i -E 's/\bpathvectord_/ironbgpd_/g; s/\bpathvector_session_/ironbgp_session_/g; s/job="pathvectord"/job="ironbgpd"/g' FILE...
  ```

  Series stored under the old names are not renamed; a query that spans the change
  needs both names (`{__name__=~"(pathvectord|ironbgpd)_bgp_session_up"}`).
- **gRPC.** The protobuf package `pathvector.v1` is now `ironbgp.v1`, so every method
  path changes from `/pathvector.v1.<Service>/<Method>` to `/ironbgp.v1.<Service>/<Method>`
  (for example `/ironbgp.v1.OriginationService/OriginateRoutes`); service, method and
  message names are unchanged, and so is the wire encoding of each message. A client
  generated from the old `.proto` gets `UNIMPLEMENTED` and must be regenerated from
  `proto/ironbgp/v1/management.proto` (moved from `proto/pathvector/v1/`); `grpcurl`
  calls must name `ironbgp.v1.…`. The `ironbgp-client` crate is updated. The
  `read_clients` and `write_clients` settings are unaffected: they name clients, and the
  daemon decides which methods are reads. The
  originated-route store keeps the same bytes: the package name is not part of a
  stored message.
- **Environment variables.** The client's `PATHVECTOR_ADDRESS`, `PATHVECTOR_TLS_CA`,
  `PATHVECTOR_TLS_CERT`, `PATHVECTOR_TLS_KEY` and `PATHVECTOR_TLS_SERVER_NAME` are
  `IRONBGP_ADDRESS`, `IRONBGP_TLS_CA`, `IRONBGP_TLS_CERT`, `IRONBGP_TLS_KEY` and
  `IRONBGP_TLS_SERVER_NAME`. The image's health-check port is `IRONBGP_HEALTH_PORT`
  (was `PATHVECTOR_HEALTH_PORT`): a `docker run -e` that moves it must use the new
  name. Test and lab variables follow: `PATHVECTOR_E2E_*` is `IRONBGP_E2E_*`,
  `PATHVECTOR_IDLE_ZERO_WINDOW_LIMIT_SECS` and `PATHVECTOR_SLOW_READ_RATES` are
  `IRONBGP_*`, and the FIB-table lab script takes `IRONBGPD` and `IRONBGP` for its
  binaries.
- **Example paths.** The daemon has no built-in file paths, so nothing changes for a
  deployment that keeps its own. The examples in the documentation, the lab and the
  e2e fixtures now use `ironbgpd.toml`, `/etc/ironbgpd.toml`, `/etc/ironbgp/…` and
  `/var/lib/ironbgpd/…` (was `pathvectord.toml`, `/etc/pathvector/…`,
  `/var/lib/pathvectord/…`). Moved files: `lab/common/speaker/ironbgpd.toml`,
  `lab/common/speaker/ironbgpd-gr.toml`, `lab/observe/speaker/ironbgpd.toml`,
  `tools/ironbgp-e2e/fixtures/ironbgpd.toml` and `…/mrt-ironbgpd.toml`.
- **Dashboards.** The lab's Grafana dashboards are `ironbgp-flow.json` and
  `ironbgp-lab.json`, titled "ironbgp lab: …", tagged `ironbgp`, in the folder
  "ironbgp lab"; their UIDs are unchanged.
- **Local test images and volumes.** `just e2e-images` and CI tag the test images
  `ironbgp-*-test:latest` (was `pathvector-*-test:latest`); rebuild them before running
  the e2e tests. The `just lint-linux` cache volumes are `ironbgp-linux-cargo` and
  `ironbgp-linux-target-<hash>`; the old `pathvector-linux-*` volumes can be removed
  (`docker volume rm`). Docker networks the e2e tests create, the FIB-table lab's
  volumes and the gobgp peer group in the e2e fixtures use `ironbgp-` too.
- **Lab records.** `results.json` carries schema `ironbgp-lab.run/1`; records written
  before this change carry `pathvector-lab.run/0` and are otherwise the same. Nothing
  that reads them checks the id.

Unchanged: the FIB journal's on-disk header (`pathvector-fib-journal 1`), so existing
journals still load; the lab's `PV_*` variables and `pv-*` container and topology
names; and prose that says "pathvector" in the book and READMEs, which stage 3 renames.
