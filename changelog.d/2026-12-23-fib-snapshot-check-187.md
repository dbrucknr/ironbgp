## 2026-12-23 (ironbgp-sys, ironbgpd: the copy of the kernel's routing table is checked against the kernel — issue #187)

Next hops resolve in a copy of the kernel's table that follows its notifications. Linux 6.16
and later can notify an IPv6 multipath route's deletion after the addition that followed it,
with no error, and the copy then lacked a route the kernel had: routes through it were
withheld. One family is now compared with the kernel every five minutes (less often for a
very large table). If they differ, the daemon logs a warning with a prefix and reads the
table again. Changes made while the table is read are not mistaken for a difference
(ADR-114).

**New metrics:** `ironbgpd_fib_snapshot_losses_total`, `ironbgpd_fib_snapshot_resyncs_total`
and `ironbgpd_fib_snapshot_checks_total{result}`. Losses and resyncs were only logged before.

`FibWriter::bgp_routes` returns an error when the kernel's answer is cut short or
interrupted. It used to return the routes read so far.
