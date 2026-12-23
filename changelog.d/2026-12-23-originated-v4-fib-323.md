## 2026-12-23 (ironbgpd: an originated IPv4 route removes the kernel route it displaces — issue #323)

With `fib_install = true`, originating an IPv4 prefix that a peer also announces left the peer's
route in the kernel, still forwarding, although the originated route was selected and advertised.
A later change of the routing table could then install the originated route itself. RFC 4271
§9.1.2 has routes "now considered invalid" removed from the Routing Table.

Now IPv4 does what IPv6 has done since #305: an originated route is never installed, the learned
route it displaces is removed, and the learned one is installed again when the originated one is
withdrawn or its next hop stops resolving. A best route with no next hop of its own family also
removes what it displaced, instead of being skipped.

`daemon::originated_fib_tests` covers both families, and `fib::kernel_tests` the kernel itself. The
system model no longer tolerates the defect, and finds it when it is put back
(`Ipv4OriginationSkipsFib`).
