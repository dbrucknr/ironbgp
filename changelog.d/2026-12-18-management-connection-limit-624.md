## 2026-12-18 (ironbgpd: management connections and requests are bounded — issue #624, ADR-096)

The management port took any number of connections, and so did the metrics port. A
flood of either could use every file descriptor of the process, and a BGP session that
reset then could not come back. The number of requests worked on at once, and so their
memory, was not bounded either.

- **`[daemon.management] max_connections`**, default 64. One more connection is closed;
  those that are open stay. Connections that have not finished the TLS handshake or sent
  anything are counted apart, at most 32, and the oldest makes way, so idle connections
  or ones without a certificate do not keep a client out.
- **Requests past a limit for their kind are refused with `ABORTED`**: 4 `OriginateRoutes`,
  4 `WithdrawOriginatedRoutes`, 64 of each single change, 16 other changes, 48 reads, 8
  `WatchRoutes`, 16 `WatchPeers`. Nothing of the request was applied: send it again after a
  pause. **A client that sends more than this at once has to handle it.** Withdrawals have
  places of their own, so originations cannot hold one up.
- **The metrics port** serves at most 16 connections at once, as the health port does, closes
  each after its scrape, and answers only `GET` and `HEAD`.
- **At startup** the daemon warns if its limit on open files is lower than its configuration
  can need. The example systemd unit sets `LimitNOFILE`.
- A client whose host has vanished is found by TCP keepalive, after about 2 minutes.
- **Metrics:** `ironbgpd_management_connections`,
  `ironbgpd_management_connections_refused_total{reason}`,
  `ironbgpd_management_accept_errors_total`,
  `ironbgpd_management_requests_refused_total{kind}`,
  `ironbgpd_http_connections_refused_total{listener}`.
