## 2026-12-01 (pathvector-loadtest: `equivalence`, evidence that a change does not alter behaviour)

New binary and `just equivalence <dump> [ref]`. It builds pathvectord at a
git ref (default `main`) and from the working tree, replays the same
workload into each, and requires identical state after every phase: loaders
send different collector peers' views of an MRT dump one after another; one
drops and returns; one withdraws half its prefixes; one replaces its routes
with another view's attributes. Compared each time: every Loc-RIB best route
with its attributes and every peer's counters; with `--observer`, the
byte-exact routes a peer with an accepting export policy was sent, which
must also be exactly the Loc-RIB's prefixes. Phases end on daemon-reported
completion (a sentinel route from 198.18.0.0/15 reaching the Loc-RIB), and
the order of sending makes the outcome independent of the daemon's
arrival-time tie-breaker, so a build run against itself agrees.

Checked both ways before use: `main` against itself is identical; a build
with ORIGIN preference reversed is reported `DIFFERENT`. On a RIPE RIS dump
(4 loaders, 1.13M prefixes each, about 1.1M Loc-RIB routes per phase) this
branch's daemon is identical to `main`'s in every phase.

Supporting changes: `pathvector_mrt::mrt::parse_views` / `read_mrt_views`
return each prefix's first N RIB entries (one per collector peer);
`PeerHandle::connect_capturing` keeps every UPDATE a simulated peer receives;
`observed::ObservedRib` rebuilds a peer's routes from them.
