## 2026-12-01 (build: heap and CPU profiling support)

`cargo build --release -p pathvectord --features dhat-heap` swaps jemalloc for
dhat's tracking allocator and writes `dhat-heap.json` on SIGINT or SIGTERM
(the daemon otherwise has no signal handling, so the profile would never be
written). It is many times slower and never for production.

`cargo build --profile profiling` is the release profile with line tables, so
samply or perf can name inlined functions.

First heap profile, one full-table peer (1.13M routes): 1.23 GB at peak, about
1,090 bytes per route. Half is three hash tables sized at 2^21 slots (Loc-RIB
candidates 112 B per slot, Adj-RIB-In 96 B, peer index 88 B); most of the rest
is each route's `RareAttrs` box and community lists, allocated once for the
Adj-RIB-In and again, by clone, for the Loc-RIB.
