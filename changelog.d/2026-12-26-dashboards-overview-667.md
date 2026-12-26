## 2026-12-26 (lab: two dashboards for understanding a running daemon — issue #667)

The soak's dashboards were made for finding bottlenecks. Two more now say in plain words what is going on: `overview`
(ready, sessions, oldest change waiting, refusals, memory) and `a block's journey` (the stages a change passes, and
where it waits). Each panel says what it measures and what is normal. They use only metrics that exist already.
