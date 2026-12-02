## 2026-12-01 (pathvector-mrt: exact completion time via End-of-RIB, RFC-checked drop counts)

`just mrt` used to call the RIB converged once a full `watch_routes` snapshot
had stopped changing for 200 ms. Each snapshot streamed the whole table back
(about 2 s at 1.1M routes), and holding it made the daemon deep-copy its
Loc-RIB on its next write. So the reported "RIB convergence" measured mostly
the measurement, about 2 s coarse, and its label said it started at the
announcement's start when it started at its end.

The replayer now sends the IPv4 End-of-RIB marker after the table (RFC 4724 §2
recommends it "upon completion of the initial update" even without Graceful
Restart) and polls `GetPeer` until `eor_ipv4_received`. UPDATEs from one peer
are applied in order and `GetPeer` reads under the state lock, so this is the
moment the whole table has been applied, to within `--poll-ms`. The report
splits send time, processed time, and drain lag.

It also predicts which routes a conforming receiver must keep out of its
Loc-RIB, each rule from an RFC clause (`pathvector-mrt/src/expect.rs`: RFC 7606
§3(d), §7.2, §7.3, §7.8; RFC 5065 §5; RFC 7607 §2; RFC 9774 §3; RFC 4271
§6.3, §9.1.2; RFC 7999 §3.3), and compares the daemon's Adj-RIB-In and Loc-RIB
counts against it. On a current RIS dump the 296 routes left out are exactly
208 AS_SET routes and 88 BLACKHOLE routes on a session without an agreement;
the README's old explanation ("multiple peer views per prefix") was wrong,
since the parser keeps one view per prefix.

Also: daemon memory with `--daemon-pid`; skipped IPv6 prefixes are reported;
the replayer waits for the daemon instead of the recipe's `sleep 1`.

The MRT fixture now sets `fib_install = false`. Unprivileged, the daemon
tried to install every replayed route, failed with EPERM, journaled each
attempt beside the fixture, and spent the next start removing them one at a
time, long enough to time out the replayer.
