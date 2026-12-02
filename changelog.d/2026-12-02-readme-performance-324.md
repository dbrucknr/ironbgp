## 2026-12-02 (docs: README performance section — #324 figures, method and scope)

The README still reported the pre-#324 single-peer figures (2.45 s, 1,241 MiB).
It also had a blanket "Apple M2 Max" line above Intel/Linux measurements. The
section now has a before/after table against `main` (`1873641`) for one peer
(median of 5) and a separate one for 1–8 concurrent peers (one run each). It
names the hardware, the exact RIS dump (date and SHA-256), the timer boundaries
(first UPDATE written → End-of-RIB applied), the correctness gate that fails a
run that loses routes, and the equivalence check. It also states what the
figures do not cover: outbound (#281), kernel FIB programming, real networks,
other hardware, other daemons. Each section now names its own hardware.
