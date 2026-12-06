## 2026-12-06 (lab: live flow diagram in `lab/observe`; full-table loads)

A second provisioned Grafana dashboard, "pathvector lab: flow", draws the
flow model's chain of stages as a Canvas panel, refreshed every second: peer
TCP receive buffer, session task, forwarder, shared event channel, event
loop and state lock, management API, outbound queue, pump, per-peer UPDATE
channel, session writer and kernel send buffer, the peer router, the
router's RIB-to-FIB counts over gNMI, and the probe's block latency. Each
stage is coloured by the fraction of the last 5 s it spent at its bound
(amber above zero, red at half or more), or, for stages with no bound to
reach, by whether it holds work. Each arrow shows its rate. Stages with no
metric are drawn grey and labelled, never inferred from another stage.
`lab/observe/FLOW-DIAGRAM.md` maps every box and arrow to its metric and
query, explains each threshold from the stage's bound, and lists the metric
gaps (also in `TODO.md`). A new test, `tools/pathvector-lab/tests/observe_dashboards.rs`,
checks that the dashboards parse and use the provisioned datasource, that
the canvas reads only its own queries, and that the document lists each
query verbatim.

Two fixes to the lab's tooling, found by loading 1,000,000 routes through it:

- `burst.py load` sent the whole table in one request, so pathvectord refused
  any `--count` above about 100,000 (over its 4 MiB decode limit). It now
  sends `--batch` routes per request (default 10,000), splits a request
  refused as too large, and takes `--range` for tables larger than
  198.18.0.0/15. Tests in `tools/pathvector-lab/tests/burst_script.rs`.
- The lab router kept EOS's default limit of 12,000 routes per neighbor and
  ended the session (`Idle(MaxPath)`) on a larger load. It now accepts any
  number (`maximum-routes 0`).
