## 2026-12-06 (docs: the flow principle, the flow-model page, and three testing lessons)

An audit of the daemon's bounds found sizes that correctness depended on. It
filed #461 and #462, and added comments to #281, #282 and #115. These
documents record the rule the audit checked against, and where the code meets
it:

- `ENGINEERING_PRINCIPLES.md` gains "Let work flow through bounded stages". It
  covers streaming rather than materialising, backpressure from end to end,
  separate lanes for different urgencies (a direction, not yet true
  throughout), designed overflow, and "a size may affect performance, never
  correctness". It also asks that capacity be explainable from the narrowest
  stage.
- A new book page, *How pathvector works → The flow model*, draws the inbound,
  management, outbound and watch pipes. It gives every stage's bound, its
  behaviour at that bound, its rate and backlog metrics, the measured figures
  that exist and the known gaps, and how to find a blockage from the metrics.
- `TESTING_LESSONS.md` entries 9–11 come from the lab's probe exporter (#458):
  don't measure through the channel you are perturbing; keep one
  implementation of an oracle; a value chosen because the tests pass is a smell.
- Comments only, no change in behaviour. `DaemonState::new` no longer claims
  that a lagging watcher loses no events; its stream ends with `DATA_LOSS`
  (#462). The metrics catalog in `metrics.rs` no longer describes a session
  task as "parked" on a full event channel. It now lists the six metrics it
  was missing, including `pathvector_session_event_backlog_resets_total`.
- `TODO.md` lists the audit's smaller follow-ups.
