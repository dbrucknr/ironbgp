## 2026-12-01 (pathvector-mrt: the RFC check is exact, fails the run, and timing excludes building)

Three findings from review of #324, in the tool added earlier on this branch:

- **ORIGIN was only checked for presence.** RFC 7606 §7.1: ORIGIN "is
  considered malformed if its length is not 1 or if it has an undefined
  value", and the UPDATE is treat-as-withdraw. `expect::classify` now checks
  the first ORIGIN's length and value (RFC 7606 §3(g): later repeats are
  discarded). Tests: `malformed_origin_is_dropped` (values 3 and 255,
  lengths 0 and 2; 0–2 accepted), `first_of_repeated_origins_decides`.
- **A mismatch printed and exited 0.** The comparison is now prefix by
  prefix — which sent prefixes are missing from the Loc-RIB (read from the
  `watch_routes` snapshot after timing ends) against which the checker
  expects to be missing — so equal counts can no longer hide one wrongly
  dropped and one wrongly installed route. Any difference is listed and the
  process exits non-zero, failing `just mrt`. Negative control: with
  `--daemon-as 3356` the checker expects 58,947 AS-loop drops the daemon
  (AS 65002) rightly does not make; the run lists them and exits 1.
- **"Processed" included building the UPDATEs.** They are now built before
  the clock starts (0.16 s for a full table, reported separately;
  `BgpSpeaker::send_batch`), and the 10 ms `GetPeer` poll is described as
  an interval, not a bound on how late completion is seen.
