## 2026-12-14 (ironbgp-rib: best-path selection allocates nothing for up to eight candidates — issue #522)

`select_best_among` runs on every insert and withdrawal of a prefix with two or more
candidates. It built its sets on the heap: the reachable routes twice, the contenders
and a copy of them for RFC 4271 §9.1.2.2 (c), a `HashMap` (SipHash) of neighboring-AS
groups with a vector for each, and the group winners; 7 allocations for two
candidates from one neighboring AS. It now holds them inline (`SmallVec`) for up to
eight candidates, looks up each candidate's neighboring AS once for the grouping rather
than through a map, and keeps each group's winner by a scan of the winners so far. A larger set
spills to the heap, which changes the cost, never the result.

On a scaled-down inbound workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes, applied through `DaemonState::on_route_update`; the ignored
test `daemon::tests::import_workload::import_workload` from #589), user-space
instructions fell from 13.482G to 11.942G (−11.4%; three interleaved runs each, spread
under 0.03%).

Tests: `tests/selection_allocations.rs` (no allocation for 2–8 candidates, a bounded
number for 20; controls: an extra allocation is counted, and the code before fails),
and two proptests comparing the winner with the code before, kept as the oracle: one
over broad candidate sets of up to twenty under reachability and IGP-cost tables, one
over sets tied up to (c), where the grouping decides. Mutants caught: one group for
all routes (only by the tied sets), and (c) ignoring the neighboring AS.
