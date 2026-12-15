## 2026-12-14 (ironbgp-rib: an eBGP export makes a run's AS_PATH once — issue #509)

For an external peer, `prepare_outbound` and `prepare_outbound_v6` built a
new `AS_PATH` for every route. Each time they removed the confederation
segments (RFC 5065 §5.3) and prepended the public AS (RFC 4271 §5.1.2), which
cost about four allocations per route per eBGP peer. The Adj-RIB-Out then
shared the result and dropped the copy.

The last path made on each thread is now kept, together with the path and AS
it was made from. An equal path toward the same AS gets that path again.

What is sent is unchanged. A property test checks every prepared route
against an oracle written from the two clauses and against the old algorithm.
A counted-cost test bounds the paths made at one per run of routes with one
path, and its negative control makes one per route.
