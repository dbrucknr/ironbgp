## 2026-12-04 (pathvector-stress results: IPv4 and IPv6 capacity on `main` after #429; stale documentation fixed)

A fresh `capacity` run of `main` at `3197a95`: IPv4 and IPv6, 1M and 3M
originated routes, one BIRD receiver on loopback, 3 interleaved runs per point.
`main` at `d06ba43` (before #429) ran once per point as a baseline. Block
latency is read from a packet capture. It runs from the API call to the UPDATE
on the wire.

At 3M:

- steady RSS was 1,102 MiB for IPv4 and 1,285 MiB for IPv6, against 1,462 and
  9,502 MiB before #429;
- origination to End-of-RIB took 7.5 s and 7.8 s;
- a block made during the full send had a p99 of 286 ms (IPv4) and 248 ms
  (IPv6), against the provisional 500 ms target;
- in steady state the block p99 was under 1 ms, against 100 ms.

A steady-state unblock can still take up to about 150 ms; the cause is not
identified. The report is
`pathvector-stress/results/2026-12-04-capacity-ipv4-ipv6.md`, and the rows are
in `capacity.csv`. These are the first IPv6 rows.

Documentation that contradicted `main` was corrected:

- The session's outbound queue is 16 UPDATEs since #411, not 256. Fixed in
  `PRODUCTION_READINESS.md`, `ROUTE_ORIGINATION_PROFILE.md`,
  `pathvectord/README.md`, `pathvector-session/README.md` and
  `pathvector-loadtest/README.md`.
- `README.md` and `pathvector-loadtest/HEADTOHEAD.md` no longer say the daemon
  cannot send a full table. It can since #379, #386 and #411. The
  "not production-qualified" caveats stay.
- `PRODUCTION_READINESS.md` and `TODO.md` no longer describe the initial dump
  as one lock hold. They give peer teardown as measured before #412 and #411,
  and say what has not been re-measured.
- `ARCHITECTURE.md` no longer says gRPC reads never contend with the event
  loop. The tokio `RwLock` is fair, and the bounded holds (event batches,
  walk steps, ADR-033 chunked listings) are what keep the waits short.
