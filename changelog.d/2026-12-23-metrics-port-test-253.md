## 2026-12-23 (ironbgpd tests: a metrics-port test starts again when its BGP port is taken — issue #253)

`a_metrics_listener_that_cannot_be_bound_is_degraded` failed once, on a busy machine, with
`no_bgp_listener`: it chose a free BGP port, released it, and another process took it before the
daemon bound it (TESTING.md lesson 6). It now starts through `start_tuned`, which starts the daemon
again on other ports when one other than the metrics port is taken.
