## 2026-12-23 (ironbgpd: removing a peer removes its metric series — issue #243)

`RemovePeer` set a peer's gauges to zero and left every series it had, so a daemon whose peers
come and go collected them until it was restarted, and `ironbgpd_bgp_session_up == 0` kept an
alert firing for a peer that was gone.

- **All of them go:** when the removal completes, no series with the peer's `peer` label is left,
  counters, histograms and those recorded by the session included. What a closing connection
  still records afterwards does not bring one back.
- **A peer added again starts from zero,** which Prometheus reads as a counter reset.
- Metrics are listed by name in a fixed order.

A metric added later is covered without being listed anywhere, as long as it names its peer in
the `peer` label; a test refuses label names it does not know.
