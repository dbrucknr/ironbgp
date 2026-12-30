## 2026-12-30 (deploy: Prometheus, Grafana and Alertmanager, ready to start)

- `deploy/monitoring/compose.yml` starts Prometheus, Alertmanager and Grafana with the
  alert rules and two dashboards loaded: **overview** (is anything wrong) and **a
  change's journey** (where a change waits). `targets.yml` says which daemons to read.
  All three listen on loopback only.
- The two dashboards moved there from `lab/soak`, which shows the same files. The
  journey no longer has the panel that only a soak could fill.
- New page: [Set up monitoring](docs/src/deploy/monitoring.md). The alerts' section
  of the health page moved to it.
