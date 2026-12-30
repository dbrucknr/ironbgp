## 2026-12-23 (ironbgp-sys: IPv4 routes the kernel drops with a link leave the snapshot — issue #184)

When a link is set down, an interface loses its last IPv4 address or a nexthop object is deleted,
Linux removes the IPv4 routes through it without `RTM_DELROUTE`. The snapshot kept them, so next
hops through a link that was down still resolved (RFC 4271 §9.1.2.1 requires "the state of the
referenced interface is up"), and with `fib_install = true` the daemon's own IPv4 routes through the
link did not return when it did.

The snapshot now hears of links, IPv4 addresses and nexthop objects on a second netlink socket and
reads the table again when one goes (`DegradedCause::RoutesFlushed`). The kernel announces each
before it removes the routes, so an IPv4 dump first waits until the kernel has finished.

**What operators will see:** IPv4 routes, originated ones included and whatever `fib_install` says,
are withdrawn while the link their next hop is on is set down, as IPv6 ones already were. `/readyz`
reports `kernel_fib_tracking_unavailable` for a moment (100 ms, up to 10 s if it keeps happening)
whenever any link goes down or an IPv4 address is removed. That is logged at INFO, and at WARN once
four attempts have not settled it; so is a table that changed while it was read, until now a WARN.

Not covered: a link that only loses its carrier, and a link that is back before the table is read
again, after which the daemon's own IPv4 routes through it stay missing.

`kernel_fib_flush_netns` (new, in CI) checks each case against the kernel, and `fib::kernel_tests`
that the daemon's routes come back with their link.
