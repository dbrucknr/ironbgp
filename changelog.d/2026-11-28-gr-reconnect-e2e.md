## 2026-11-28 (pathvector-e2e: Graceful Restart tests that really lose the session)

`gr_phase2_eor_prunes_stale_routes_not_refreshed_by_peer` never lost its session. It disconnected
GoBGP from the Docker network, which sends nothing on TCP, and finished before the Hold Timer:
the withdrawn route left by an ordinary UPDATE, and the test passed even with the End-of-RIB sweep
removed from the daemon. It now uses a real FRR with `preserve-fw-state` whose `bgpd` is killed and
restarted, and requires the loss, the second establishment and the sweep of exactly one route.

RFC 4724 §4.2 at re-establishment now has e2e coverage, in
`pathvector-e2e/tests/graceful_restart_reconnect.rs`:

- A scripted peer: F bit clear, family not listed and capability not received each remove the
  stale routes at once; F bit set keeps them until End-of-RIB.
- GoBGP 4.6.0, behind a relay that records its OPEN: it reconnects with the F bit clear.
- FRR 8.4.4 restarted without `preserve-fw-state`: F bit clear.

`mock_bgp_gr_peer` gained the `reconnect-*` and `relay` scenarios. The F bit that GoBGP, FRR and
BIRD send is tabulated in `pathvectord/RFC.md`.
