## 2026-12-02 (pathvectord: coordinated shutdown on SIGINT and SIGTERM, and no session before every listener is bound — issue #233)

A stop used to be abrupt: nothing handled SIGINT or SIGTERM, peers saw the TCP
connection die, and kernel routes stayed behind. And the configured peers were dialled
before the management and BGP listeners were bound, so a daemon that then failed to start
had already opened sessions.

Now, on SIGINT or SIGTERM, inside `[daemon] shutdown_deadline` (new, 1–300 s, default 5):
the management API refuses changes (`UNAVAILABLE`) and `/readyz` reports `shutting_down`;
every session is closed with Cease / Administrative Shutdown (RFC 4486 §4) carrying the
RFC 9003 reason from the new `[daemon] shutdown_message` (≤128 bytes, no control
characters) or the peer's own `shutdown_message`; work not yet sent or applied is
discarded rather than drained; and the kernel routes are withdrawn or kept by the new
`[daemon] shutdown_mode` (`"withdraw"`, the default, or `"retain"`). Where a peer
exchanged the RFC 8538 "N" bit, `withdraw` sends a Hard Reset (§3.1) and `retain` the
plain Cease, which leaves that peer to keep its stale routes. The daemon waits for each
session to write its NOTIFICATION and close the connection before it touches the kernel
or exits. The exit status is 0 if all of it finished in time (or the stop came before any
session started), 1 if not — including a NOTIFICATION that could not be written and, with
`retain`, a kernel change that could not be applied (a route still blocked by another
source's route after the final retry among them), and a session whose task had ended
before it could be handed its NOTIFICATION, whatever that task reported; a second signal
ends it at once with 1. A daemon that loses a task it cannot run without, SIGKILL and a crash are
still abrupt.

`pathvector-session`: `SessionEvent::Retired` now carries a `NotificationDelivery`
(`NotOwed`, `Written` or `NotWritten`) for the NOTIFICATION last asked of the session, and is
emitted only after the closing connection has written it or given up.

Startup now starts no session until the management server, the health listener and a BGP
listener are bound, so a failed start dials nobody.

Documented in `pathvectord/README.md` ("Stopping pathvectord"), `ARCHITECTURE.md`
("Shutdown") and `PRODUCTION_READINESS.md` (PR-3). Tests: `shutdown::*`,
`daemon::supervision_tests` (the sequence over mock sessions and a recording kernel,
including a session that never closes and a second signal), `fib::tests::finishing`,
and the real-process `pathvectord/tests/shutdown.rs` (idle, mid-convergence, a Graceful
Restart stale-route window, the replay hold, SIGINT, and the N-bit shapes) and
`tests/startup_failure.rs` (nothing dialled when a port is taken). Kernel route removal on
a real kernel is not covered by a real-process test: it needs `CAP_NET_ADMIN`, which
those tests refuse to run with.

`pathvector-e2e`: `wait_for_gobgp_rib_withdrawn` (and `_v6`) no longer take a failed
`docker exec`, a failed `gobgp` run or unreadable output for a withdrawn route. They read
`gobgp global rib -j` and count the prefix absent only from a successful observation
(`gobgp_rib_holds`), and fail at once otherwise. `wait_for_gobgp_rib_withdrawn_by` takes a
deadline fixed by the caller. The SIGTERM test checks that Graceful Restart was negotiated
for IPv4 unicast (`gobgp_gr_negotiated_for_ipv4_unicast`), that `docker stop` succeeded,
and that GoBGP dropped the route within 15 s of the signal.
