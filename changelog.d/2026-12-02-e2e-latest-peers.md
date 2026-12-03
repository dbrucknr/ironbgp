## 2026-12-02 (pathvector-e2e: peers updated to GoBGP 4.12.0, BIRD 3.4.1, FRR 10.7.1)

- The e2e suite now runs against GoBGP 4.12.0 (was 4.6.0), BIRD 3.4.1 (was
  Debian bookworm's BIRD 2.0.12) and FRR 10.7.1 (was Debian bookworm's
  FRR 8.4.4). BIRD is built from the release tarball and FRR comes from FRR's
  official image, so both versions are pinned (`BIRD_VERSION`, `FRR_VERSION`
  build arguments) instead of following Debian's package.
- `get_bird_next_hop` reads BIRD 3's `bgp_next_hop:` attribute line as well as
  BIRD 2's `BGP.next_hop:`, and no longer depends on the attribute lines being
  indented.
- Corrected: FRR does not send a NOTIFICATION when its container is stopped.
  A capture against FRR 10.7.1 shows only a TCP FIN. The FRR stop test, now
  `gr_phase2_frr_stop_without_notification_opens_gr_window`, checks the
  RFC 4724 TCP-loss path with the N bit exchanged; RFC 8538 §4's
  non-Hard-Reset NOTIFICATION path is covered by unit tests only. The FRR
  config drops `neighbor X graceful-restart-notification`, which FRR 10.7.1
  rejects as an unknown command (it advertises the N bit without it).
- `PRODUCTION_READINESS.md` records this upgrade as interoperability evidence,
  not a closed gate: revision, peer versions and image digests, CI run and
  results, and how they differ from the by-hand captures. Two gaps are named:
  RFC 8538 §4's non-Hard-Reset NOTIFICATION path has no e2e test (#360), and
  per-test Docker subnets can collide, so a pass after a retry is qualified
  (#361).
