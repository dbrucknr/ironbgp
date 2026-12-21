## 2026-12-20 (lab: one Grafana front end, the soak dashboard; `lab/observe` removed)

The block topology had two Grafana front ends: `lab/observe` (cEOS with
Prometheus, gnmic and a live probe exporter) and the soak dashboard
(`just lab-soak-dashboard RUN_DIR`), which already served observe's
dashboards. The soak dashboard is now the only one, and its files live with
the soak:

- the dashboards and their provisioning are now in `lab/soak/grafana/`,
  `FLOW-DIAGRAM.md` and its image in `lab/soak/`. The dashboard and
  datasource uids are `ironbgp-soak`, `ironbgp-soak-flow` and
  `ironbgp-soak-prometheus`. The panels fed only by observe's cEOS, its
  gnmic and its probe exporter (probe latency, the router's gNMI counts and
  agents, remote-write rate) are removed: no lab feeds them now;
- `procmon.py` and `burst.py`, which the soak, the xrd lab and the learning
  labs use, are in `lab/common/hosts/`; observe's speaker configuration
  (metrics and reflection on) is `lab/common/speaker/ironbgpd-metrics.toml`;
- `observe_dashboards.rs` is `soak_dashboards.rs`, on `lab/soak`; it now also
  checks that every link to a dashboard names a provisioned one;
- `burst.py` defaults to `lab/frr-block`'s speaker, not observe's;
- `scripts/check-docs.py` checks that the `lab-soak` recipes build ironbgpd
  release (TESTING.md lesson 14), instead of observe's README.

Removed: `lab/observe`'s topology, gnmic and Prometheus configuration, cEOS
configuration, source and sink scripts, `export.sh` and README.
