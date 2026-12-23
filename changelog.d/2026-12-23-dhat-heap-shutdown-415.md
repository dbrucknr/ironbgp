## 2026-12-23 (ironbgpd: a heap-profiling build shuts down like any other — issue #415)

A build with the `dhat-heap` feature handled SIGTERM and SIGINT itself: it wrote its profile and
exited 0 at once, without telling its peers, withdrawing its kernel routes or recording a planned
restart. It now runs the normal shutdown, exits with its status, and writes `dhat-heap.json` last.

The profile's "at end" figures are therefore those after the shutdown, not those at the signal;
the peak (`t-gmax`) is what it was. Other builds are unchanged.
