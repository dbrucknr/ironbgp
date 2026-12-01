## 2026-11-30 (tests: next-hop resolution with a non-default `fib_table` — issue #186)

Added `pathvectord/tests/fib_table_next_hop/`, which runs the daemon between BIRD
peers in separate network namespaces and records what is selected, advertised and
installed with `fib_table` at its default, an empty table, a table holding covering
routes, and 0. No daemon behaviour changes.

It records that with a non-default table, next hops are resolved against that table
alone, so an empty one holds back IPv4 routes whose next hops the host reaches through
`main`. It also records two separate gaps: a route whose next hop is behind a gateway
is advertised but not installed (RFC 4271 §5.1.3), and IPv6 origination ignores the
supplied next hop.
