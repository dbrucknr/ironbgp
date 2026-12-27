## 2026-12-27 (ironbgpd: a burst of routes, or of requests, can no longer flood the log — issue #651)

The rest of #651. One WARN line was written for each route that was not sent to a peer or not
installed in the kernel, so a burst of originated routes with a bad next hop, or a daemon without
`CAP_NET_ADMIN`, wrote a line for every route of the table. One INFO line was written for each
ROUTE-REFRESH, of which RFC 2918 allows any number, and for each End-of-RIB.

- **Routes not sent, routes the kernel did not take or give up:** the first is logged at once and
  in full, for each peer, family and reason, then a summary at most once a minute, also after the
  burst is over. DEBUG has every route.
- **ROUTE-REFRESH requests and repeated End-of-RIBs:** the same, at INFO. Each session's first
  End-of-RIB still has its own line.
- **Management requests denied or too large:** at most one line every 10 seconds, with how many.
- **New metrics,** which count every one: `ironbgpd_bgp_routes_not_sent_total{peer, afi, reason}`,
  `ironbgpd_bgp_fib_failures_total{afi, reason}`,
  `ironbgpd_bgp_route_refresh_requests_total{peer, family}`,
  `ironbgpd_bgp_end_of_rib_received_total{peer, family}` and
  `ironbgpd_management_requests_denied_total{reason}`.
- A route kept from a peer for its AS_PATH or its next hop is logged when that is decided for the
  peer, and no longer when a management call only asks (`GetExportStatus`, the check an `EXACT`
  origination makes).

What is sent, installed or refused has not changed.

**If you parse these lines:** `routes too large for one UPDATE: ...` and `not reflecting route: ...`
are now `not advertising route: ...` with a `reason`, on the target `ironbgpd::unsent_routes`.
The kernel lines are on `ironbgpd::fib::failure_log`, without `(v6)`: `afi` says which. A next hop
that is this host is no longer named once for each next hop; DEBUG names each route.
