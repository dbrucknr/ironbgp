## 2026-12-27 (ironbgpd: an originated block may cover its own next hop — issue #813)

With `fib_install = true` (the default), a block that contains its own next hop, such as 192.0.2.0/24
with next hop 192.0.2.1, was accepted by `OriginateRoute` and `OriginateRoutes`, logged once and never
advertised. It counted as self-recursive (ADR-007): installed, it would have taken over the resolution
of its next hop. But an originated route has not been installed since ADR-109, and RFC 4271 §9.1.2.1
is about routes "that would become unresolvable if they were installed in the Routing Table".

The rule now applies to learned routes only. An originated route still needs a next hop that resolves.
With `fib_install = false` nothing changes: such a block was always advertised.

Found by running a controller's test suite against the published image.
