## 2026-12-23 (ironbgpd: an originated IPv4 route no longer leaves the learned one it displaces in the kernel — issue #323)

With `fib_install = true`, originating an IPv4 prefix that a peer also announces left the peer's
route in the kernel, still forwarding, although the originated route was selected and advertised.
A later change of the routing table could then install the originated route itself. IPv6 did
neither since #305.

Both families now follow one policy (ADR-109; RFC 4271 §3.2 leaves it to the implementation): an
originated route is never installed, the kernel route the daemon had added for the learned route it
displaces is removed, and the learned one is installed again when the originated one is withdrawn
or its next hop stops resolving. Routes of other sources are not touched. A best route with no next
hop of its own family also removes what the daemon had added, instead of being skipped.

**If this host forwards traffic, give it a route of its own for every prefix it originates.**
Otherwise a less specific route applies to packets for that prefix, and a default route toward the
router the prefix is advertised to makes them loop.

A displacement is logged with the prefix and the peer, at a bounded rate, and counted in the new
`ironbgpd_bgp_fib_displacement_removals_requested_total{afi}`. It counts requests; a removal the
kernel refuses is still a write failure.

`daemon::originated_fib_tests` covers both families, and `fib::kernel_tests` the kernel itself. The
system model no longer tolerates the defect, and finds it when it is put back
(`Ipv4OriginationSkipsFib`).
