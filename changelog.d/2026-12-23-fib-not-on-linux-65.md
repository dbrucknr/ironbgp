## 2026-12-23 (ironbgp-sys, ironbgpd: off Linux, the daemon says that no route is installed — issue #65)

With `fib_install = true` (the default) on macOS, every kernel write succeeded and did
nothing, and neither the log nor the health report said so. Opening the route writer there now fails,
as it does on a Linux host without netlink: the daemon starts, warns that learned routes are
advertised but not installed, and reports `kernel_fib_unavailable`. The gauges of routes not
installed have no series instead of a 0. With `fib_required = true` it does not start, as
before.
