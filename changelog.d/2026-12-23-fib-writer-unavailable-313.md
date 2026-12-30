## 2026-12-23 (ironbgpd: next hops resolve when the kernel route writer cannot be opened — issue #313)

With `fib_required = false`, a route writer that could not be opened also left the
kernel table unread, while next hops were still looked up in it. None resolved,
apart from IPv6 link-local ones, so no other route, learned or originated, was
selected or advertised. `/readyz` said only `kernel_fib_unavailable`.

Reading the table does not need the writer, and RFC 4271 §9.1.2.1 asks only
whether the Routing Table holds a route to the next hop. The table is now read
and followed either way, as with `fib_install = false`. Every next hop is not
taken for reachable instead: §9.1.2 excludes routes whose next hop is not
resolvable.

**Behaviour change:** such a daemon now advertises learned routes it does not
install, as it already did for a write the kernel refused (#317). On a host that
forwards on them, `fib_required = true` stops the start instead; it does not stop
routes being advertised after a later write fails.

- `kernel_fib_unavailable` and the startup warning say that learned routes are
  advertised but not installed.
- If the table cannot be read either, routes stay unselected, and the
  `kernel_fib_tracking_unavailable` detail and the log say so.
- `ironbgpd_bgp_fib_routes_uninstalled` and `..._blocked` have no series without
  a writer. They stood at 0, although nothing was installed.
