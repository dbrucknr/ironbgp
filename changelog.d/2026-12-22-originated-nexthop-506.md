## 2026-12-22 (ironbgpd: originated routes keep their next-hop watch and ordered set — part of #506)

The memory study's step 3 is not taken (ADR-106). Originated routes carry the caller's
next hop, often a helper address, which resolves through the kernel like a peer's, so
its resolution must stay tracked; a new test shows an originated route giving way to a
peer's when its helper stops resolving. The ordered originated-route sets back the
resumable `ListOriginatedRoutes` listing, which the Loc-RIB cannot serve in order. With
the `invariants` feature the daemon now checks each heartbeat that the sets match the
Loc-RIB's local-origin candidates.
