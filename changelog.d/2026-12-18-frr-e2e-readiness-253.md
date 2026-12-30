## 2026-12-18 (ironbgp-e2e: FRR is healthy only once it keeps connections — issue #253)

FRR-based end-to-end tests sometimes failed their first try with "did not reach
Established within 30 s" and passed on nextest's retry. FRR's `bgpd` refuses
its configured neighbors for a second or more *after* it has read its
configuration: it accepts the TCP connection and closes it at once. The image's
health check (`show bgp summary`) passed before that hold ended, and even with
no BGP instance. ironbgpd's first dial then landed in the hold, and its next was
due only after the 120 s ConnectRetryTime (RFC 4271 §8.2.2 OpenSent, §10).

The image is now healthy once at least one neighbor is configured and none is in
Idle, which `bgpd` leaves when the hold ends. Every FRR harness waits on this
check. `frr_is_not_healthy_while_it_still_refuses_its_neighbors` stretches the
hold to 12 s and fails against the old check. No timeout changed, and no daemon
code.
