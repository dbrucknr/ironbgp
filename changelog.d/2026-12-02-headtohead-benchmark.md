## 2026-12-02 (pathvector-loadtest: head-to-head against BIRD, FRR and GoBGP on a real table)

New binary `headtohead` and recipes `just headtohead-images` /
`just headtohead <dump>`: the same full-table workload — 1, 4 or 8 eBGP peers,
each replaying a different collector peer's view of an MRT dump — against
pathvectord and the current releases of BIRD (3.4.1, built from source by
`pathvector-loadtest/headtohead/Dockerfile.bird`), FRR (10.7.1, FRR's image)
and GoBGP (4.12.0). Completion is the moment every peer's sentinel route
appears in the daemon's own table, polled by exact lookups; memory and CPU are
read from the BGP process. Configurations are matched (passive, multihop,
import all, export none, no kernel installation) and the departures each
daemon needed are documented.

Results, method and caveats are in `pathvector-loadtest/HEADTOHEAD.md`, and a
summary in the README's Performance section, which also gets current `just mrt`
figures. In short, on one i9-13900K: pathvectord converges fastest for one and
four peers and uses the least CPU at every size; GoBGP is fastest at eight
peers using about 16 cores; BIRD 3 uses the least memory at every size. FRR at
defaults stalls reading for about 28 s per run once its input queue fills;
with `bgp input-queue-limit` raised it is reported separately. Inbound only:
outbound is not compared (issue #281).
