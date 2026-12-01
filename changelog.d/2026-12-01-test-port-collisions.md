## 2026-12-01 (pathvectord tests: a port taken between being chosen and being bound no longer fails a test)

Daemon tests chose a free port by binding port 0 and dropping the listener, then gave
the number to a daemon that bound it later. Another test or process could take it in
between, and the collision surfaced as something else. On macOS about 1 run in 50 of
the `replay_gate` and `restart` suites died with `the daemon did not come up ...
gRPC management API cannot listen ... Address already in use` (startup failure
`management_server_bind_failed`). A BGP or metrics port taken the same way is not fatal
to the daemon, which runs degraded (`bgp_listener_ipv4_down`, `metrics_exporter_down`),
so it showed up as a peer that never connected or a failed metrics scrape.

In CI, `a_stale_kernel_snapshot_holds_back_readiness_only_when_required` failed once in
3358 tests with `left: Degraded, right: Ok`. Its log has no daemon output (the assertion
printed only the status), so the cause follows from the code: that daemon has no health
port, metrics port or RPKI cache, and the fake kernel is healthy, so a lost BGP
listener is the only degradation it can report. The helper checked a port on IPv4 only
and the daemon binds both families, and the same file has failed on another CI run with
exactly `bgp_listener_ipv6_down: cannot bind [::]:...: Address already in use` (issue
253). The assertion now prints the whole report.

The daemon's behaviour is unchanged. The test harnesses now hear of a collision from
the daemon and start it again on other ports:

- `Site::start` (`pathvectord/tests/common/mod.rs`) picks the management port itself,
  and the BGP, metrics and health ports with `choose_bgp_port`, `choose_metrics_port`
  and `choose_health_port` (read back from `Daemon::bgp_port`, `Daemon::metrics_port`
  and `Daemon::health_port`). `Site::start_unattended` does the same for a daemon the
  test does not call (one with management TLS, say). It starts again, up to
  8 times, when the daemon's log says it could not bind one of them. A BGP port the test
  chose itself, in `Site::bgp_port`, is reported as taken instead of being a silent
  timeout. On macOS a daemon's wildcard bind succeeds beside another daemon's loopback
  listener on the same port, so a metrics port is also asked for a scrape: that was the
  `Connection reset by peer` in `a_partial_replay_waits_for_the_timeout`, whose cause
  issue 253 lists as unknown. The management API's answer counts only after the daemon has logged that it
  listens, so a different daemon on the port is not mistaken for this one.
- `start_free`, `start_free_with` and `start_free_after` in `supervision_tests.rs` do the
  same from the health report (a failed management, health or BGP listener bind, or
  one BGP listener lost). The metrics exporter is left out: the recorder it installs is
  the process's only one, so a second start in a process cannot install another.
- The daemon dials its peers before it binds the management port, so a start that is
  replaced can leave a connection at the test's peer, closed by a daemon that has gone.
  `Site::start` discards what the peers it dials have queued when it gives up on a start
  (`FakePeer`s register their listeners for this), so that `FakePeer::accept` and
  `is_dialled_within` see only the dials of the start that is kept, however soon it
  closes them. Found by a restart-suite run in which the second start's peer read the
  first start's connection.
- The BGP listener check covers both families: an IPv6-only collision also selects
  another port. A failure to bind IPv6 for another reason is not a collision.
- The metrics exporter installs the process's only recorder before the management API
  binds, so a start repeated in the same process is degraded from the first moment and
  would pass a test that waits for the exporter to be lost. `losing_a_running_metrics_
  exporter_is_degraded` therefore runs in a process of its own (`in_fresh_process`),
  which exits naming the taken port, and another process is started. It checks the
  exporter is healthy before it is aborted. `start_free_after` refuses a metrics port.
- The listener tests bind a loopback port of the system's choosing and keep the bound
  socket (`bind_bgp_listener` and `serve_bgp_listener`), instead of choosing and
  dropping one. The helper `run_bgp_listener`, which discarded a bind error, is gone.
- `closed_port()` gives the one test that needs a port nothing listens on a bound,
  non-listening socket, so connections are refused and nobody else can take it.

Proof: `pathvectord/tests/port_retry.rs` and `a_port_taken_before_the_daemon_binds_it_
is_replaced` offer ports that are held, one collision of each kind and then three in a
row, and check the daemon that comes back is on others. `TESTING.md` says how to pick a
port in a test that starts the daemon.

- `RoutePeer` takes the BGP port the daemon was started on: `RoutePeer::listen_for` sets
  `choose_bgp_port`, and `accept` and `take_over` are given the `Daemon` and dial its
  `bgp_port`.

Not changed here: `startup_failure.rs`, `certificate_rotation.rs`, `gr_restart_gobgp.rs`
(`GoBGP`'s config needs the port before the daemon starts) and `pathvector-e2e` still
choose a port and release it.
