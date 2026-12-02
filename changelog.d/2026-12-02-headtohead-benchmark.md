## 2026-12-02 (pathvector-loadtest: head-to-head against BIRD, FRR and GoBGP on a real table)

New binary `headtohead` and recipes `just headtohead-images` / `just headtohead
<dump>`: the same full-table workload — 1, 4 or 8 eBGP peers, each replaying
one real collector peer's table from an MRT dump, chosen by its Peer Index (RFC
6396 §4.3.4) — against pathvectord and the current releases of BIRD (3.4.1,
built from source by `pathvector-loadtest/headtohead/Dockerfile.bird`), FRR
(10.7.1, FRR's image) and GoBGP (4.12.0). Completion is the moment every peer's
sentinel route appears in the daemon's own table, polled by exact lookups;
memory and CPU are read from the BGP process the run started (the spawned
pathvectord, or the process inside the run's container). Every run is bounded
by one deadline, waits for the CPU to cool first, and a failed run is listed in
the report and makes the command exit 1. Configurations are matched (passive,
multihop, import all, export none, no kernel installation) and the departures
each daemon needed are documented.

Results, method and caveats are in `pathvector-loadtest/HEADTOHEAD.md`, and a
summary in the README's Performance section, which also gets current `just mrt`
figures. In short, on one i9-13900K with the CPU at its `performance` setting:
pathvectord converges fastest from one peer, is level with GoBGP at four, and
uses the least CPU at every size; GoBGP is fastest at eight peers using about
15 cores; BIRD 3 uses the least memory at every size. Under a balanced power
profile pathvectord took 2.4 times as long at one peer while BIRD did not
change (issue #357); the harness reports the CPU governor and EPP with every
result. FRR at defaults stalls reading for about 28 s per run once its input
queue fills; with `bgp input-queue-limit` raised it is reported separately.
Inbound only: outbound is not compared (issue #281).

`pathvector-mrt` gains `read_mrt_peer_views` (with `mrt::parse_peer_views`,
`peer_entry_counts`, `fullest_peers` and a prefix `Window`), which reads each
collector peer's routes by Peer Index. It replaces `read_mrt_views`, which took
the `i`-th RIB entry of every prefix and so mixed collector peers within one
"view". The `equivalence` harness uses it too: each loader now replays one real
collector peer's table, and `--skip`/`--limit` still select a window of the
dump's prefixes.
