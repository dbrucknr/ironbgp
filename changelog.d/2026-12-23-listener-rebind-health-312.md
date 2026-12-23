## 2026-12-23 (ironbgpd: a BGP listener that cannot be bound again is reported down — issue #312)

Adding or rotating a TCP MD5 key replaces the BGP listening socket, and the old one must be gone
before the new one can be bound. When that bind failed, nothing listened for the address family
until a retry succeeded, yet `/readyz` said all was well and the log had a line every 100 ms.

- **Health.** `bgp_listener_ipv4_down` or `bgp_listener_ipv6_down` holds from the first failed bind
  until one succeeds: degraded while the other listener accepts, not ready when none does. The daemon
  does not exit: it retries, and its sessions stay up.
- **Metrics.** `ironbgpd_bgp_listener_bind_failures_total{afi}` counts every failed attempt.
  `ironbgpd_bgp_accept_errors_total{afi}` counts other accept errors (the descriptor limit, say),
  which are not an outage and are not reported as one.
- **Log.** The first failure, then at most a line every 10 seconds, and one at the recovery. Accept
  errors have the same bound.
- **`ironbgp-session`.** `BgpListener::on_replacement` reports the outcome of each replacement as it
  happens, and `BgpListener::is_listening` tells the two kinds of accept error apart.

The old socket is not kept until the new one is ready: Linux refuses a second bind beside a listening
socket without `SO_REUSEPORT`, and listening on the old one again would let in connections from
before the key change.

The tests make the kernel itself refuse the bind, for each family and through a whole daemon's
`/readyz`, and hold a process at its descriptor limit. Five mutants show that they fail when the
outage, its family, its end, the log's bound or the kind of error is wrong.
