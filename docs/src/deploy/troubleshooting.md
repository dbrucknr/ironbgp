# Troubleshooting

> **You'll need to know:** how to read [Health and monitoring](health.md), how to run
> the [CLI](../commands/daemon-cli.md), and what a [NOTIFICATION](../glossary.md#notification)
> and the [Adj-RIB-Out](../glossary.md#adj-rib-out) are.

Each entry below starts from what you see, says how to confirm it with a log
line, a metric or a command, then gives the cause and the fix. The log
messages are quoted from the code, so you can search for them. Start with
`ironbgp peer list`, `curl -s http://127.0.0.1:9180/readyz` and the
daemon's log: by default it has every warning, each session's ups,
downs and NOTIFICATIONs, and why a connection failed ([Logging](logging.md)).

For more detail on sessions and connections, run with
`RUST_LOG=info,ironbgpd=debug,ironbgp_session=debug`. The log levels are described in
[Building and running](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#building-and-running).

## A session won't establish

`ironbgp peer list` shows the peer `Idle`; `ironbgpd_bgp_session_up` is 0.

Look first for `connection to the peer failed` in the log. A connection that
fails before the session is up says why, and when the next attempt is due:

```text
INFO session{peer=192.0.2.1 peer_as=64496}: ironbgpd::session: connection to the peer failed peer=192.0.2.1 fsm_state=Connect cause="could not connect: Connection refused (os error 111)" next_attempt="in 104.6s" failures=1
INFO session{peer=192.0.2.1 peer_as=64496}: ironbgpd::session: connection to the peer failed peer=192.0.2.1 fsm_state=OpenSent cause="the peer closed the connection" next_attempt="in 97.2s" failures=2
```

| `cause` | What to check |
|---|---|
| `could not connect: Connection refused` | The peer's host answers, but nothing accepts BGP there: BGP is not running or is still starting, the peer's `port` is wrong, or a firewall rejects the connection |
| `could not connect: No route to host` or `Network is unreachable` | This host's route to the peer, the link and the interface; a firewall can answer this way too |
| `no answer to the connection attempt before the ConnectRetryTimer expired`, or `could not connect: Connection timed out` | Our packets or the replies are dropped: a firewall, a wrong address, a peer that is down, a TTL too low for a peer several hops away (see the table below), or a TCP MD5 password that differs or is set on one side only |
| `the peer closed the connection`, or `error reading from the peer: Connection reset by peer`, or `error writing to the peer: …`, with `fsm_state=OpenSent` | The peer accepted the connection and dropped it before sending its OPEN. It may be restarting, in which case the next attempt works. If it goes on, the peer probably has no neighbor configured for the address we connect from: look at its log |
| The same with `fsm_state=OpenConfirm` | The peer sent its OPEN, then dropped the connection without a NOTIFICATION: look at its log |
| `could not connect: …` about TCP MD5 or the TTL | This host could not set up the socket; an ERROR line just before says more. See the table below |

A peer that stays down doesn't fill the log. The first failure, each change of
`cause` or `fsm_state`, and a reminder every hour are logged, at most five
lines in any hour besides the first; `failures` counts every attempt since the
session was last up. The attempts in between are at DEBUG: run
with `RUST_LOG=warn,ironbgpd::session=debug,ironbgpd::route=info` to see each one. The wait is `connect_retry_time`
(120 s by default), or the shorter
[automatic restart](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#automatic-restarts)
delay after a failure in `OpenConfirm`.

| Confirm | Cause | Fix |
|---|---|---|
| Log: `NOTIFICATION received` with `notification=OPEN Message Error/...` (logged by default, once per attempt): the peer is refusing our OPEN | Usually a mismatch: the AS we send is not the one the router expects (OPEN error Bad Peer AS), or a capability one side requires and the other lacks (Unsupported Capability) or an incompatible BGP Role | Compare both ends: our `local_as`/`remote_as` against the router's, the capabilities it requires, and `role` |
| Log: `the peer refused the Capabilities parameter` | The peer does not support BGP capabilities. ironbgpd tries once without them, which gives IPv4 unicast only, or logs what rules that out (`reason`). While such a session is up, `ironbgp peer get` says so and `ironbgpd_bgp_session_without_capabilities` is 1 | Upgrade or reconfigure the peer. To accept a session without capabilities, remove the setting named in `reason` |
| Log: `NOTIFICATION sent` with `notification=OPEN Message Error/...`: we refuse the peer's OPEN | We check the peer's OPEN: AS must equal `remote_as`, AS 0 is Bad Peer AS (RFC 7607), a zero BGP Identifier, or an iBGP peer with our own `bgp_id`, is Bad BGP Identifier (RFC 6286 §2.2), and a hold time of 1 or 2 is unacceptable (RFC 4271 §6.2) | Fix the value on whichever side is wrong |
| Log: `refusing to connect to <peer>: TCP MD5 is required but cannot be enforced: <reason>` | `md5_password` is set and this host cannot enforce TCP MD5 (kernel without `CONFIG_TCP_MD5SIG`, or not Linux), with `tcp_md5_enforcement = "required"` | Run on a kernel with TCP MD5, or remove the password on both ends. `"best-effort"` connects unauthenticated, which defeats the purpose |
| Log: `TCP MD5 key setup failed` | The kernel refused the key | The error is in the line |
| Nothing at all on the router, no inbound attempt in our debug log | The connection never arrives: firewall, wrong `port`, or our listener is not on 179 (`bgp_port`, which needs `CAP_NET_BIND_SERVICE`) | Check reachability both ways. `BGP listener failed; dial-only for this address family` at startup means we can only dial |
| `/readyz` shows `bgp_listener_ipv4_down` or `bgp_listener_ipv6_down`; log: `BGP listener cannot be bound again after a TCP MD5 key change` (at most every 10 s) | Adding a peer with a password, or changing one, replaces the listening socket, and the new one could not be bound. The `error` in the line says why: another process took the port, or the daemon no longer may bind it (`CAP_NET_BIND_SERVICE`) | Remove the cause. The daemon retries every 100 ms and logs `BGP listener bound again` |
| eBGP peer more than one router hop away: our dials time out, and the router's connections never get our OPEN | Since #338 an eBGP session sends at TTL 1 unless told otherwise, so its packets die at the first router | Set `ebgp_multihop` to the number of hops (`traceroute` to the peer counts them), or `ttl_security_hops` if the router uses GTSM ([Session TTL](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#session-ttl-ebgp-multihop-and-gtsm)) |
| With `ttl_security_hops`: the TCP connection opens but nothing more happens, and `TCPMinTTLDrop` in `/proc/net/netstat` rises | The router's packets arrive below `256 − ttl_security_hops`: it is farther away than configured, or it does not send at 255 (GTSM not configured on its side) | Configure GTSM on both ends with the same hop count |
| Log: `not connecting: the session's TTL could not be set`, or `rejecting incoming connection: the session's TTL could not be set on it` | The kernel refused `IP_TTL` or `IP_MINTTL` | The error is in the line |
| Debug log: `rejected inbound BGP connection from unknown peer` | A router connects from an address no `[[peers]]` entry has | Configure the peer by the address the router connects from |
| Log: `rejecting inbound BGP connection: …` | An inbound connection was refused, for the reason given (for example its TCP MD5 key). Only the first five in an hour are logged one by one; `ironbgp_session_connections_refused_total` counts them all | Read the reason |
| Log mentions `BGP collision` | Both sides dialled at once; RFC 4271 §6.8 keeps one connection. Normal and transient | Only a problem if it repeats; then compare `bgp_id` on both ends |
| Log: `max-prefix: no max_prefixes_restart configured, so the session stays down until StartPeer, …`, or `held down after max-prefix — rejecting session` | The peer sent more prefixes than `max_prefixes_v4`/`_v6` allow, and the session is held down | Find out why it sent them. Then `StartPeer` (gRPC) or restart the daemon ([Configuration](configuration.md#a-prefix-limit-on-peers-you-dont-expect-routes-from)) |
| Log: `the peer keeps refusing the session with a Cease; no more automatic restarts until the session is started again (RFC 4486 §4)` | The router refused the session with a Cease `automatic_retry_limit` times in a row (for example it was administratively shut down) | Once the router accepts again, `StartPeer`. Consider `automatic_retry_limit` for planned maintenance windows ([Automatic restarts](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#automatic-restarts)) |
| Log: `holding BGP sessions: none is dialled or accepted until CompleteReplay or the replay timeout`; `ironbgpd_sessions_held` is 1 | `replay_timeout` is set and the controller has not called `CompleteReplay` yet | Expected after a start. If the controller never calls it, sessions start at the timeout with `replay timeout passed without CompleteReplay: starting BGP sessions with the routes originated so far; End-of-RIB is withheld until CompleteReplay` |
| `/readyz` degraded with `replay_incomplete`; `ironbgpd_replay_incomplete` is 1 and `ironbgpd_sessions_held` is 0 | The replay timeout started the sessions and the controller has not called `CompleteReplay` since. No End-of-RIB is sent until it does, so a [Graceful Restart](../glossary.md#graceful-restart) peer keeps what it retained, stale, up to its own stale timer ([ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)) | Find out why the controller has not completed its replay (`ironbgpd_replay_incomplete_seconds` says how long it has been). Once it has sent its whole set, call `CompleteReplay`. With no controller at all, set `replay_timeout = 0` |
| `reason="send_hold_timer_expired"`; log `Send Hold Timer Expired: no BGP message could be sent to the peer; closing the session` | The peer's TCP took no whole message for the SendHoldTime, at least 8 minutes (RFC 9687; on Linux a message counts once the peer's TCP has acknowledged it, ADR-067) | Look at the peer, not this daemon |

The full list of what each session end means is in the
`ironbgpd_bgp_sessions_terminated_total` row of the
[Metrics reference](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#metrics-reference).

## Routes are not reaching the peer

The session is Established, but the router lacks routes: `ADV` in
`ironbgp peer list` (Adj-RIB-Out) is lower than expected, or
`ironbgpd_bgp_adj_rib_out_prefixes{peer}` is.

| Confirm | Cause | Fix |
|---|---|---|
| `ADV` is 0 for an eBGP peer | `export_default` is `reject`, the RFC 8212 default for eBGP: nothing is sent unless policy allows it | `export_default = "accept"` (or `ironbgp policy set-export <peer> accept`, which is saved and overrides the file across restarts) |
| `ironbgp route list-originated` shows the route; `ironbgp route best <prefix>` does not, or names another peer | The originated route is held but not selected. Its next hop must resolve in `next_hop_table`; one that does not resolve is not advertised | Give the host a route to the next hop (connected, static or default). A `blackhole` route covering the next hop makes it unresolvable ([Kernel routing tables](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#kernel-routing-tables)) |
| Log: `route not selected: installed, it would take over the resolution of its own next hop` | The route would resolve its own next hop: a self-recursive route, excluded from selection ([ADR-007](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-007--self-recursive-routes-are-excluded-from-selection)). Only learned routes are: an originated one may cover its next hop | Have the peer send it with a next hop outside the prefix, or install routes in a `fib_table` apart from `next_hop_table` |
| The router has the route but with our address as next hop, not the one the controller gave | `originated_next_hop_v4`/`_v6 = "rewrite"`, the default: an eBGP peer is sent the session's own address (RFC 4271 §5.1.3). `route originate` prints the peers that are sent something else | Set the peer to `"preserve"` if it should receive the requested next hop ([ADR-018](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit)) |
| `OriginateRoute` fails with `FAILED_PRECONDITION` | `--exact-next-hop` (in the API, `next_hop_requirement = NEXT_HOP_REQUIREMENT_EXACT`) was asked for, and some established peer would be sent a different next hop; nothing was originated | As above: `"preserve"` toward that peer, or drop the exact requirement |
| IPv6 routes reach iBGP but not eBGP peers | The session runs over IPv4 and `local_ipv6` is unset, so it has no IPv6 next hop (a WARN at session up; `ironbgpd_bgp_ipv6_next_hop_missing{peer}` is 1) | Set `local_ipv6`, or peer over IPv6 |
| A change to a route the router already has arrives seconds late; first announcements and withdrawals are prompt | The peer has an `advertisement_interval` (MRAI) set; there is none by default. `ironbgpd_bgp_mrai_held_total{peer}` grows | Remove it, or set `0`, on that peer ([ADR-091](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends)) |
| Routes arrive, but slowly; `ironbgpd_bgp_outbound_oldest_pending_seconds` and `_pending_prefixes` stay high | The peer is being sent a full table, or is reading slowly. A full send is paced; changes made during it wait behind it | Compare `ironbgpd_bgp_initial_export_seconds` with the [recorded results](../performance/index.md); look at the peer's read rate |
| The same, with `send_rate_limit` set on the peer | Expected during a load: it is sent no faster than the limit. Ordinary batches wait too | [Limit how fast a peer is sent routes](send-rate-limit.md#after-you-set-it) |
| `ironbgpd` sent a change at once, but the router acted on it seconds later, during a large load | The router reads routes faster than it installs them, and the change waits in its queue | [Measure it](send-rate-limit.md#measure-your-router), and consider `send_rate_limit` |
| The routes vanished when the daemon stopped, crashed or came back | Originated routes are **not persisted**, and the router keeps its copy only if both sides are set for it | Make the controller replay after every start ([PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes)), and see [When it goes wrong](graceful-restart.md#when-it-goes-wrong) |

## FIB errors

Only with `fib_install = true` on Linux.

| Confirm | Cause | Fix |
|---|---|---|
| `ironbgpd_bgp_fib_write_failures_total` rising; log `FIB install failed; the route is selected and advertised but not installed: <error>` | The kernel refused the write. `EPERM` means the daemon lacks `CAP_NET_ADMIN`; it also warned of that when it started | Grant `CAP_NET_ADMIN`, or set `fib_install = false` if this host should not forward on the routes. The route is still advertised meanwhile ([#317](https://github.com/dbrucknr/ironbgp/issues/317)) |
| `ironbgpd_bgp_fib_routes_blocked` > 0; `/readyz` lists `kernel_fib_routes_not_applied` | Another route (static, IGP, connected, another speaker's) has the same prefix in the table; the daemon never replaces a route it did not add | Remove the other route if it should not be there; the BGP route is installed within 30 s after it goes ([Routes the daemon did not add](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#routes-the-daemon-did-not-add)) |
| Log: `next hop does not resolve apart from this route; not installed` | The route's next hop resolves only through the route itself | As for self-recursive routes above |
| `/readyz` 503 with `kernel_fib_journal_unwritable`; `ironbgpd_bgp_fib_journal_failing` is 1 | The route journal cannot be written, so **no kernel route is changed at all**, withdrawals included | Repair the storage; recovery needs no restart (the log says `the kernel route journal can be written again; applying what waited`). Treat it as a forwarding fault and move traffic away if it persists ([The route journal](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#the-route-journal)) |
| Exit 1 at startup: `cannot use the kernel route journal <path>: …` | The journal's directory is not writable (for example a read-only configuration mount) | Set `fib_journal` to a writable path (a tmpfs is enough), or `fib_install = false` |
| Exit 1 at startup, and from `check`: `the FIB journal <path>: …` with `it is in format version`, `not a route journal` or `is damaged` | The file is another version's, another file, or damaged. It may name routes still in the kernel, so it is not replaced | Start the version that wrote it; or remove the routes and then the file. After a reboot the routes are gone, and the file can just be deleted |
| Startup log: `FIB integration unavailable: <error> — running without kernel route install`; `/readyz` degraded with `kernel_fib_unavailable` | The route writer could not be opened, as always off Linux, and `fib_required = false`. Learned routes are still selected and advertised, but none is installed, and any a previous run left in the kernel stay | Fix the error and restart; set `fib_required = true` where forwarding depends on these routes, so the daemon is not ready instead |
| `/readyz` lists `kernel_fib_tracking_unavailable` with `the kernel routing table was not read` | No netlink socket could be opened at startup (a sandbox that forbids `AF_NETLINK`, or no file descriptors left). No next hop but an IPv6 link-local one resolves, so other routes, originated ones included, are not advertised | Allow `AF_NETLINK` (systemd: `RestrictAddressFamilies`) or raise the limit, and restart. It is not retried |
| Log: `a check found the snapshot different from the kernel's table, with no loss reported`; `ironbgpd_fib_snapshot_checks_total{result="diverged"}` rose | The daemon's copy of the kernel table missed a change that nothing reported as lost. Linux 6.16 and later can notify changes to an IPv6 multipath route in the wrong order | None needed: the table is read again. Until then, up to 10 minutes, routes through the prefix in the log may have been withheld, or advertised when they should not have been |
| Startup log: `the table holds BGP routes this daemon has no record of adding; they are left alone, …` | Routes from a version without the journal, or from another speaker | See "Upgrading from a version without the journal" in [The route journal](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#the-route-journal) |

## A stop exits 3, or the router keeps our routes after a stop

The process exits with status 3 after SIGTERM in `withdraw` mode, or the router still holds
our routes as stale after the stop.

| Confirm | Cause | Fix |
|---|---|---|
| Exit status 3; log `close drain expired, NOTIFICATION delivery not confirmed: the peer did not end the connection` for the peer, and `ironbgpd stopped, but NOTIFICATION delivery not confirmed` | The peer had not ended its side of the connection by 250 ms before `shutdown_deadline`, so it may not have read the Cease. If it sends anything after the daemon closes, the connection is reset and its TCP discards the unread Cease; a Graceful Restart peer then keeps our routes as stale until its restart timer ends (RFC 4724 §4.2). A router busy reading a large table can take seconds to reach the Cease | Check the router for our routes; they go when its restart or stale timer ends, or clear the neighbour there. Raise `shutdown_deadline` above the time the router takes, and the service manager's stop timeout above that ([Stopping ironbgpd](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#stopping-ironbgpd), ADR-075) |
| Log: `log lines were lost`, or `ironbgpd_log_lines_dropped_total` rising | Nothing was reading the daemon's standard output, or not fast enough, or it could not be written | [When the log is not read](logging.md#when-the-log-is-not-read) |
| Exit status 1 | Something was not done: the log line at `ERROR` says which | See the line |

## Degraded start after a planned restart

Only with `forwarding_state_after_restart = true`
([ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
In every case below **this start cleared the Forwarding State bit**, so a
[Graceful Restart](../glossary.md#graceful-restart) peer removes the routes it
kept for us when the session returns, before the replay arrives. The daemon
still starts and is ready; `/readyz` reports `degraded`.

| `/readyz` reason | Log | Fix |
|---|---|---|
| `planned_restart_record_unwritable` | `the planned-restart record cannot be written: forwarding_state_after_restart has no effect, …` | Make the record's directory writable by the daemon's user, or set `planned_restart_record` to a state directory |
| `planned_restart_record_stuck` | `the planned-restart record cannot be removed: this start clears the Forwarding State bit; …` | Make its directory writable. If the detail says "NOT tainted", delete the record by hand so a later start cannot believe it |
| `planned_restart_record_not_a_file` | `the planned-restart record path is not a regular file, …` | Remove what is at that path, or point `planned_restart_record` at a plain path |
| `restart_detection_unavailable` | `restart detection is unavailable: the restart marker …` (WARN) | Put the marker on persistent storage the daemon's user can write: make its directory writable, or set `restart_marker` to a path in a state directory (`/var/lib/ironbgpd/restart-marker`). A symlink or directory at the path is left alone: remove it. Until fixed, every start clears the Restart State bit |
| `planned_restart_record_not_durable` | `the planned-restart record was removed but its directory could not be flushed, …` | Check the filesystem holding the record |

A start refused with `forwarding_state_after_crash = "store" (or true) was
removed`, or for `originated_route_store`, has a configuration for an earlier
version. The warning `the originated-route store … was left by an earlier
version` is about that version's file. For both:
[PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#coming-from-a-version-with-the-originated-route-store).

On the stop side, `cannot record the planned restart: the next start clears
the Forwarding State bit, …` means the record was never written. The
procedure and its limits:
[PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#setting-the-f-bit-after-a-planned-restart-opt-in).

## Near the limit on originated routes

Only with `max_originated_routes_v4` or `max_originated_routes_v6` set
([ADR-093](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).
**Don't restart the daemon**: nothing is wrong with the routes it has, and a
restart loses all of them. `ironbgp route limits` shows each family's limit,
count and room left.

| Confirm | Cause | Fix |
|---|---|---|
| `/readyz` degraded with `originated_routes_near_limit`; log `originated routes are near their limit; …` (WARN) with `originated` and `limit` | The family is at `originated_routes_warn_percent` (default 90) of its limit or above | Withdraw routes that are no longer needed, or plan a higher limit: raise the router's maximum-prefix first, check the host's memory, then restart when losing the table is acceptable |
| Log `NOTIFICATION received … Cease/Maximum Number of Prefixes Reached`, with Graceful Restart perhaps as `Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)`, and the limit in `prefix_limit` if the router states it; `ironbgpd_bgp_session_up` 0; `/readyz` still ready | The **router's** own maximum-prefix limit was reached first, and it dropped every block | Withdraw below the router's limit. If the session does not return by itself, clear it at the router (`clear bgp`). Then set the limit here below the router's |
| A call fails with `RESOURCE_EXHAUSTED` naming the setting; `ironbgpd_originated_routes_refused_total` rises; log `originations refused: …` (WARN, at most every 10 s) | The call would have passed the limit, so none of it was applied | The same. These routes are not in place until a call for them succeeds |

## A watch stream ends with "fell behind"

Only a daemon from before 2026-12-23 does this: it ended a `WatchPeers` stream
(or `ironbgp watch peers`) with `DATA_LOSS` when the reader was more than 1024
signals behind, and every route change was a signal. Reconnect, and upgrade the
daemon. A slow reader of either watch stream now catches up: it is sent each
changed peer or prefix as it is when it reads. How far behind route watchers are
is `ironbgpd_watch_routes_pending_prefixes`.

## A removed peer stays listed

`RemovePeer` answers once the removal is accepted. The peer goes, with its
routes, when its session has ended, normally within a few seconds. Until then
it is listed, its routes stay in use, and `AddPeer` for the address is refused
("its removal is in progress"), so that a new session never meets the old one.

| Confirm | Cause | Fix |
|---|---|---|
| Log `the session's command queue is full: …` (WARN) for the peer; `ironbgpd_session_command_queue_full_total{peer}` rises | The peer's session has stopped taking commands. This is a defect of ironbgpd: no peer is known to be able to cause it. Other peers are not affected | Report it, with the log. Only a restart of the daemon ends the session, and [what a restart costs](graceful-restart.md) applies to every peer. A removal that was saved stays removed after it |

## Still stuck

- Readiness reasons and their meaning:
  [ARCHITECTURE.md, Supervision and health](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md#supervision-and-health).
- Known gaps that may be what you are seeing:
  [PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md)
  and the [open issues](https://github.com/dbrucknr/ironbgp/issues).
- Rolling back to the previous daemon:
  [Pilot, Roll back](pilot.md#roll-back).
