## 2026-12-26 (lab: two dashboards for understanding a running daemon — issue #667)

The soak's dashboards were made for finding bottlenecks. Two more now say in plain words what is going on. Each panel
says what it measures and what is normal, and they use only metrics that exist already.

- **overview**: ready, sessions, the oldest change waiting, refusals, routes, memory, and the BMP stations. Memory shows
  what is allocated beside what the process holds, which tells a leak from freed memory that the allocator keeps.
- **a block's journey**: the stages a change passes, and where it waits.

`soak_dashboards.rs` now fails if any dashboard queries a metric, label or label value that the source does not emit.
Such a query leaves an empty panel, which looks like one with nothing to report. Controls: a misspelled metric and a
wrong legend label in the overview each failed it.
