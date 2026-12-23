## 2026-12-23 (ironbgpd, ironbgp-sys: the installed-routes gauge is what the kernel holds — issue #319)

`ironbgpd_bgp_fib_routes_installed` was adjusted by one for each kernel write, by a guess at what the
write changed. Withdrawing a route that was blocked, unresolved, refused or never installed lowered
it, below zero if nothing was installed (every originated IPv6 route did this with
`fib_install = true`). A null route in place of a unicast one, or written again, raised it.

The gauge is now set, after every write, to the number of routes the writer holds, which it counts
as it adds and removes them (`FibWrite::held_count`, new, with a default for other implementations).
A route whose delete failed counts until it is gone.

`fib::kernel_tests` compares the gauge with `ip route` after each of 18 transitions and a withdrawing
shutdown, in both families; before the change most of them were wrong.
