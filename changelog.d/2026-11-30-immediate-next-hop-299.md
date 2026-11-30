## 2026-11-30 (fib: install BGP routes with the immediate next hop — issue #299)

A route whose `NEXT_HOP` is behind a gateway was advertised but never installed: the
daemon gave `NEXT_HOP` itself to the kernel. It now installs the gateway and interface of
the route that resolves `NEXT_HOP` (RFC 4271 §5.1.3), for IPv4 and IPv6, and rewrites the
route when that one changes (§9.1.2).

Behaviour changes on Linux:

- Routes that failed to install now appear in the kernel table and carry traffic.
- Installed routes name an output interface.
- A route covering its own `NEXT_HOP` more specifically than the gateway route resolving
  it is no longer selected, nor is one whose installation would replace or be preferred
  over the route of the same prefix that resolves it (§9.1.2).
- Because indirect next hops now install, more routes can take the place of a static or
  IGP route with the same prefix, table and `fib_metric`; withdrawing the BGP route then
  leaves neither. Check that nothing else installs at `fib_metric` (default 20).
- An IPv4 originated route with a next hop behind a gateway is now installed when a
  routing change makes it best.
- A route that cannot be installed leaves no BGP route for its prefix. It stays
  advertised, is counted in the new `pathvectord_bgp_fib_routes_uninstalled` gauge, and
  is retried when the resolving table changes.

Not covered: next hops behind routes that use nexthop objects, and link-local next hops
(no interface is known for them).

API: `FibWrite::install_v4` / `install_v6` take an `ImmediateNextHop`, `NextHopPath` has an
`onlink` field, and `NextHopOracle` has `is_resolvable_for`.
