## 2026-12-18 (ironbgp-stress: the capacity harness reports a lost session as an outage — issue #608)

The `capacity` harness learned of a receiver's session only from a reading every
200 ms. In a run of 2026-12-15 a session was up for 18 ms and then down for
seconds; no reading saw it, and 16 changes that waited for the next session were
reported as block latency, 18.6 s at worst.

It now reads every session's start, end and cause from BIRD's own log. A session
that ends while the harness did nothing to end it fails the run, with its phase
and cause, and the changes that were under way meanwhile are classed `outage`
instead of being counted as latency. The other half of #608, the jitter of
BIRD's "Since", was fixed earlier the same day. Tests read a recorded BIRD log; the
hidden `--change-reset` is the end-to-end negative control.
