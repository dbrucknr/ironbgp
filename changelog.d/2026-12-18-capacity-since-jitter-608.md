## 2026-12-18 (ironbgp-stress: BIRD's "Since" jitter is not a replaced session — issue #608, first half)

`capacity` compared a receiver's "Since" readings as exact strings. BIRD 3
works that wall time out again at each `show protocols` from two separately
updated clocks, so one session can read `.270`, `.269`, `.270`, and the harness
failed a good run as "session dropped or replaced" (2026-12-12, IPv4 3M). All
six comparisons now treat times of day at most 5 ms apart as one session,
across midnight too; anything else must be equal. A replaced session can be
missed only if the old one was last read within 5 ms of its start; one seen in
two readings, which start 200 ms apart, is not missed. Tests drive every
comparison with the recorded readings and with a session a second newer.
Reporting a session lost during a measurement, from the capture, is still open
in #608.
