# Changelog

All completed implementation items, extracted from TODO.md and organized by completion date.

---

# v0.2.0-rc1

The short version: [RELEASE_NOTES.md](RELEASE_NOTES.md).

## 2026-12-30 (deploy: Prometheus, Grafana and Alertmanager, ready to start)

- `deploy/monitoring/compose.yml` starts Prometheus, Alertmanager and Grafana with the
  alert rules and two dashboards loaded: **overview** (is anything wrong) and **a
  change's journey** (where a change waits). `targets.yml` says which daemons to read.
  All three listen on loopback only.
- The two dashboards moved there from `lab/soak`, which shows the same files. The
  journey no longer has the panel that only a soak could fill.
- New page: [Set up monitoring](docs/src/deploy/monitoring.md). The alerts' section
  of the health page moved to it.

---

## 2026-12-29 (ironbgpd: say when urgent changes do not get out — issue #806)

`/readyz`, `ironbgpd_peer_condition` and the log report `peer_urgent_changes_waiting` for a peer once a single or urgent
change has waited 5 seconds to be handed to its session (ADR-126). A slow load, or one with a `send_rate_limit`, never
raises it. The daemon stays ready.

Tests: against the binary, one single change behind a peer that has stopped reading, and a slow load with single changes in
it. Each has controls.

---

## 2026-12-29 (ironbgpd: a single change takes the room it finds — issue #834)

A route originated or withdrawn by a call of its own goes ahead of a backlog (ADR-082). But the pump ran first, so with room
in the session's queue the backlog got it, and the change went with the next room. Now it is put ahead before anything is
sent, as urgent changes are. Only the sessions the change is for are pumped.

---

## 2026-12-29 (ironbgpd: what is owed to nobody does not stay pending — issue #834)

A prefix announced and withdrawn again before its UPDATE went stayed in the session's list of pending prefixes until the
session had room, and so did a time for each batch of changes. With a peer that takes nothing, both grew with every new
prefix. Such a prefix is now dropped at once, and a batch's time when nothing of the batch is pending.

---

## 2026-12-29 (ironbgpd, ironbgp-session: say when a peer has stopped reading — issue #806)

A peer that stopped reading counted as up until the `SendHoldTimer` ended its session, after 8 to 9 minutes. `/readyz`,
`ironbgpd_peer_condition` and the log now report `peer_not_taking_updates` once its TCP has acknowledged nothing for 10
seconds, and clear it when it does again (ADR-125). The daemon stays ready. Linux only.

`ironbgp-session` looks at what was acknowledged every 2 seconds while anything is outstanding, no longer every 60. So a
peer that never reads again is closed after 480 to 482 seconds instead of up to 540. `SessionUpdates` has a new
field, `progress`.

Tests: against the binary, a peer that stops, then reads slowly; and a healthy peer that is sent one route and then
nothing. Each has controls.

---

## 2026-12-29 (ironbgpd: say when a peer is down or keeps dropping — issue #806)

`/readyz` could answer "ok" while no peer had a session. It now reports two degraded reasons, which name the
peers and say since when: `peer_down`, for a configured peer without a session for `[daemon] peer_down_after`
(new, 60 seconds unless set), and `peer_flapping`, for one whose sessions have ended three times within 15
minutes. The daemon stays ready and answers 200: a restart cures neither (ADR-124).

`ironbgpd_peer_condition{peer, condition}` has the same names, and the log has a line when one is raised and one
when it clears. Sessions held by `replay_timeout` are not down until they are released.

Tests: unit tests of the times with a controlled clock, and two tests against the binary, each with controls.

---

## 2026-12-29 (tests: the system model knows the Partial bit)

The system model did not know the Partial bit (RFC 4271 §5), so it took a route whose OTC changed from one we attached to one
the peer sent for the same route. `ironbgpd` rightly sends that change (ADR-119), and a random case on CI in which it waited
for a `send_rate_limit` failed. The model now keeps the bit and checks it on every route a peer is sent. No change to the daemon.

---

## 2026-12-29 (docs: Labs 3, 4 and 6 run for real, and a new Lab 7, "Under attack")

Labs 3, 4 and 6 were predictions; they have now been run end to end and
corrected. The largest corrections: `containerlab stop` takes the link away
before ironbgpd can say goodbye, so Lab 3 stops with `docker stop` and shows
FRR keeping the route as stale; Lab 4's table was too small to see the queue;
in Lab 6 a refused configuration makes the container restart, not exit.

Lab 7 blocks an address while a slow router is still taking 400,000 routes,
with an ordinary and an urgent change, then resets the session.

The kernel can hold more than 64 KiB of unsent data for a session, since the
last write can pass `TCP_NOTSENT_LOWAT`; the flow model and chapter 5 now say
so.

---

## 2026-12-29 (ironbgpd, e2e, labs: missing capabilities, and no more root — part of issue #239)

ironbgpd now warns when it starts, at the default log level, if its configuration needs a capability that it does not
hold: `CAP_NET_ADMIN` with `fib_install = true`, or `CAP_NET_BIND_SERVICE` for a `bgp_port` that is privileged on the
host. Before, a container without `NET_ADMIN`, or one that lost it to `no-new-privileges`, said nothing until the
first route failed to install.

The deploy guide's fallback of running as root with other capabilities dropped did not work with the configuration in
`/etc/ironbgpd`, which that root cannot open. The guide now says where to put it.

The e2e harnesses and the labs ran the daemon as root. They now run it as the image's own user: the harnesses make its
configuration readable and change routes with `docker exec --user=0:0`, and the labs' entrypoints set up the
interfaces as root and start the daemon with `setpriv`. A test fails if a harness names another user.

---

## 2026-12-29 (deploy: a playbook that collects what is needed to look into a problem — part of issue #275)

`deploy/ansible/collect.yml` copies the state of `ironbgpd` and its host to one archive on your
computer: configuration, sessions, health, metrics, logs, memory and clock. It changes nothing on
the host, lists what it could not read, and keeps nothing at all if a peer's password is found in
any file.

---

## 2026-12-29 (deploy: alert rules for Prometheus, and email — issue #806)

`deploy/monitoring/ironbgp-alerts.yml` holds 23 alert rules, with an example
Alertmanager configuration that sends them by email. They replace the loose
examples in the health documentation, two of which would have missed the first
failure: the counter appears with it, and `increase()` sees no rise in that.

CI checks that every metric, label and label value in the rules exists in the
source, tests each rule with `promtool`, and starts a daemon to see that the
series are there before anything has gone wrong.

New metric: `ironbgpd_start_time_seconds`, so that a restart can be seen on a
daemon too quiet for its counters to show one.

---

## 2026-12-28 (ironbgp-lab: the soak can send its loads at a chosen rate — part of issue #286)

`ironbgp-lab soak --load-rate N` sends each full load at no more than N routes a
second. Without it a load goes as fast as ironbgpd takes it, as before. Bursts
are not slowed. The report's first line names the rate.

---

## 2026-12-28 (ironbgp-lab: the soak times blocks made during a load — part of issues #286 and #789)

The origination soak measured when a change reached the router during a full
load, but a block's effect on traffic only after the load or at rest. Now eight
probe addresses of their own are blocked one by one while each load is being
sent. `soak.blocking` reports how soon each stopped traffic, apart for the first
load, whose routes are all new to the router. There is no limit on that time,
much of which is the router's; a block that has no effect before it is ended,
or that leaks afterwards, fails.

The soak's catalogue version is now 2. A run made before this is judged as it
was.

Tests: a slow block passes and is reported; one that leaks, one without effect
and one never sent each fail; a run without such blocks is judged without them.

---

## 2026-12-28 (ironbgpd: a limit on how fast a peer is sent routes — part of issue #789)

A router can take routes from a session faster than it installs them. During a large load
it then has a backlog of its own, and a change made meanwhile takes effect only after it.

`send_rate_limit` (config file, `AddPeer`, `ironbgp peer add --send-rate-limit`) is the most
prefixes a second a peer is sent of whole tables, ordinary batches and changes from other
peers. Single changes, urgent ones and End-of-RIB never wait for it, and always leave a
quarter of it for the rest, so an initial update always completes (RFC 4724 §4). Without the
setting nothing changes. There is no default: the number depends on the router, and
`docs/src/deploy/send-rate-limit.md` says how to measure it and when not to use it.

`GetPeer` and `ironbgp peer get` report the limit,
`ironbgpd_bgp_send_rate_limited_milliseconds_total{peer}` counts the time routes waited only
for it, and an INFO line at the start of a limited initial update has the least time it takes.
The documented alert on old pending routes no longer fires for a peer that is only waiting for
its limit. A saved peer that has the setting is written in sidecar version 4, which an older
daemon refuses to read.

Tests: `daemon::send_limit_tests`, `daemon::send_limit`, and both random models with limited
peers, with a control for each rule (ADR-123).

---

## 2026-12-28 (deploy: an Ansible playbook that installs ironbgpd — part of issue #275)

`deploy/ansible` installs a version of `ironbgpd` as a systemd service with a named,
repeatable setup, and waits until it is ready and its sessions are up. The new version checks
the new configuration before it replaces the old one. A running daemon is restarted only with
`-e ironbgp_restart=true`; otherwise the play says that a restart is due. Each version keeps
its own directory, so going back is the same command with the earlier version. The service may
change kernel routes only if the setup has `fib_install` on.

The operator's guide notes that `sudo` on Red Hat does not find programs in `/usr/local/bin`.

Tests: `deploy/ansible/tests/scenarios.sh`, run on Rocky Linux 8.10 with SELinux enforcing.
A unit test keeps the playbook's service file the same as the guide's.

---

## 2026-12-27 (ironbgpd: a table walk moves in a hold of any size — issue #789)

With holds of the state lock limited to one prefix, a walk over the table got none of a hold while anything
else was pending. Urgent changes made without a pause then kept the table and End-of-RIB from a peer for good.
The daemon's own limit is 4,096 prefixes, where the tests do not show this. A hold with one prefix left now
goes to sending and to the walk in turn. Found by a random model in which urgent changes never pause.

---

## 2026-12-27 (ironbgpd: a new session is sent the last urgent routes first — issue #789)

After a session came back, routes made as urgent went in address order with the rest of the table.

- The daemon remembers the prefixes last originated with `OriginateUrgentRoutes`, up to 10,000 for each
  family, until they are withdrawn. A new session is sent them first: 3 UPDATEs of them, then 1 of the rest
  of the table. Changes made urgent since the session began go before them, 3 UPDATEs to 1 while both
  are waiting.
- Every other route goes in its place in the table, each route is sent once, and End-of-RIB still follows
  all of it.
- The list is not kept over a restart of the daemon: replaying those routes with the urgent call fills it
  again. ADR-122.

---

## 2026-12-27 (ironbgpd, ironbgp-client: urgent changes go ahead of a large list or table — issue #789)

At a peer that reads slowly, a route made in a batch waited behind every change made before it, and while a
table was being sent all of those shared one UPDATE in four.

- **New calls, `OriginateUrgentRoutes` and `WithdrawUrgentRoutes`:** the batch calls, for up to 1,024 entries
  that cannot wait. More is refused whole with `OUT_OF_RANGE`.
- While a peer is owed urgent changes and others, it is sent 3 UPDATEs of urgent changes, then 1 of
  everything else. A change stays urgent until it is sent, also if an ordinary change replaces it
  meanwhile or MRAI holds it back.
- They have their own places among the requests in progress, so ordinary batches at their limit do not keep
  them out: `kind="originate_urgent"` and `"withdraw_urgent"` in
  `ironbgpd_management_requests_refused_total`, `grpc_originate_urgent` and `grpc_withdraw_urgent` in the
  state lock metrics.
- `ironbgp-client`: `originate_urgent_routes` and `withdraw_urgent_routes`, also on the `DaemonClient` trait.
  On an older daemon they return `ClientError::Unsupported`.

ADR-122 has the rules and their limits.

---

## 2026-12-27 (ironbgp-session: how many UPDATEs were written to the peer — issue #335, step 3)

A BMP station's Adj-RIB-Out view "MUST convey ... what is actually transmitted to the peer" (RFC 8671
§5.1). All the daemon could tell was what the session's queue had accepted, and what is queued when a
session ends is never written. Each Established session now has a count of the UPDATEs whose last octet
its connection has taken, End-of-RIB included (ADR-121, decision 4). Nothing reads it yet.

The session writes UPDATEs in the order the queue accepted them, one message for each, so a count of
`n` means the first `n` accepted. A reader is woken at most once until it has read the count, and the
session never waits for one.

- **Changed API**: `SessionInfo::updates` is now a `SessionUpdates`: the queue as before (`sender`)
  and the count (`written`, an `UpdatesWritten`).
- The tests give the session a connection that takes an exact number of octets, then blocks or fails.
  They compare the count with the whole UPDATEs in the octets it took, after every octet of a mix of
  messages, across failures, and across two sessions.

---

## 2026-12-27 (ironbgpd: a session that takes no commands holds up no other peer — issue #532, items 2 and 3)

The command processor, the event loop and the BGP listeners each serve every peer, and each waited for
room in one session's command queue (8 commands). A session that had stopped taking commands would
have stopped them: no `AddPeer`, no `CompleteReplay` (which waited with the state lock held), no
routes from any peer, no inbound connections, and no NOTIFICATION to the other peers at shutdown.

No peer is known to be able to cause it: a session takes commands while its peer reads nothing and the
event loop takes nothing, which a new test shows. It would take a defect that keeps a session's task
from ever yielding, so this is a guard, not a fix for something seen.

- A command that finds the queue full waits in a task of its own, in its place in line; no later
  command can overtake it. It is logged at WARN and counted in
  `ironbgpd_session_command_queue_full_total{peer}`.
- An inbound connection that finds it full is closed, as one is while the session is Idle (RFC 4271
  §8.2.2), and counted in `ironbgpd_bgp_inbound_connections_dropped_total{peer}`.
- `RemovePeer` still completes only when the session has ended. Until then the peer is listed, its
  routes stay and `AddPeer` for the address is refused. The issue proposed a timeout after which the
  session counts as dead; its connection could still be up then, so that was not done (ADR-032,
  amended). A stuck peer's removal is now saved at once, so that it holds after a restart.
- The tasks that forward each session's events stay unwatched, as ADR-032 decided: they have no code
  path that can panic.

Six tests fill a session's queue, at its real size and at a size of one, and leave it unread. All
fail without the change. Negative control: `Mutant::PlaceInLineNotTaken`.

---

## 2026-12-27 (ironbgpd: `SoftReset` for a session that takes no commands is refused — issue #532)

`SoftReset` waited, without limit, for room in the session's command queue, and kept its place
among the management requests meanwhile. If a session had stopped taking commands, 16 such calls
kept every other change out (`AddPeer`, `RemovePeer`, policies). Blocks and their withdrawals have
places of their own and were not affected.

It is now refused at once with `ABORTED`, which from this API always means that nothing was
applied and the call can be sent again after a pause. A session's queue is full only until its
task next runs, unless a defect keeps it from running.

---

## 2026-12-27 (ironbgp-lab: a soak can send its single changes by the urgent calls — issue #789)

`soak --urgent` sends the timed blocks and unblocks by `OriginateUrgentRoutes` and `WithdrawUrgentRoutes`, not by the
single-change calls, so the two can be compared at a real router. The report says which was used.

---

## 2026-12-27 (ironbgpd: an originated block may cover its own next hop — issue #813)

With `fib_install = true` (the default), a block that contains its own next hop, such as 192.0.2.0/24
with next hop 192.0.2.1, was accepted by `OriginateRoute` and `OriginateRoutes`, logged once and never
advertised. It counted as self-recursive (ADR-007): installed, it would have taken over the resolution
of its next hop. But an originated route has not been installed since ADR-109, and RFC 4271 §9.1.2.1
is about routes "that would become unresolvable if they were installed in the Routing Table".

The rule now applies to learned routes only. An originated route still needs a next hop that resolves.
With `fib_install = false` nothing changes: such a block was always advertised.

Found by running a controller's test suite against the published image.

---

## 2026-12-27 (docs, e2e: what `no-new-privileges` does to the image's capabilities — issue #239)

With Docker's `no-new-privileges`, ironbgpd keeps its two capabilities while it is the container's own command, as
in the image, and holds neither when another process starts it, such as `--init` or a shell script. The deploy guide
said only that it might lose them. An e2e test checks both.

---

## 2026-12-27 (CI: cargo-mutants on a pull request's changed lines — issue #617)

Line coverage shows that a line ran, not that a test would notice it being wrong. Each pull request
that changes Rust code now has the lines it changed mutated, and the mutants that no test notices are
listed as warnings. The job is advisory: it fails only when it could not test. In BMP step 2, whose
changed lines were all covered, the same run by hand had found five gaps.

---

## 2026-12-27 (ironbgp-stress: time urgent changes beside a second peer — issue #789)

`limits peers` runs one ironbgpd with two receivers and times urgent changes to the first while the second is
well, is sent the whole table, or has stopped reading. With up to 6 million routes none took more than 11 ms.
Five new controls, one with nothing broken.

---

## 2026-12-27 (ironbgpd: a new session is sent the last urgent withdrawals early — issue #789)

A router with Graceful Restart keeps our routes when a session is lost. A route withdrawn while the session
was down, or whose withdrawal was queued and never delivered, stayed there until End-of-RIB, after the whole
table.

- The daemon remembers the last 10,000 prefixes of `WithdrawUrgentRoutes` for each family. A new session with
  such a router is sent their withdrawals in the urgent share, after the routes last made as urgent.
- Each session is sent all of them that are not in the table again, so a session that ends early loses none.
- A block that was replaced is withdrawn after the routes that replace it.
- Older ones, and those of the ordinary calls, still go at End-of-RIB. The list is not kept over a restart of
  the daemon. ADR-122.

---

## 2026-12-27 (ironbgpd: changes that share no attributes go out as fast as they are built — issue #286)

How many prefixes an UPDATE will hold is guessed from the last ones sent. The guess came from the
table, and changes made later used it without correcting it. After a table whose routes share their
attributes (about 800 an UPDATE), a batch of changes that each had their own was built by the
hundred or thousand in every hold of the state lock, and 16 of them were sent. In a release build,
160,000 such changes took about 21 s; now they take 0.5 s.

Later changes have a guess of their own, and so have withdrawals that wait for a route that replaces
theirs. It is lowered when more were built than could be sent and doubled
when all that was built went and more waits, so a slow peer gets full UPDATEs again. A single
change, which goes alone, does not lower it, so batches are packed as full as before. Tests count the
decisions built and the UPDATEs sent, not time.

---

## 2026-12-27 (ironbgpd: a burst of routes, or of requests, can no longer flood the log — issue #651)

The rest of #651. One WARN line was written for each route that was not sent to a peer or not
installed in the kernel, so a burst of originated routes with a bad next hop, or a daemon without
`CAP_NET_ADMIN`, wrote a line for every route of the table. One INFO line was written for each
ROUTE-REFRESH, of which RFC 2918 allows any number, and for each End-of-RIB.

- **Routes not sent, routes the kernel did not take or give up:** the first is logged at once and
  in full, for each peer, family and reason, then a summary at most once a minute, also after the
  burst is over. DEBUG has every route.
- **ROUTE-REFRESH requests and repeated End-of-RIBs:** the same, at INFO. Each session's first
  End-of-RIB still has its own line.
- **Management requests denied or too large:** at most one line every 10 seconds, with how many.
- **New metrics,** which count every one: `ironbgpd_bgp_routes_not_sent_total{peer, afi, reason}`,
  `ironbgpd_bgp_fib_failures_total{afi, reason}`,
  `ironbgpd_bgp_route_refresh_requests_total{peer, family}`,
  `ironbgpd_bgp_end_of_rib_received_total{peer, family}` and
  `ironbgpd_management_requests_denied_total{reason}`.
- A route kept from a peer for its AS_PATH or its next hop is logged when that is decided for the
  peer, and no longer when a management call only asks (`GetExportStatus`, the check an `EXACT`
  origination makes).

What is sent, installed or refused has not changed.

**If you parse these lines:** `routes too large for one UPDATE: ...` and `not reflecting route: ...`
are now `not advertising route: ...` with a `reason`, on the target `ironbgpd::unsent_routes`.
The kernel lines are on `ironbgpd::fib::failure_log`, without `(v6)`: `afi` says which. A next hop
that is this host is no longer named once for each next hop; DEBUG names each route.

---

## 2026-12-26 (docs: the stress README's old GoBGP comparison says first that it is out of date)

`tools/ironbgp-stress/README.md` showed a 2026-06-17 table in which ironbgpd
used about three times GoBGP's memory, and said only below it that this no
longer holds. The correction now stands above the memory table, and the one
about how GoBGP's times were taken above the times table. No figure changed.

---

## 2026-12-26 (docs: the session's queue is bounded in messages, not at 64 KiB — issue #786)

ADR-022, ADR-082, the flow model and the comment on `UPDATE_CHANNEL` said or implied that a change waits behind at
most 64 KiB in the session's queue. That holds for UPDATEs of 4,096 octets. To a peer with Extended Messages the 16
UPDATEs may be up to 1 MiB, and are about 330 KB during a dump of IPv4 /32s. The documents now say so. The behaviour is
unchanged; bounding the queue in octets stays open in #786.

---

## 2026-12-26 (ironbgpd: refused management requests no longer cost the connection — issue #793)

When more changes of a kind were in progress than the daemon works on at once (64 single withdrawals, for example),
the excess is refused with `ABORTED`, to be sent again. A refusal could overtake the message of the request it
answered. The HTTP/2 library counted each such message against the connection, and after some 2,300 it closed the
connection as a flood (`too_many_data_frames`). Every call in progress on it then failed with a transport error, and
the client could not tell which had been applied.

The daemon now reads and discards a refused request's message, for at most 1 s and 16 KiB, before it answers. A message that comes
later is still counted.

**Tests:** `a_client_refused_thousands_of_times_keeps_its_connection` sends 4,000 changes over one connection, each
message only after the daemon has counted the refusal, and fails without the fix with the library's own error.
`a_refusal_does_not_wait_for_ever_for_the_message` covers a message that never comes.

---

## 2026-12-26 (ironbgpd: metrics for memory in use and memory held — issue #667)

The process's resident size can't tell a leak from an allocator that keeps freed memory. Two gauges now can:
`ironbgpd_memory_allocated_bytes`, what the daemon has allocated and not freed, and `ironbgpd_memory_resident_bytes`, the
physical memory the process holds. A leak raises both. The heartbeat refreshes them outside the state lock. The soak
records the first next to the resident size it already judges. jemalloc is now built with its statistics, which is its own
default.

---

## 2026-12-26 (ironbgp-stress: `limits` no longer fails for faults of its own — part of issue #286)

- An urgent block or unblock that ironbgpd refuses with `ABORTED` is sent again. It was given up, and its route then
  reported as stale. One that fails for any other reason now fails a check of its own, `urgent-requests`, with the
  answer and its causes. That check found issue #793.
- The receiver's table is compared as a copy. The comparison held the lock that the receiver needs for its KEEPALIVEs,
  so from about 38 million routes on, with a Hold Time of 15 s, ironbgpd ended the session, as RFC 4271 §6.5 has it do.

---

## 2026-12-26 (lab: two dashboards for understanding a running daemon — issue #667)

The soak's dashboards were made for finding bottlenecks. Two more now say in plain words what is going on. Each panel
says what it measures and what is normal, and they use only metrics that exist already.

- **overview**: ready, sessions, the oldest change waiting, refusals, routes, memory, and the BMP stations. Memory shows
  what is allocated beside what the process holds, which tells a leak from freed memory that the allocator keeps.
- **a block's journey**: the stages a change passes, and where it waits.

`soak_dashboards.rs` now fails if any dashboard queries a metric, label or label value that the source does not emit.
Such a query leaves an empty panel, which looks like one with nothing to report. Controls: a misspelled metric and a
wrong legend label in the overview each failed it.

---

## 2026-12-26 (ironbgpd: report sessions to BMP stations — issue #335, step 1)

`ironbgpd` could not be watched by a BMP collector. With a `[[bmp_station]]` table it now connects
to one, or to several, and sends an Initiation, a Peer Up for each Established session, a Peer Down
with its reason when one ends, and a Termination when the daemon stops (RFC 7854 §3.3, §4.3–4.5,
§4.9, §4.10). A Peer Up carries both OPENs as they were on the wire, which `ironbgp-session` now
hands over with `Established` (`SessionInfo::connection`). No routes yet: they are the next steps of
ADR-121.

Nothing in the daemon waits for a station. One that takes no data for 5 minutes, or for which over
1 MiB of events waits, loses its connection and is told the current state when it is connected again.

- New metrics: `ironbgpd_bmp_station_connected` and `ironbgpd_bmp_station_connections_ended_total`.
- New health condition: `bmp_station_task_dead` (degraded).
- `ironbgp-session`: `TerminationReason::OperatorStop` now holds the NOTIFICATION that was sent, if
  one was.

---

## 2026-12-26 (ironbgpd: send the Loc-RIB to BMP stations — issue #335, step 2)

A BMP station was told of sessions but of no route. With `views = ["loc-rib"]` in its
`[[bmp_station]]` table it is now also sent the best route of every IPv4 and IPv6 unicast prefix
(RFC 9069): the table, an End-of-RIB for each family, then each change. Without the key nothing
changes.

A station is owed prefixes, not messages, by the code that serves `WatchRoutes` (ADR-083, ADR-121).
One that reads slowly gets the latest state of each prefix, keeps its connection, and costs memory
bounded by the table, not by the rate of change.

- New metrics: `ironbgpd_bmp_station_dump_complete` and `ironbgpd_bmp_station_pending_prefixes`.
- `ironbgp-bmp`: `PerPeerHeader::loc_rib`, `encode::loc_rib_up` and `encode::route_monitoring`.

---

## 2026-12-25 (ironbgp-lab: the origination soak runs against Juniper vJunos-router — part of issues #286 and #287)

`ironbgp-lab soak` could judge ironbgpd only against FRR. `--router vjunos`, with
`--router-image` for the image you built, now runs the same workload, verdicts,
limits and faults against a virtual MX. Its table is read with the route
judge's Junos reader, completeness checks included, and compared with the
controller's list; a route Junos holds but does not discard by, refuses, does
not select or marks stale is a difference. The session and the effect of a
block also come from Junos. Runs above 150,000 routes are refused, because
the table is read as JSON.

A run's evidence record now hashes the topology file it was deployed from,
since `lab/soak` has two. Nothing changes in how FRR is read or judged.

Tests, on replies recorded from Junos 26.2R1: a table equal to the list; a route
missing, extra, old, not discarded by, refused, not selected, stale or with
another next hop, for the full table and for a probe address; a read cut short
or lacking a route; the session's ports and count; and which forwarding entry
is a block.

---

## 2026-12-25 (ironbgp-session: a second connection is answered while the first is silent — issue #791)

When our dial connected but the peer sent no OPEN on it, a connection the peer opened itself was not completed: it
got our OPEN, but never the KEEPALIVE that answers the peer's. The session could stay down until the first
connection's 240 s timer expired. RFC 4271 §8.2.1 has a state machine for each connection, and §8.2.2 `OpenSent`,
Event 19 answers a valid OPEN with a KEEPALIVE.

The session now goes on over the connection that has the peer's OPEN, and keeps the other as the collision candidate.
If that one's OPEN comes later, §6.8 decides as before: by BGP Identifier in `OpenConfirm`, and for the existing
session once Established. Connections with different BGP Identifiers are not a §6.8 collision; keeping the one whose
OPEN came first is this project's own policy. ADR-063 has the details.

Also fixed, found while testing and reviewing this:

- A Cease on the candidate that RFC 4486 §4 counts towards the retry limit (`cease_retry_limit`) was forgotten if the
  session's own connection failed without a NOTIFICATION, before the Cease or after it.
- A session that goes on over a connection of an earlier attempt uses the capabilities sent on that connection, not
  those of the latest OPEN. This holds too when the configured set has changed since. Before, a second OPEN could be
  sent on such a connection.

`RFC_AUDIT.md` now also records that a failed dial in Connect goes to Active, where RFC 4271 §8.2.2 says Idle; the
behaviour is unchanged.

**Tests:** `transport/tests/second_connection.rs` covers a silent first connection, its OPEN arriving late (for both
identifier orders, and once Established), its timeout, and the failure of the second connection. A negative control
restores the old waiting. Tests that described the waiting now state what each connection's own state machine does.

---

## 2026-12-25 (ironbgp-session: an UPDATE emptied by attribute discard is no End-of-RIB)

A peer's UPDATE with no routes and one attribute that is discarded (RFC 7606 §2), such as a
malformed ATOMIC_AGGREGATE, reached the daemon with nothing in it and was taken for an End-of-RIB
marker. After a graceful restart that removes the peer's routes that it has not sent again yet,
and it can end the wait before route selection early. RFC 4724 §2 defines the marker by the message
received, which was longer. Such an UPDATE is now logged and counted as malformed, as before, and
goes no further; the session stays up and the hold timer restarts.

---

## 2026-12-24 (tests: more of the timing-dependent tests — issue #253)

Tests only; the daemon is unchanged. Each of these could fail, or pass without testing anything, because of what ran
beside it or how fast the machine was.

- `a_listener_not_bound_again_after_add_peer_shows_in_readyz` bound a port just after it had been
  released. Under `cargo test`, a process that another test is starting has a copy of the released
  listener until it calls `exec`, so the bind was refused. The test now holds its port from the start to
  the end. TESTING.md lesson 6 has the case.
- `one_listener_down_is_degraded` and `no_bindable_bgp_listener_fails_startup` failed if another process
  took the management port. They now start again on other ports, and are made to on every run.
- The listener outage tests failed if another process listened on their port first. They now choose
  another.
- The three selection-deferral end-to-end tests assumed that the Selection_Deferral_Timer had not expired
  when they looked. They now read that from the daemon (`selection_deferred`), and tell a release that
  came too early from a setup that took too long.
- `malformed_update_origin_treated_as_withdraw_session_stays_up` gave the peer's session and its route
  15 s together. It now waits for the session first. It also checks that this session stayed up, which it
  never did: a session that was reset withdraws the route too.
- `a_file_held_past_the_limit_is_an_error` (ironbgp-lab) left a `sleep` running.
- `a_slow_reader_gets_every_line_up_to_the_last_of_a_stop` now shows the last lines when the last one is
  not the expected one. One cause of its failures was the daemon's, and is fixed separately
  (ADR-094, amended); a rarer one, seen without lost lines, is not understood.

---

## 2026-12-24 (ironbgpd: no false warning when a daemon without sessions stops)

A daemon with no BGP session could log "the event loop did not give up its events; sessions are not
waited for" at a normal stop, and then took a quarter of a second longer. Nothing was wrong: with no
session left, the event loop had ended by itself. It now warns and waits only if there is a session
to wait for.

---

## 2026-12-24 (ironbgp-lab: the soak sends single changes as single changes, and waits for the router — part of issue #286)

The first hour at 2.9M routes failed two verdicts for reasons of the soak's
own. It sent each single block or unblock as a batch of one route, and
ironbgpd puts only `OriginateRoute` and `WithdrawOriginatedRoute` ahead of a
batch's backlog (ADR-082), so it judged how long a change waits behind the
load: p99 1,141 ms. It now uses those calls. It also took the router to be at
rest 5 s after a load; FRR was still working through the routes it had
received. The changes judged at rest now begin once the router has applied a
block sent behind the load. No limit changed.

Tests: which call a change goes by; a run without the block behind the load, or
without one at rest, is not a pass; runs at 2.9M routes before and after.

---

## Tests: a soak runs for as long as it is judged by (#286)

The soak stopped by a clock that included the last cycle's checkpoint, and was
judged by its phases alone, so a run could fail as milliseconds too short. Both
now use the phases, and the run does another cycle instead. No limit changed.

---

## 2026-12-24 (ironbgp-rib, ironbgpd: a change a peer would not see sends it nothing — issue #77)

RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible BGP route from its
Adj-RIB-Out if it would produce an UPDATE message containing the same BGP route as was
previously advertised." The check compared fields that the peer is never sent, so a change in
one of them alone sent an UPDATE identical to the last: a route originated again with only its
next-hop requirement changed, a route whose source changed kind, and toward another AS a change
of `CLUSTER_LIST`, `ORIGINATOR_ID` or a non-transitive extended community.

`Route::advertises_same` now takes the kind of peer and compares what that peer would be sent
(**breaking** in `ironbgp-rib`: a new argument).

Tests: `outbound::same_route_tests` holds it to the encoder, for both families and every kind of
peer; a change of `CLUSTER_LIST` through the daemon. Controls: the old comparison, reflection
attributes hidden from internal peers, and a non-transitive community hidden from a Member-AS.

Recorded in ADR-022: a route pending when a ROUTE-REFRESH arrives may be sent twice, and this is
accepted (#595).

---

## 2026-12-24 (ironbgpd: **breaking**: the originated-route store is removed — issue #569)

`forwarding_state_after_crash = "replay"` replaced the store's mode and has been shown at a
virtual router, so the store is gone (ADR-073, amended).

**Before you upgrade,** run the new binary's `ironbgpd check`. A configuration with one of these is
refused, there and at startup:

- `forwarding_state_after_crash = "store"` or `true`. Set it to `"replay"`. The difference: `"store"`
  set the Forwarding State bit however long the controller's replay took. `"replay"` clears it if
  `replay_timeout` passes before `CompleteReplay`, and the router then drops what it kept. Check
  that `replay_timeout` covers a whole replay.
- `originated_route_store`. Remove the line.

**The old store file is left alone.** Startup and `check` warn while one is at the old default path,
`<config>.originated`. Delete it, and in any case before a rollback: the earlier version could
believe the stale file and claim preserved forwarding state after a crash.

Also gone: the `/readyz` reasons `originated_store_corrupt`, `originated_store_unusable` and
`originated_store_failed`, and the metrics `ironbgpd_originated_store_journal_wait_seconds`,
`ironbgpd_originated_store_syncs_total`, `ironbgpd_originated_store_writes_per_sync` and
`ironbgpd_single_change_waited_past_one_hold_total`. Remove them from alerts and dashboards.
`ironbgpd_state_lock_wait_seconds` still shows how long a single change waits.

Unchanged: the bit is set after a crash only with the setting and a replay completed before any
session (RFC 4724 §4.1, "Unless allowed via configuration"), and End-of-RIB is never sent without
`CompleteReplay` (ADR-062). Tests: `tests/forwarding_state_after_crash_replay.rs` (now also
consecutive crashes, a planned restart, and a leftover store file, which must stay byte for byte as
it was) and `tests/check_command.rs` (the refused settings).

---

## 2026-12-24 (publishing: provenance, SBOMs, checksums, vulnerability scans, pinned base images — part of issue #239, ADR-115)

Release files and the container image can now be checked. Each gets signed build provenance (GitHub artifact attestations, with no key to manage) and an SBOM, and a release gets `SHA256SUMS`. Commands: [deploy guide](docs/src/deploy/index.md#verifying-what-you-downloaded). None of it exists for anything published before this change.

- **The crates are now visible.** syft found 104 Debian packages and no Rust crates in the published image, so a scan said nothing about the daemon's dependencies. Release builds use `cargo auditable`, which embeds the crate list, and `.github/scripts/sbom.sh` fails if the list is missing.
- **Scanning.** grype stops a release on a High or Critical finding that has a fix. On `main` the same finding is a warning; the new weekly workflow `vulnerability-scan.yml` fails on it. Findings without a fix are listed and never fail. Pull requests are not scanned.
- **Order.** The image is pushed without a tag, scanned and attested, then tagged. The GitHub Release is created last and whole, by the only job that can write to the repository; before, four build jobs each could.
- **Pins.** `Dockerfile.ironbgpd`'s two base images and the `cross` image are pinned by digest, `cross`'s downloads by SHA-256, and the actions in the publishing workflows by commit. Dependabot (new) proposes updates. The published image also gets Debian's current fixes (`apt-get upgrade`).

`RELEASING.md` gave the image's version tags with a `v` (`:v0.1.0`); they are `:0.1.0` and `:0.1`, and a release also moves `:latest`.

---

## Tests: a burst of ROUTE-REFRESH requests is answered once (#355)

A peer that sends 200 requests during its first table gets one more pass over the
table, not one for each, and another peer is served meanwhile. The daemon already
did this; nothing tested it.

---

## Tests: the behaviour comparison covers the Partial bit (#669)

`headtohead --mode reference` now checks the Partial bit of optional transitive
attributes that a daemon passes on (RFC 4271 §5): kept when an earlier AS set it,
and set on an attribute the daemon does not recognise. The comparison ignored
attribute flags before, so it could not show the defect fixed in #511.

---

## 2026-12-24 (ironbgpd: keep a Partial bit an earlier AS set — issue #511)

RFC 4271 §5 says of a recognised optional transitive attribute that is passed on:
when "the Partial bit in the Attribute Flags octet is set to 1 by some previous AS,
it MUST NOT be set back to 0 by the current AS". ironbgpd sent AGGREGATOR,
COMMUNITIES, EXTENDED_COMMUNITIES, LARGE_COMMUNITY and ONLY_TO_CUSTOMER with the bit
clear, whatever it received. The bit is now kept with the route, in an octet that was
padding, and sent on to every peer; a change of the bit alone is advertised.

The same section says of a new optional transitive attribute "not attached by the
originator" that its Partial bit "is set to 1". So a community that policy adds to a
received route without any, OTC added to one (RFC 9234 §5), and the AS4_PATH and
AS4_AGGREGATOR constructed for a peer without four-octet AS numbers, are now sent
partial. On a route originated here they are complete, as before.

ironbgp-session has a new `PathAttribute::PartialBits`, which a library user that
passes received routes on must keep, and ironbgp-types a new `PartialBits`. The
`update_rfc7606` fuzz target checks the bits against the RFC. ADR-119.

---

## Docs: where the time goes when originating and sending 2.9M routes (#509, #706)

A CPU profile by stage, in `docs/src/performance/origination.md`. The daemon's own
work on one core sets the time, not the receiving peer. ADR-101 records the send
cost that remains from its index (7–9 %) as accepted.

---

## 2026-12-24 (ironbgpd: a daemon that lost a required task closes its sessions first, where that is safe — issue #343)

A daemon that exits because it lost a required task sent its peers nothing: they saw the connection
die. It now closes its sessions first, within 2 seconds, after the loss of the management server, the
health listener, the last BGP listener, the RPKI client or kernel route tracking. After the loss of any
other required task the routes may be half-changed or the kernel routes cannot be finished, so it still
exits at once, and the log now says why.

This is never a withdrawal, whatever `shutdown_mode` says. A Graceful Restart peer keeps our routes as
it did before: it gets a Cease that is not a Hard Reset if "N" was exchanged (RFC 8538 §4), and no
NOTIFICATION if not (RFC 4724 §4). The Cease has subcode 0 (RFC 4271 §4.5) and no `shutdown_message`.
Kernel routes stay for the next start to remove.

The exit status is still 1 and the failure is still the last line of the log, also if closing the
sessions runs out of time, panics, blocks, or meets a second loss. ADR-120.

---

## 2026-12-24 (ironbgpd: a batch's route lines no longer push other log lines out — ADR-094)

With the per-route log lines on (`ironbgpd::route=debug`), a large batch kept the INFO, DEBUG and
TRACE share of the log queue full while it logged. Its own lines wait for room; any other line of
those levels was dropped, even with a log reader that kept up, "ironbgpd stopped" included. The
loss was counted and reported, as designed. Lines that wait now fill at most half of the share.

---

## 2026-12-24 (ironbgpd: say that a link-local IPv6 peer cannot be dialled — issue #760)

A peer at an IPv6 link-local address (`fe80::/10`, RFC 4291 §2.4) was accepted
without a word, but ironbgpd can never dial it: such an address is valid on one
link (RFC 4007 §6), and no setting names the interface. `ironbgpd check` and the
start now warn about one, in the config file or saved by `AddPeer`, and
`AddPeer` logs the same warning. It is not refused, because a session the peer
opens works: against BIRD 3.4.1 it established, exchanged IPv6 routes both ways
and came back after a restart of the peer. IPv4 link-local peers can be dialled
and are left alone.

---

## 2026-12-24 (ironbgp-lab, CI: evidence records and the lab in CI — issues #291, #276)

Every run of the block lab, the route judge and the soak now ends with `record.json`, one small
file of the same form (schema `ironbgp-lab.record/1`): commit, image, topology hashes, router and
its version, host, every assertion's outcome, latencies and resource use, and the SHA-256 of every
evidence file. A run whose record is incomplete or invalid fails. Assertions and scenarios have
versions, and results of different versions are never counted together.

`just lab-records` says, for a commit, which scenarios passed against which routers, by category,
and which have no record. Records are kept as one file attached to the release they are about, and
raw files may be deleted (ADR-118). `ironbgp-lab record --dir` makes a record again from a run's
files, judging a soak again first.

The formats the runs already wrote are unchanged, but `results.json` of the block lab also lists
the assertions it declared. A soak made before this change can still be judged again; it cannot
have a record.

CI's End-to-end job runs ten block-and-unblock cycles against FRR and a run with a killed probe
sink, which must fail, and uploads the evidence of both whether the job passes or not. The lab's
README now says that macOS is not supported, and what is known about it.

New faults `incomplete-record` and `invalid-record` in `just lab-controls` show that a run whose
assertions all pass fails without a whole, valid record.

The soak no longer fails for ironbgpd's "management requests refused: too many in progress". Its
bursts cause it on purpose, and a request that is never taken still fails `soak.complete`.

---

## Docs: seven daemons compared, taking tables in and sending them (#669)

`HEADTOHEAD.md` has results for 2026-12-24, with OpenBGPD and RustyBGP measured
for the first time and the outbound mode's first results. ironbgpd uses the least
memory of all of them, is the fastest at taking in one full table and is level
with BIRD at sending 1M routes. RustyBGP is faster with four and eight peers.
Holo stopped with a panic on full tables.

---

## 2026-12-24 (ironbgpd: what versions promise each other, and three fixes — issue #238)

**The contract** (ADR-116; `PERSISTENCE.md`, "Compatibility between versions"): from the first
release after v0.1.0, one release and the next can follow each other in either direction. A file
that cannot be honoured in full is refused and left as it was. The operator's guide has the steps for
an upgrade, a failed upgrade and a rollback; none has been rehearsed between two versions.

**Fixed:**

- The FIB journal's version was compared as a prefix, so a journal of format version 10 (none exists
  yet) would have been taken for another boot's and replaced, and its kernel routes forgotten. Any
  version but 1 is now refused by number.
- `ironbgpd check` did not read the FIB journal, and said `ok` where the start then failed. Both now
  refuse a damaged one, or one of another version, before anything is bound.
- A planned-restart record was believed whatever else it said, so the Forwarding State bit could have
  been set on a record this version does not understand (RFC 4724 §4.1: "only if the forwarding state
  has indeed been preserved"). It must now hold `state = planned` and nothing else but comments.
- An incremental build did not notice a change to `management.proto`, which is outside the crate, and
  kept (and tested) the old API. `build.rs` now names it.

**Tests:** committed files of today's formats (`crates/ironbgpd/tests/formats/`) must still be read,
and be what is written now. `the_api_still_has_everything_the_last_release_had` fails on a management
API field, enum value or RPC that is removed, renumbered, retyped or renamed; additions pass.

---

## 2026-12-24 (ironbgp-session: two AS-number rules decided and documented — issue #228)

No behaviour changes.

- Several four-octet AS number capabilities with different values in one OPEN: the first
  is the peer's AS, and the session is not refused for the others unless one is 0. RFC
  5492 §4 leaves the case to the capability's own document, and RFC 6793 does not define
  it. `Capability::FourByteAsn` says so, and a test now holds it.
- `UpdateSender` writes what it is given. Its documentation now lists the rules a program
  that uses the library must keep itself: no AS 0 (RFC 7607 §2), no AS_SET or
  AS_CONFED_SET (RFC 9774 §3), and a received Partial bit sent on (RFC 4271 §5).
  `ironbgpd` already keeps them.

---

## 2026-12-24 (ironbgpd, ironbgp-client, ironbgp: `AddPeer` takes the config file's peer settings — issue #170, ADR-117)

A peer added over the management API could not be given a hold time, reconnect timers, a stale
timer, a role, multihop, GTSM, confederation membership, a blackhole agreement, an IPv6 import
default, `next_hop_self` or a shutdown message. It ran with the defaults, and what `ironbgpd check`
would have warned about was only in the daemon's log.

- **`AddPeerRequest`** has all of these, with the meaning and the validation of the config file.
  Only `is_rr_client` still needs the file. Requests without the new fields behave as before.
- **`AddPeerResponse.warnings`** says what `ironbgpd check` would warn about; `ironbgp peer add`
  prints it.
- **`GetFeatures`** lists `FEATURE_PEER_SETTINGS = 9`. `ironbgp-client` sends a new setting only to
  a daemon that has it. `add_peer` now returns `AddPeerOutcome` (**breaking**), and
  `AddPeerParams::new` gives the defaults.
- **The sidecar has format version 3**, written only when a saved peer has `ebgp_multihop`,
  `ttl_security_hops`, `idle_hold_time`, `max_idle_hold_time` or `automatic_retry_limit`. An older
  build that reads the version refuses such a file as newer; any other file it reads as before.
- **`AddPeer` refuses an `import_default` or `export_default` value it does not know.** It read one
  as unset, and gave the peer the default instead.
- The config reference had `role = "customer"` and `"rs_client"` the wrong way round. RFC 9234 §4
  names the role of the local AS, which is what the daemon did. It also said that KEEPALIVEs are
  sent with a hold time of 0; RFC 4271 §4.4 forbids it.

Tests: each setting against the config file's; what the session and the routing state do with it,
as added and after a restart from the sidecar; and on the wire with the real binary (OPEN, TTL,
retry, stale timer, shutdown message).

---

## 2026-12-23 (ironbgpd: `WatchRoutes` reports every IPv6 change, as it does IPv4 — issue #169)

A `WatchRoutes` subscriber got IPv6 routes in its snapshot, but no event when a
received UPDATE, an import-policy change or a next hop that stopped or started
resolving changed them. It kept showing routes that were gone and never showed
new ones. Those three paths now report IPv6 changes. Session loss, Graceful
Restart and originated routes already did.

---

## 2026-12-23 (ironbgpd: `WatchPeers` sends what changed, and no longer cuts a reader off — issue #625)

Every route change signalled every `WatchPeers` subscriber, which then re-read
and re-sent every peer. A few thousand changes put a subscriber over 1,024
signals behind, and its stream ended with `DATA_LOSS` although no session had
changed. A subscriber now reads the peers once for all the signals waiting, and
is sent only the peers that differ from what it was last sent. It never ends
for falling behind.

**Behaviour changes.** A `CHANGED` event no longer comes for peers that did not
change, so `uptime_seconds` in an old event is not refreshed by other peers'
changes. The metric `ironbgpd_watch_lagged_total` is removed: nothing counts
toward it any more.

---

## 2026-12-23 (ironbgp-session: a received NOTIFICATION is not lost when a write fails first — issue #219)

A peer closes the connection behind its NOTIFICATION, so a write can fail while the NOTIFICATION
still waits unread, most easily while the daemon is behind on the session's events and has stopped
reading. The session then ended as a lost connection (`TerminationReason::Unclean`), and with
Graceful Restart the daemon kept the peer's routes where RFC 4724 §4 requires "the normal BGP
procedures". Before Established, a refusal lost this way did not count towards
`automatic_retry_limit`.

When a write fails the session now looks for a NOTIFICATION, whole or malformed, among what has
arrived, and ends by it if there is one. It asks the kernel directly, since tokio may not have
reported the data yet. The search takes at most 1,048,576 messages; past that, the session ends as a
lost connection.

UPDATEs that arrived before the NOTIFICATION and were not read are still lost with the connection.

Tests: `transport/tests/unread_notification.rs`, with one over TCP, and
`a_refusal_counts_when_a_write_fails_before_it_is_read`.

---

## 2026-12-23 (ironbgp-session: jitter on the KeepaliveTimer and the ConnectRetryTimer — issue #206)

RFC 4271 §10: "To minimize the likelihood that the distribution of BGP messages by a given BGP
speaker will contain peaks, jitter SHOULD be applied to the timers associated with [...]
KeepaliveTimer, [...] and ConnectRetryTimer." Both were armed with their exact values, so sessions
and daemons that started together stayed in step.

Each time one of the two is set, its value is now multiplied by a new random factor from 0.75 to 1.0,
the RFC's suggested default. With a hold time of 90 s a KEEPALIVE goes every 22.5 to 30 s, and a
failed dial at the default `connect_retry_time` is retried after 90 to 120 s. Jitter only shortens, so
a configured time is still the longest wait. Two limits come first:

- §4.4, "KEEPALIVE messages MUST NOT be sent more frequently than one per second": the interval is
  never cut below 1 s, so a hold time of 3 to 5 s, whose interval is 1 s, gets no jitter;
- `MIN_CONNECT_RETRY_TIME`, 1 s.

The HoldTimer, SendHoldTimer and IdleHoldTimer, and the daemon's Graceful Restart timers, get none:
§10 does not name them. MRAI (`advertisement_interval`) has none yet either.

**Visible to operators:** `next_attempt` in `connection to the peer failed` gives the time after
jitter, `in 104.6s` rather than always `in 120s`.

API addition in `ironbgp-session`: `transport::TimerJitter`, and `transport::spawn_with_jitter` to
inject the random source, so that tests on paused time stay exact.

Tests: `transport/tests/timer_jitter.rs`, with the bounds as a property and controls for a factor out
of range, one drawn once per session, jitter on the HoldTimer, and a KEEPALIVE interval under a second.

---

## 2026-12-23 (tests: three that failed now and then)

Neither was a fault of the daemon.

- The RPKI test of the early warning about a large answer could capture no log lines, because another
  test in the process reached the same line first. The log tests of ironbgp-rpki now install the guard
  that ironbgpd's have, and so do those in ironbgp-session's `session_log.rs`.
- `metrics_bind.rs` checks that the metrics endpoint does not answer at an address it was not given.
  Another process could listen there on the same port number. The port is now held closed there.
- A live kernel test adds an IPv6 address and expects the first read of the kernel's tables to have it.
  The kernel adds the address's local route a moment after it answers (absent right after the add in 139
  of 400 tries). The test now waits for that route before it starts the read. It failed on `main` once,
  and in 8 of 200 local runs.

---

## 2026-12-23 (tests: batch latency tests that depended on the scheduler)

Four tests of what a single change waits for during a batch need a change to queue behind a batch hold.
Whether one did was up to the scheduler, and on a busy CI runner none did (run 51418102869). They now
make the run again, from nothing, until one has, at most 20 times. Every run is judged, so a change that
waits for too long still fails the test at once.

---

## 2026-12-23 (ironbgpd: the system model measures time and blocks — issue #607)

Tests only. The system model ended every MRAI interval with an event, had no
BLACKHOLE policy, and could not repeat every failure.

- It now runs on a paused clock. Between events it checks that a change held
  back by `advertisement_interval` goes neither before its interval ends nor
  after (RFC 4271 §9.2.1.1), and that every peer otherwise holds its table as
  soon as the daemon has nothing left to do.
- Routes can carry BLACKHOLE. At every UPDATE, removing a block may not unblock
  an address that another block still covers. The one exception is a block that
  the interval itself holds back, and a test pins when it starts and ends.
- Peers send BLACKHOLE requests, with and without an agreement (RFC 7999 §3.3).
  The model checks the null routes after every event.
- A case is now the same run every time. Before, the order of the daemon's hash
  maps changed some runs, so a saved seed might not fail again.

Each new check has a negative control.

---

## 2026-12-23 (ironbgp-rib: best-path selection no longer prefers the older eBGP route — issue #73)

**Behaviour change.** Between two eBGP routes equal through interior cost, the one
with the lower BGP Identifier now wins, as RFC 4271 §9.1.2.2 says, whichever came
first. ironbgp used to prefer the older one. That is not an RFC 4271 step, nor what
RFC 5004 describes (keep the *current* best): a best route announced again, now equal
to an older one, lost to it. The best path of prefixes decided by age changes with
the upgrade, and a new equal route with a lower identifier now replaces the best
path. See ADR-108.

---

## 2026-12-23 (ironbgp-stress: process checks work without `/proc` — issue #410)

`a_daemon_is_killed_and_reaped_when_setup_fails` looked for `/proc/<pid>`, which
macOS does not have, so it always failed there. The `capacity` harness made the
same check to see whether its daemon was still running. Both now use
`kill(pid, 0)`, which needs no `/proc` and still tells a reaped process from a
zombie, so the test proves as much as before.

---

## 2026-12-23 (ironbgpd: stale routes of a family the new session did not negotiate are removed — issue #315)

A Graceful Restart peer could come back with an OPEN that lists IPv6 unicast in the Graceful Restart
capability with the Forwarding State bit set, but has no Multiprotocol capability for it. ironbgpd
kept that peer's stale IPv6 routes. The peer could not refresh or withdraw them, and its End-of-RIB
would have been discarded, so only `stale_route_time` (180 s by default, `0` for never) removed them.
The same happened to IPv4 routes when the OPEN listed other families only.

They are now removed as soon as the session is re-established, as for a clear F bit. RFC 4724 §4.2
does not name the case, so this is a local decision, recorded as ADR-110. A family that is negotiated
behaves as before.

Tests: `a_family_the_new_session_did_not_negotiate_is_removed` and
`a_family_negotiated_again_later_is_learned_afresh` failed before the fix.

---

## 2026-12-23 (CI: stacked and retargeted pull requests get checks — issue #176)

CI ran only for pull requests into `main`, and not when a pull request's base
changed. So a stacked one had no checks, and could reach `main` that way once
its parent merged: #728 merged with no pull request run at all. `ci.yml` now
runs for a pull request into any branch. A new workflow, `ci-base-changed.yml`,
calls it again when the base changes, and shows the results as
`Base changed / ...`. Editing a title or description adds one skipped check and
neither re-runs, cancels nor replaces the real ones.

---

## 2026-12-23 (ironbgp-loadtest: the soak's batch hook fills a queue itself — issue #609)

The required hook `batch-larger-than-update-channel` sent one batch of 1000 distinct routes to peers
that were all reading, and failed the run if no queue happened to fill. That depends on how fast the
peers read, so it failed on a correct daemon: 3 of 12 `--reproduce` runs here.

One observer now stops reading first, and changes are made until its queue is full and nothing
leaves it any more. The batch then has to reach the reading observers meanwhile, and the stopped one
once it reads again, on the session it had, with nothing left pending.

A hook that never reached the state it is for now reports `NOT MET` instead of `FAIL`
(`PRECONDITION NOT MET`, exit 2, with `--reproduce`). A required one still fails the run. The table
dump hook uses it too, but still relies on the load to fill the queue.

Controls: a daemon that drops pending work at a full queue fails the hook, and a run that may not
fill the queue ends `NOT MET`. `distinct_batch_verdict` has unit tests for both, for a session that
is reset and for a reader that misses routes; a broken contract is a failure even if no queue was
full.

The hook `stalled-peer-closed-by-send-hold-timer` allowed the daemon 480 s and a 30 s margin to
close a peer that stopped reading. The daemon looks for acknowledgements every 60 s and is
documented to take up to 540 s (ADR-067), so the hook failed on a correct daemon in 3 of 3 smoke
runs. It now allows the documented bound and the same margin.

---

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

---

## 2026-12-23 (e2e: stops, crashes and the next start, on a real kernel — issue #342)

Until now only in-process tests, against a recording kernel, showed what a stop
does to the kernel routes. `tools/ironbgp-e2e/tests/shutdown_fib.rs` runs the real
binary in a container, in a network namespace that outlives it, and reads the
table with `ip` in both families, null routes (RFC 7999) included:

- `shutdown_mode = "withdraw"` removes every route the daemon installed and
  empties the route journal.
- `"retain"` leaves them, and the next start removes them before it has a
  session. The exit status is 0, or 1 with a route still blocked by another
  program's.
- After a SIGKILL the next start removes exactly the routes the journal names.
- With the journal gone, a start removes nothing.

Another program's routes, in the same table with the same protocol number, survive
every case, those equal in every field to one of the daemon's included. Originated
routes never appear (ADR-109).

No change to the daemon.

---

## 2026-12-23 (ironbgp-rib, ironbgpd, ironbgp-bmp: the tables hold a prefix and a shared attribute record — issue #506, ADR-113 step 2)

Every route in an Adj-RIB-In or a Loc-RIB was an allocation of its own, though
most routes repeat another's attributes. An entry is now the prefix (or the
peer's index), whether the route is stale, and a pointer to a read-only record
that the routes with the same attributes share: 16 bytes for IPv4. Routes
received in one UPDATE share a record per next hop; originated routes share one
per distinct set of attributes. What is selected, stored and sent does not
change.

| | Before | After |
|---|---|---|
| 2.9M originated routes, two receivers, peak | 835 MiB | 523 MiB |
| Full tables from 1 / 4 / 8 peers, peak | 350 / 1,034 / 1,928 MiB | 254 / 633 / 1,144 MiB |

Originating took 5% less time, taking in the full tables 3 to 4% less.

- **New metrics.** `ironbgpd_rib_stored_routes{table}` and
  `ironbgpd_rib_attribute_records`. The second follows the variety of routes
  held; growth at rest is a leak, and the soak fails on it.
- **`ironbgp-rib` API (breaking).** `Route`'s attributes are in `Route::attrs`, a
  `RouteAttrs`, still reached as `route.med` through `Deref`. New: `AttrRecord`,
  `RecordSet`, `RecordTable`, `live_records`, `LocRib::insert_replacing`,
  `withdraw_removing` and `candidates_len`. `RouteRef::ptr_eq` tells whether two
  routes share a record, whatever their prefixes.
- **`Route::received_at` is gone**, with
  `RouteBuilder::received_with_shared_as_path`. Nothing in the daemon read it.
- **`ironbgp-bmp`:** a `RibView` gives a route's time of receipt (RFC 7854 §4.2)
  through `received_at_v4` and `received_at_v6`.

Tests: `daemon/shared_attrs_tests.rs` runs random UPDATEs, session losses,
End-of-RIBs, originations and policy changes through the daemon and through a
model of the storage it replaced, and compares every table and UPDATE. It was
written against the old storage first, and catches seven planted defects.
`ironbgp-rib`'s `record_tests.rs` has a mutant for each defect ADR-113 names: a
field left out of the key, a record edited in place, staleness in the record or
lost from a candidate, a record freed while in use, a record kept after its last
route. `rib_gauges.rs` and `tests/live_records.rs` check that records are freed.
Three scenarios in `headtohead --mode reference` change, replace and withdraw
routes of one UPDATE one at a time.

---

## 2026-12-23 (ironbgp-rpki: TCP keep-alive on the cache connection — issue #408)

RFC 8210 §9: caches and routers "SHOULD enable keep-alives when available in the chosen
transport protocol". The RTR client didn't, so a connection that died while idle was
noticed only at the next query, up to a Refresh Interval later (an hour by default).

The kernel now sends a probe after 60 s of silence and one every 10 s after that, and ends
the connection when 6 go unanswered: about two minutes. The times are set explicitly
because Linux's own default waits two hours. A connection ended this way is a lost one like
any other: the validated prefixes and the serial are kept, and the client reconnects after
the Retry Interval.

One test reads the options back from the socket. Another (Linux) reads the kernel's
keep-alive timer for a running client's connection.

---

## 2026-12-23 (ironbgp-rpki: report unexpected PDUs, refuse the remaining wrong lengths — issue #229)

A cache that sent a well-formed PDU where it isn't allowed (a query, a Prefix before the
Cache Response, a stray Cache Reset) had its session dropped without being told why. It
now gets Error Report 0, "Corrupt Data", with the PDU: RFC 8210 §12 has no code for the
case, and 0 is the code for what no other code specifies. The validated prefixes stay in
use until their Expire Interval, and the next query asks for the full set instead of
repeating the one that drew the wrong answer.

Three inputs that were accepted are now refused: a Router Key shorter than its layout
(§5.10, code 0), a version 0 Router Key (RFC 6810 has no such type, code 5), and an Error
Report with bytes after its text (§5.11: the session is dropped and nothing is sent, also
for code 2, which otherwise keeps the session).

After an Error Report the client now reads and discards input until the cache closes, for
at most 1 s. It used to close with input unread, which resets the connection and can
destroy the report. The Retry Interval still counts from the failure.

Tests send raw bytes at each point of a session, for versions 0 and 1, and parse the reply
without the crate's codec. One checks that a cache which misbehaves on every connection is
retried once per Retry Interval and costs no data before Expire.

---

## 2026-12-23 (ironbgp-rib, ironbgpd: stored routes are read through `RouteRef` — issue #506, ADR-113 step 1)

The first of ADR-113's steps towards tables that hold a prefix and a shared
attribute record. What is selected and sent does not change.

- **`ironbgp-rib` API (breaking).** `AdjRibIn` and `LocRib` return `RouteRef`, a
  `Copy` view with an accessor per field, where they returned `&Route`.
  `RouteRef::to_route` gives an owned `Route` to edit. `RibView::best`,
  `select_best`, `select_best_with_oracle`, `select_best_among` and
  `next_hop_resolves` use it too. `SharedRoute` replaces `Arc<Route>` in
  `insert`, `AdjRibIn::withdraw`, `get_shared` and `shared_routes`.
- **An Adj-RIB-Out no longer keeps `received_at`.** It was part of the key of
  the shared attribute sets (ADR-084), so routes alike in every attribute but
  received in different seconds kept a set per second. They now share one.
  Nothing read the time from there; a route read back from an `AdjRibOut` has
  `received_at` 0. The Adj-RIB-In and the Loc-RIB keep it as before.
- **`ironbgp-policy`:** `OtcLeakCondition::is_leak` judges an OTC value alone.

Tests: `routes_received_at_different_times_share_a_set` (fails with the time
in the key); `routes_with_differing_attributes_stay_distinct`, whose control
now leaves out each field of the key in turn.

---

## 2026-12-23 (ironbgpd: the Restart Time deadline is kept on tokio's clock — part of issue #253)

- `the_restart_time_deadline_updates_the_rib_gauges` failed on a loaded machine. The deadline for a
  restarting peer's routes (RFC 4724 §4.2) was taken from the standard library's clock, and the timer that
  waits for it runs on tokio's, which the test pauses. When the setup took more than a second of real time,
  the deadline fell after the moment the test checks. The deadline is now on tokio's clock, as the stale
  timer's is. The daemon behaves as before: outside tests tokio's clock is the standard library's.
- The `ironbgpd` integration tests print the end of the daemon's log when they fail. Seven tests in
  `shutdown.rs` once failed with "the daemon never dialled the peer", which does not say why; their cause is
  not known.

---

## 2026-12-23 (ironbgpd: removing a peer removes its metric series — issue #243)

`RemovePeer` set a peer's gauges to zero and left every series it had, so a daemon whose peers
come and go collected them until it was restarted, and `ironbgpd_bgp_session_up == 0` kept an
alert firing for a peer that was gone.

- **All of them go:** when the removal completes, no series with the peer's `peer` label is left,
  counters, histograms and those recorded by the session included. What a closing connection
  still records afterwards does not bring one back.
- **A peer added again starts from zero,** which Prometheus reads as a counter reset.
- Metrics are listed by name in a fixed order.

A metric added later is covered without being listed anywhere, as long as it names its peer in
the `peer` label; a test refuses label names it does not know.

---

## 2026-12-23 (ironbgp-session: a refused attempt counts once towards automatic_retry_limit — issue #647)

RFC 4486 §4 bounds "the number of consecutive automatic retries" after the peer refuses the session
with a Cease. The session counted refused connections instead. When both sides connect at once an
attempt has two, and a peer that refused both used up two retries, so the session gave up after
about half of `automatic_retry_limit` and stayed down until `StartPeer`.

An attempt now counts once if the peer refuses its connection, however the other one then fails, and
not at all if the session establishes over the other. The attempt that reaches the limit therefore
waits for its second connection (at most 240 s, that connection's OPEN timeout) before the session
stops, where it used to close it. The error log and
`ironbgp_session_automatic_restarts_stopped_total` come when the session does stop.

`automatic_retry_limit = 0` has no bound and is not affected. The same rule has applied to the wait
between restarts since #611 (ADR-023).

Tests, on a paused clock: `transport/tests/refusal_limit.rs`, where counting each connection gives 2
attempts instead of 4 at a limit of 3, and `an_attempt_that_goes_on_is_refused_at_most_once`.

---

## 2026-12-23 (ironbgpd: a route withdrawn and back around a ROUTE-REFRESH is sent again — issue #702)

RFC 2918 §4: on a ROUTE-REFRESH, "the BGP speaker should re-advertise to that peer the
Adj-RIB-Out". A route the peer held, whose withdrawal was still waiting to be sent when the peer
asked, was not re-advertised if it came back before the withdrawal went: the pass that answers
visits only the routes there are, and the change back then settled as "the peer already holds it".
The peer's table was right, but a peer that asked because it had lost or re-filtered its copy did
not get that route.

While a ROUTE-REFRESH is unanswered, a change back to the route the peer holds is now sent, and
so is a later change back to a route set aside before the pass ended. This costs no work per route
at the request.

Found by the outbound model at 300,000 cases. Its case count can now be set with
`IRONBGP_OUTBOUND_MODEL_CASES`. The regression tests are the model's minimal case and the two sequences in the
issue; the negative control is `RefreshLetsChangesSettle`.

---

## 2026-12-23 (headtohead: reference scenarios, differential testing against BIRD, FRR and GoBGP — part of #669)

`headtohead --mode reference` (`just headtohead-reference`) sends the same scripted BGP events to
ironbgpd, BIRD 3.4.1, FRR 10.7.1 and GoBGP 4.12.0 and compares what each sends on, read from the
wire at a receiver, with the outcome the RFCs fix. The scenarios are RFC 4271 §9.1.2.2's
tie-breakers one at a time, withdrawal and fallback, a peer flap, export policy that rewrites
communities, and RFC 7606's reactions to malformed attributes, in IPv4 and IPv6. Every expectation
quotes the RFC text it comes from. Eight negative controls run with every run, and a scenario that
observed nothing fails. No daemon code changes. Results, settings and limits are in
`tools/ironbgp-loadtest/HEADTOHEAD.md`.

---

## 2026-12-23 (headtohead: the CPU reader's test no longer assumes an idle core)

`proc_cpu_reports_cpu_a_process_burned` (#718) required a child spinning for 0.5 s of wall time to
be charged at least 0.3 s of CPU. On a busy runner a correct reader fails that: sharing one CPU
with three other processes, the child was charged 0.12 s. The test now burns 0.3 s by the kernel's
own CPU clock (`CLOCK_PROCESS_CPUTIME_ID`) and requires the reader's figure to agree with that
clock before and after, whatever the wall time (TESTING.md lesson 5). `a_wrong_cpu_reader_is_caught`
is its negative control: a reader stuck at one figure, and one that misreads the tick.

---

## 2026-12-23 (ironbgpd: maximum-prefix restarts months apart are not consecutive — issue #737)

With `max_prefixes_restart`, a peer that exceeds its prefix limit is started again at most
`automatic_retry_limit` times in a row (default 10). A long stable session did not end the row, so a
peer that overran its limit now and then, with months of normal service between, was held down in the
end until an operator called `StartPeer`.

RFC 4486 §4 bounds "the number of consecutive automatic retries". A session that stays Established
for an hour now clears the count, however it ends. Reaching Established does not: a peer that always
sends too many routes establishes every time, and is still held down after the same number of
restarts. Neither does the time spent held down. The RFC names no time; why an hour, and not the 60 s
of the reconnect damping, is in ADR-023.

Tests, on a paused clock: `overruns_months_apart_are_not_consecutive` and
`a_recovered_session_ends_the_run_however_it_ends` failed before the fix;
`a_peer_over_its_limit_after_every_restart_is_held_down` guards the bound.

---

## 2026-12-23 (ironbgp-sys, ironbgpd: no route is installed with this host as its next hop — issue #318)

RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the next hop."
An IPv4 route whose NEXT_HOP was another of the host's own addresses was installed with
the host as its gateway: next hops resolve in one routing table, and the host's addresses
are in another (`local`). Linux refuses such a gateway for IPv6, but the IPv6 route was
still selected and advertised, and in both families an address reached through a default
route was installed through that route's gateway.

- `ironbgp-sys` follows the host's addresses beside the resolving table
  (`FibSnapshot::is_own_address`, `own_addresses`), and `next_hop_v4`/`next_hop_v6`
  refuse a NEXT_HOP, or an immediate gateway, that is one of them.
- A **received** route with such a NEXT_HOP is ignored, as one with our session address
  already was (§6.3 (a)): kept in the Adj-RIB-In, not selected, installed or advertised.
- An **originated** route with one is still selected and advertised; only installing it is
  ruled out. It now counts in `ironbgpd_bgp_fib_routes_uninstalled`, with one warning per
  next hop.
- An address added or removed at run time is followed: a walk of the received routes
  finds those it touches and judges them again, in holds of at most 4,096 routes and
  2 ms, plus sending what changed. A further change during the walk starts it again for
  every address that changed since it began. Selection takes turns with it.
  `AdjRibIn::part` (new, `ironbgp-rib`) is what it resumes by.

With 1M IPv4 and 1M IPv6 routes from one peer (`lock_hold_survey_own_addresses`, release
build, four runs on a machine that was **not quiet**, so indicative only), the longest
hold of the state lock was 1.0 ms when the change touched no route (some 515 holds,
0.2-0.25 s in all) and 7.5 ms when it touched all of them (1,030-1,990 holds,
3.3-6.2 s in all).

IPv6 link-local addresses and `::1` are not recognised, since other hosts have the same
ones.

Tests: `own_addresses_tests` (controls `OnlySessionAddressIsOwn`,
`OwnAddressChangeIgnored`, `OwnAddressImportInOneHold`, `OwnAddressScanInOneHold`,
`OwnAddressWalkNotRestarted`, `OwnAddressWalkForgetsFirstChange`),
`this_host_is_never_a_next_hop_to_install`, and on a live kernel
`an_address_assigned_to_the_host_is_not_a_next_hop_until_removed` and
`fib::kernel_tests::ipv4_address_of_this_host_is_never_a_gateway` / `ipv6_...`.

---

## 2026-12-23 (ironbgp-lab: the router's reads during an outage are saved with the run — issue #614)

The judge reads the router's table while the session is down and decides `judge.gr.retained.*` from
it, but kept the read only in memory. `ironbgp-lab rejudge` therefore had none, and reported the
verdict as "recorded pass, now absent" for every Graceful Restart run with an outage.

Each read is now saved as the router printed it (`router/outage-<n>-…`, at FRR and vJunos), and
`outage-reads.json` lists the reads with their times. `rejudge` parses them with the code the run
used. A saved table that is missing or damaged fails the verdict and is named; a run from before this
change is still judged without it, as before, and says so. XRd is unchanged: its table is its BMP
stream, read at the end.

Tests: `a_saved_outage_read_is_judged_again_as_it_was` compares the verdict, reason and detail for a
run that retained its routes and one that lost one, then alters and removes a saved table and
requires the verdict to change.

---

## 2026-12-23 (ironbgp-lab: `speaker-outage` no longer announces a removed prefix again before the router is read)

`speaker-outage --graceful-restart` failed `judge.latency.session_end` in both
families on every run at the default size. The fault was the scenario's, not
ironbgpd's. While the speaker is down the controller withdraws the table's last
two routes per family; the router keeps them stale and removes them at the next
session's End-of-RIB (RFC 4724 §4.2). About two seconds later the scenario's
churn announced one of the two again as its "new" prefix, so the table read at
the end could not show that the route had left, and the judge said so
("unconfirmed"). It had gone unnoticed while such a removal was judged against
the 10 s withdrawal limit, which the announcement beat; since #703's change the
removal is due at End-of-RIB, and the announcement comes after it.

The churn after an outage now stays clear of the removed prefixes and announces
one the table never held, in `speaker-outage`, `outage-reconcile` and
`host-loss`. `host-loss` had been given a fix for this already, but one that
still touched the removed prefixes with tables under about 100 routes. The
verdict is unchanged. Tests:
`churn_after_an_outage_leaves_the_outages_removals_alone` and
`a_removal_left_to_end_of_rib_needs_the_final_read`.

---

## 2026-12-23 (ironbgpd: every iBGP speaker ignores a route it originated itself — issue #356)

A route reflector may send a router its own route back, with that router's BGP Identifier as the
`ORIGINATOR_ID`. ironbgpd ignored such a route only when it was a reflector itself. As a reflector's
client, or a plain iBGP speaker, it stored the route and could select and install it.

RFC 4456 §8: "A router that recognizes the ORIGINATOR_ID attribute SHOULD ignore a route received
with its BGP Identifier as the ORIGINATOR_ID." The check now runs on every internal session. The
handling is the one a reflector already used (ADR-014): the looped announcement is treated as
withdrawn, so the peer's older route for the prefix goes too, and the UPDATE's own withdrawals
apply. No NOTIFICATION is sent.

The `CLUSTER_LIST` check still runs only on a reflector, the only speaker with a `CLUSTER_ID`. Setting
`cluster_id` without an `is_rr_client` peer does not enable it. From an external peer or a
confederation member both attributes are still discarded (RFC 7606 §7.9, §7.10), so they can't make
us ignore a route.

Tests: `rr_loop_tests::{a_speaker_without_clients_ignores_a_route_it_originated,
a_speaker_without_clients_applies_the_withdrawal_in_a_looped_update}` failed before the fix, for IPv4,
IPv4 in `MP_REACH_NLRI` and IPv6. `a_speaker_without_clients_keeps_every_other_reflected_route` and
`our_originator_id_from_an_external_peer_is_no_loop` guard the limits of the check.

---

## 2026-12-23 (ironbgpd: an originated IPv4 route no longer leaves the learned one it displaces in the kernel — issue #323)

With `fib_install = true`, originating an IPv4 prefix that a peer also announces left the peer's
route in the kernel, still forwarding, although the originated route was selected and advertised.
A later change of the routing table could then install the originated route itself. IPv6 did
neither since #305.

Both families now follow one policy (ADR-109; RFC 4271 §3.2 leaves it to the implementation): an
originated route is never installed, the kernel route the daemon had added for the learned route it
displaces is removed, and the learned one is installed again when the originated one is withdrawn
or its next hop stops resolving. Routes of other sources are not touched. A best route with no next
hop of its own family also removes what the daemon had added, instead of being skipped.

**If this host forwards traffic, give it a route of its own for every prefix it originates.**
Otherwise a less specific route applies to packets for that prefix, and a default route toward the
router the prefix is advertised to makes them loop.

A displacement is logged with the prefix and the peer, at a bounded rate, and counted in the new
`ironbgpd_bgp_fib_displacement_removals_requested_total{afi}`. It counts requests; a removal the
kernel refuses is still a write failure.

`daemon::originated_fib_tests` covers both families, and `fib::kernel_tests` the kernel itself. The
system model no longer tolerates the defect, and finds it when it is put back
(`Ipv4OriginationSkipsFib`).

---

## 2026-12-23 (ironbgp-session: one OPEN without capabilities after a peer refuses them — issue #224)

A peer that does not know the Capabilities parameter answers our OPEN with OPEN Message Error /
Unsupported Optional Parameter. RFC 5492 §3: "the speaker SHOULD attempt to re-establish a BGP
connection with the peer without sending to the peer the Capabilities Optional Parameter." The
session sent the same OPEN for ever, so it never came up.

The next OPEN after such a refusal now omits the parameter. It waits the usual damped
`IdleHoldTime`, and the one after it carries the capabilities again, so a session loses them only
until its next reconnect. A session without them carries IPv4 unicast only, with two-octet AS
numbers and 4,096-octet messages, and uses none of the capabilities the peer lists.

The capabilities are still sent, so the session stays down as before, where one without them would
silently not be what was configured: a local or peer AS number above 65535 (RFC 6793 §4.2.1), a BGP
Role (RFC 9234 §4.1), Graceful Restart with a Restart Time (RFC 4724 §4.2), a required capability,
no IPv4 unicast, or a peer that has accepted them since the session was started (RFC 4724 erratum
6217). Each case logs a WARN. See ADR-107.

A session without capabilities looks Established like any other, so it is now marked while it
lasts: `PeerState.opened_without_capabilities` (field 18), `ironbgp peer get` and `peer list`, and
the gauge `ironbgpd_bgp_session_without_capabilities{peer}`. A refusal received only on a collision
candidate now earns the retry too.

Tests: `tests/open_retry_without_capabilities.rs` (bytes over TCP; both fail without the change),
`tests/open_retry_log.rs`, `src/fsm/open_retry_tests.rs`,
`a_candidate_completes_after_the_peer_refuses_our_capabilities`,
`a_refusal_on_the_candidate_alone_gets_the_open_without_capabilities`, and in `ironbgpd`
`rfc5492_3_the_default_peer_is_retried_without_capabilities` and
`a_session_without_capabilities_is_reported_while_it_lasts`.

---

## 2026-12-23 (ironbgp-session, ironbgpd: four wrong answers to malformed input — issue #529)

None of these affects a peer that follows the RFCs.

- **A bad Marker is always Connection Not Synchronized** (RFC 4271 §6.1). The codec checked the
  Length first, so octets that are not BGP, an HTTP reply for instance, were answered with Bad
  Message Length. It now checks the Marker first, and no longer waits for the body that the octets
  after a bad Marker seem to announce.
- **An OPEN in the RFC 9072 extended format is Unsupported Optional Parameters**, as §3 of that RFC
  expects of a speaker without it. It usually got subcode 0, because its one-octet length, normally
  255, was taken for the length of what follows.
- **A capability longer than its RFC defines is malformed**: OPEN Message Error, subcode 0 (RFC 4271
  §6.2). The extra octets were ignored. This covers Multiprotocol, Route Refresh, Extended Message,
  BGP Role and Four-Octet AS. Graceful Restart still ignores octets after its last whole family.
- **A multicast or reserved prefix is ignored** (RFC 4271 §6.3): one inside 224.0.0.0/4, 240.0.0.0/4
  or ff00::/8. It was imported like any other, and on an internal session, which has no default
  reject, installed and advertised. It now stays in the Adj-RIB-In as ineligible, is logged at WARN
  (the session's first, then a summary at most every 60 s) and counted in the new
  `ironbgpd_bgp_nlri_ignored_total{peer, reason="semantic"}`. The rest of the UPDATE is used and the
  session stays up.

Tests, each failing without its fix: `a_bad_marker_is_not_synchronized_whatever_the_length_says`,
`an_extended_format_open_is_an_unsupported_optional_parameter` and
`an_overlong_capability_is_open_error_unspecific` (bytes over TCP), and
`daemon::ignored_nlri_tests`, whose mutants are its negative controls.

---

## 2026-12-23 (ironbgpd tests: a metrics-port test starts again when its BGP port is taken — issue #253)

`a_metrics_listener_that_cannot_be_bound_is_degraded` failed once, on a busy machine, with
`no_bgp_listener`: it chose a free BGP port, released it, and another process took it before the
daemon bound it (TESTING.md lesson 6). It now starts through `start_tuned`, which starts the daemon
again on other ports when one other than the metrics port is taken.

---

## 2026-12-23 (ironbgpd: a BGP listener that cannot be bound again is reported down — issue #312)

Adding or rotating a TCP MD5 key replaces the BGP listening socket, and the old one must be gone
before the new one can be bound. When that bind failed, nothing listened for the address family
until a retry succeeded, yet `/readyz` said all was well and the log had a line every 100 ms.

- **Health.** `bgp_listener_ipv4_down` or `bgp_listener_ipv6_down` holds from the first failed bind
  until one succeeds: degraded while the other listener accepts, not ready when none does. The daemon
  does not exit: it retries, and its sessions stay up.
- **Metrics.** `ironbgpd_bgp_listener_bind_failures_total{afi}` counts every failed attempt.
  `ironbgpd_bgp_accept_errors_total{afi}` counts other accept errors (the descriptor limit, say),
  which are not an outage and are not reported as one.
- **Log.** The first failure, then at most a line every 10 seconds, and one at the recovery. Accept
  errors have the same bound.
- **`ironbgp-session`.** `BgpListener::on_replacement` reports the outcome of each replacement as it
  happens, and `BgpListener::is_listening` tells the two kinds of accept error apart.

The old socket is not kept until the new one is ready: Linux refuses a second bind beside a listening
socket without `SO_REUSEPORT`, and listening on the old one again would let in connections from
before the key change.

The tests make the kernel itself refuse the bind, for each family and through a whole daemon's
`/readyz`, and hold a process at its descriptor limit. Five mutants show that they fail when the
outage, its family, its end, the log's bound or the kind of error is wrong.

---

## 2026-12-23 (ironbgpd: `check` refuses an IPv4 listener on the port of one at `::` — issue #363)

`ironbgpd check` took listeners of different address families as never clashing. On Linux an IPv6
socket without `IPV6_V6ONLY` takes its port on IPv4 too (RFC 3493 §5.3), and that is how the
management, metrics and health listeners are bound: neither the standard library nor Tokio sets the
option on a TCP socket. So `metrics_address = "::"` with `health_port` equal to `metrics_port`
passed the check, and the daemon then ran without metrics, whose bind failed with `EADDRINUSE`. Such
a file is now refused at start as well, since a start runs the same check.

A listener at `::` now overlaps every IPv4 address, and one at an IPv4-mapped address overlaps the
IPv4 address it holds, where IPv6 sockets accept IPv4 on this host. That is read from a new socket,
so it follows `net.ipv6.bindv6only`: with `1` such a pair is still accepted. The BGP listener is
unchanged; it sets the option itself.

Tests: `check_and_the_kernel_agree_on_an_ipv6_wildcard_beside_an_ipv4_listener` (fails on the old
code), `the_kernel_agrees_about_which_listeners_clash` binds every pair of addresses and compares the
outcome with the model, and both settings are covered in `validation::tests`.

---

## 2026-12-23 (ironbgpd, ironbgp-client: a listing is whole or fails, whatever the size of its routes — issue #115)

`ListRoutes` counted a page in routes only, so routes with many communities made
pages over gRPC's 4 MiB limit and `list_all_routes` failed with `OUT_OF_RANGE`.
A page now also ends before 3 MiB, as `ListOriginatedRoutes` pages do, and no
longer sorts the whole table first. `ironbgp route list` and the client's
`list_routes` read pages, so they work for a table of any size.

The client fails a listing whose page token repeats
(`ConvertError::RepeatedPageToken`) instead of reading for ever, and asks an
older daemon for smaller pages when one is too large to decode.

**Behaviour changes.** Without `page_size`, `ListRoutes` and
`ListOriginatedRoutes` answer `FAILED_PRECONDITION` for a table over 4 MiB, also to a
client that accepts more: use `page_size`. `ListRoutes` pages are in address
order, IPv4 first, not in the order of the prefix text, and a `page_token` that
is not a prefix is refused with `INVALID_ARGUMENT`.

---

## 2026-12-23 (ironbgp-session, ironbgpd: a late reset no longer ends the session that replaced the one it was for — issue #173)

The daemon resets a session when it reads an UPDATE that RFC 7606 §5.2 answers with a session reset.
The command did not say which session it was for. If the peer had already closed that connection and
come back (from about 1 s, the `IdleHoldTime`) while the daemon was behind on events, the new
Established session was sent the old one's NOTIFICATION and dropped.

`SessionCommand::AutomaticStop` now names its session by that session's UPDATE queue
(`SessionInfo::updates`), which closes when the session ends, and is ignored after that. A
maximum-prefix or operator stop names no session on purpose: it holds the peer down whatever
connection it has by then.

The state machine also handles `AutomaticStop` (RFC 4271 Event 8) in Connect, Active, `OpenSent` and
`OpenConfirm` as §8.2.2 says, instead of ignoring it there. The daemon never causes that: it can only
name a session that was Established.

API change in `ironbgp-session`: `SessionCommand::AutomaticStop(notification)` is now
`SessionCommand::AutomaticStop { session, notification }`.

Tests: `daemon/late_reset_tests.rs` (a real session and the real event loop; fails on the previous
code), `a_reset_applies_only_to_the_session_it_names`, and per state
`automatic_stop_before_established_drops_the_connection_and_retries` and
`a_lasting_stop_holds_whichever_side_of_an_automatic_stop_it_falls`.

---

## 2026-12-23 (ironbgp-sys, ironbgp-session, ironbgpd: TCP MD5 for IPv6 peers — issue #188)

A peer with an IPv6 address and an `md5_password` was refused: the kernel adapter only built the
IPv4 form of `TCP_MD5SIG`. It now builds the `sockaddr_in6` form as well, so keys are installed for
IPv6 peers on the sockets ironbgpd dials from and on the IPv6 listener, and Linux enforces them
(RFC 2385 §2.0, RFC 5925 §8). The configuration check that refused such a peer is gone, and so is
`TcpMd5Unsupported::Ipv6Peer`. Hosts other than Linux still refuse every key.

**Check before upgrading:** an IPv6 peer with a password under `tcp_md5_enforcement = "best-effort"`
used to connect without authentication. It now signs, so the router needs the same password.

A key for a link-local address applies to it on every link, because the kernel can tie a key only to
a VRF. A key for an IPv4-mapped address protects the connection ironbgpd dials; write such a peer as
IPv4 so that it can connect too.

The live-kernel tests of the adapter, `BgpListener` and the daemon now run over `127.0.0.1` and over
`::1`: the right key connects; a wrong, missing or removed one does not. New:
`a_keyed_session_dials_only_a_peer_with_its_key`, `a_key_for_an_ipv4_mapped_peer_is_enforced` and, in
a network namespace, `a_key_for_a_link_local_peer_covers_every_link`.

---

## 2026-12-23 (ironbgp-rib tests: the growing table's churn test always reaches a rebuild)

`churn_at_a_steady_size_rebuilds_in_place_and_never_splits` failed once in CI
with "no rebuild in place: the case was not reached". It relied on removals
leaving deleted slots, but `hashbrown` frees the slot of an entry that is not
in a long run of occupied ones, so whether the segment's room was ever used up
depended on the map's random hash seed: 74 of 1,000,000 seeds never got there.
The test now chooses its hashes so that every removal leaves a deleted slot.
The table itself was not at fault.

---

## 2026-12-23 (ironbgpd tests: the Restart Time check no longer depends on the reader getting CPU — issue #630)

`tests/gr_notification.rs` showed that a route was kept until the Restart Time by a management-API
read that had to start within the last 250 ms of it. On a loaded machine the reader could get no CPU
in that window, and the test then failed on a correct daemon. The tests that a route is flushed at
once had the same weakness: a read had to finish within the Restart Time.

The verdict now comes from the daemon's own log. The `GR restart window expired` line says when the
flush began and, new in this change, how many routes the Loc-RIB still held from the peer
(`routes_ipv4`, `routes_ipv6`): one route held, no earlier than the Restart Time, is what the test
has to show. For a flush it is the `session down` line, written once the routes are withdrawn, within
a Restart Time of the `NOTIFICATION received` line. The
Loc-RIB is still read throughout, and a read that finds the route gone too early, or still there too
late, fails the test. No timeout or tolerance changed.

Two tests hold the reader off until after the Restart Time and must reach the same verdict. Negative
controls: a window one second short, one four seconds long, a route that leaves the Loc-RIB before the
window ends, and a Cease without the "N" bit that retains the route each fail the tests, with the
reader running and held off.

---

## 2026-12-23 (ironbgpd: next hops resolve when the kernel route writer cannot be opened — issue #313)

With `fib_required = false`, a route writer that could not be opened also left the
kernel table unread, while next hops were still looked up in it. None resolved,
apart from IPv6 link-local ones, so no other route, learned or originated, was
selected or advertised. `/readyz` said only `kernel_fib_unavailable`.

Reading the table does not need the writer, and RFC 4271 §9.1.2.1 asks only
whether the Routing Table holds a route to the next hop. The table is now read
and followed either way, as with `fib_install = false`. Every next hop is not
taken for reachable instead: §9.1.2 excludes routes whose next hop is not
resolvable.

**Behaviour change:** such a daemon now advertises learned routes it does not
install, as it already did for a write the kernel refused (#317). On a host that
forwards on them, `fib_required = true` stops the start instead; it does not stop
routes being advertised after a later write fails.

- `kernel_fib_unavailable` and the startup warning say that learned routes are
  advertised but not installed.
- If the table cannot be read either, routes stay unselected, and the
  `kernel_fib_tracking_unavailable` detail and the log say so.
- `ironbgpd_bgp_fib_routes_uninstalled` and `..._blocked` have no series without
  a writer. They stood at 0, although nothing was installed.

---

## 2026-12-23 (ironbgp-sys, ironbgpd: the copy of the kernel's routing table is checked against the kernel — issue #187)

Next hops resolve in a copy of the kernel's table that follows its notifications. Linux 6.16
and later can notify an IPv6 multipath route's deletion after the addition that followed it,
with no error, and the copy then lacked a route the kernel had: routes through it were
withheld. One family is now compared with the kernel every five minutes (less often for a
very large table). If they differ, the daemon logs a warning with a prefix and reads the
table again. Changes made while the table is read are not mistaken for a difference
(ADR-114).

**New metrics:** `ironbgpd_fib_snapshot_losses_total`, `ironbgpd_fib_snapshot_resyncs_total`
and `ironbgpd_fib_snapshot_checks_total{result}`. Losses and resyncs were only logged before.

`FibWriter::bgp_routes` returns an error when the kernel's answer is cut short or
interrupted. It used to return the routes read so far.

---

## 2026-12-23 (ironbgp-sys, ironbgpd: off Linux, the daemon says that no route is installed — issue #65)

With `fib_install = true` (the default) on macOS, every kernel write succeeded and did
nothing, and neither the log nor the health report said so. Opening the route writer there now fails,
as it does on a Linux host without netlink: the daemon starts, warns that learned routes are
advertised but not installed, and reports `kernel_fib_unavailable`. The gauges of routes not
installed have no series instead of a 0. With `fib_required = true` it does not start, as
before.

---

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

---

## 2026-12-23 (e2e: Docker chooses the host ports, and no test is retried — issue #598)

The end-to-end harness looked up a free host port, released it and gave the
number to Docker, so another test could take it first ("port is already
allocated"). Docker now chooses and binds the port in one step and the harness
reads it back, again after a container restarts. With that race gone,
`ironbgp-e2e` loses its two retries, which hid any intermittent failure.

Running without retries on a loaded machine showed two more races, now fixed.
The mock peers held a route or a session for a fixed 1 or 2 s so that the test
could see it, and a slow test looked too late: they now hold it until the test
says it has seen it. The image-user tests listed the daemon's threads and then
read each with a `docker exec`, and an idle one could end in between: one
command now reads them all.

A container that Docker creates but cannot start is now removed, and a session
that FRR does not establish in time is reported with both containers' logs.

---

## 2026-12-23 (ironbgpd: a heap-profiling build shuts down like any other — issue #415)

A build with the `dhat-heap` feature handled SIGTERM and SIGINT itself: it wrote its profile and
exited 0 at once, without telling its peers, withdrawing its kernel routes or recording a planned
restart. It now runs the normal shutdown, exits with its status, and writes `dhat-heap.json` last.

The profile's "at end" figures are therefore those after the shutdown, not those at the signal;
the peak (`t-gmax`) is what it was. Other builds are unchanged.

---

## 2026-12-23 (ironbgpd: `--help` and `--version` are answered, and an unknown option is an error — issue #517)

`ironbgpd` read its first argument as a configuration path unless it was `check` or `sidecar`, so
`--help`, `-h`, `--version` and any mistyped option failed with `failed to read --help: No such file
or directory`.

An argument that starts with `-` is now an option in every position. `-h`/`--help` prints the
commands, options and environment variables, and `-V`/`--version` prints the version, both with exit
status 0. Any other is refused with `unknown option '…'` and the usage on standard error, exit
status 1. `ironbgpd <config>`, `ironbgpd check <config>` and `ironbgpd sidecar …` work as before.

Two inputs that were accepted no longer are. An option after the configuration path
(`ironbgpd config.toml --verbose`) was silently ignored and is now an error. A file whose name starts
with `-` must be written `./-name`.

Tests: `options_are_answered_or_refused_and_never_read_as_a_file` runs the binary (it fails on the
old code), and `command_line::tests` cover every position and compare the operator's guide with the
help text.

---

## 2026-12-23 (ironbgp-sys: cached path MTUs and redirects are not mirrored as routes — issue #185)

When a router reports a smaller path MTU, or a redirect, the kernel caches it for that one
destination. From Linux 5.3 a route dump lists these exceptions as host routes with
`RTM_F_CLONED`, and the snapshot of the kernel's routes took them for real ones at startup
and at every resynchronization. No notification reports their end, so a next hop with one
stayed reachable after its route was withdrawn, until the next resynchronization. In IPv4 an
exception to a BGP route also made its destination count as reachable through an IGP, because
the kernel does not say which protocol it came from. In IPv6 it was counted among the BGP
routes the daemon warns about at startup.

They are now left out by their flag wherever a route message is read: dumps, the re-read of
an IPv6 sibling set, and notifications, where the kernel does not send them. Asking the kernel
to leave them out (`NETLINK_GET_STRICT_CHK`) would do so only for dumps, and would need
different dump requests.

Tests: `an_ipv4_path_mtu_exception_is_not_a_route` and `an_ipv6_path_mtu_exception_is_not_a_route`
have a live kernel learn a path MTU from an ICMP error, for a snapshot that starts after it and one
that resynchronizes; `a_cached_exception_is_not_a_route`,
`a_cached_exception_to_a_bgp_route_is_not_reported` and `a_reread_ignores_cached_exceptions`
need no privileges.

---

## 2026-12-23 (ironbgpd, ironbgp-session: a peer can no longer flood the log with refused routes or connections — issue #651)

An UPDATE of 1,000 prefixes with one bad NEXT_HOP wrote 1,000 WARN lines while the routing state
was locked, and a peer that kept connecting beside its session wrote up to three lines each time.
None of it was counted by reason. Only a configured peer could do this: a connection from any
other address was, and is, logged at DEBUG.

- **Refused routes:** one WARN line for the first UPDATE with each `reason`, with the number of
  prefixes, the first 8, and the attribute at fault; then a summary at most once a minute, also
  after the flood has stopped. This covers a bad NEXT_HOP, a missing mandatory attribute, AS 0,
  AS_SET, a confederation AS_PATH from outside, and a BLACKHOLE request without an agreement.
- **Refused connections:** the first five in any hour from each peer in full, the rest in a
  summary ten minutes later (ADR-097's bound). This covers duplicates of an Established session,
  refused collision candidates with their NOTIFICATIONs and Role Mismatch, a missing TCP MD5 key
  on the listener, and connections accepted without TCP MD5.
- **New metrics,** which count every one: `ironbgpd_bgp_routes_refused_total{peer, reason}`,
  `ironbgp_session_connections_refused_total{peer, reason}` and
  `ironbgp_session_unauthenticated_connections_total{peer}`.
- DEBUG has every event. What is done with the routes and connections has not changed.

**If you parse these lines:** `dropping route: ...`, `dropping IPv6 route: ...`, `ignored BLACKHOLE
announcement(s)...` and the per-UPDATE `... treat-as-withdraw` lines are now `refusing announced
routes: ...` on the target `ironbgpd::daemon::refused_routes`, and `peer` has only the address.

---

## 2026-12-23 (ironbgp-bmp: tested against FRR — issue #334)

The BMP station had met only GoBGP. It is now tested with a session recorded from FRR 10.7.1
(`bgpd -M bmp`): pre- and post-policy Adj-RIB-In, the Loc-RIB (RFC 9069), End-of-RIB, an announcement,
a withdrawal, Statistics Reports, Route Mirroring, and Peer Down from either side. After each step the
station's views are compared with FRR's own tables, read with `vtysh` when the session was recorded.

- The station read everything FRR sent correctly, so nothing in it changed.
- FRR 10.7.1 leaves some routes in a station's view: it sends no withdrawal for a route its import
  policy had rejected (RFC 7854 §5), nor for the Loc-RIB routes of a neighbor whose session ended (RFC
  9069 §5.4; fixed upstream after 10.7.1). These and its smaller departures are listed in
  `crates/ironbgp-bmp/tests/fixtures/README.md`.
- Negative controls: a lost withdrawal, a wrong policy flag and a lost End-of-RIB in the recording are
  each caught.

`tests/fixtures/record_frr.py` records the session again, inside FRR's own image. BIRD 3.4.1 can send
BMP too, for pre- and post-policy Adj-RIB-In only; it is not tested.

---

## 2026-12-23 (ironbgp-bmp: self-originated routes in the pre-policy Adj-RIB-Out — issue #333)

A router fills in some attributes only when it sends an UPDATE, so in the pre-policy
Adj-RIB-Out a mandatory attribute it doesn't know yet is "either zero or [has] an empty
length", and the receiver "will treat zero or empty mandatory attributes as
self-originated" (RFC 8671 §5.2). The station read an empty `NEXT_HOP` or `ORIGIN` as a BGP
speaker would and withdrew the route, and an empty IPv6 next hop put the view out of sync.

In that view such a route is now kept, and marked with `peer_type` `Local`. The mark also
covers a zero next hop and an empty `AS_PATH`, which were already kept. It doesn't cover an
`ORIGIN` of zero, which is the known value IGP. Every other view, and every other error in
this one, is handled by RFC 7606 as before.

---

## 2026-12-23 (ironbgp-session: path attributes are sent in ascending type order — issue #687)

RFC 4271 §5: "The sender of an UPDATE message SHOULD order path attributes within the UPDATE message
in ascending order of attribute type." The encoder put `MP_REACH_NLRI` / `MP_UNREACH_NLRI` first (RFC
7606 §5.1) and wrote the rest in the order it was given. ironbgpd builds `LOCAL_PREF` (5) before
`MULTI_EXIT_DISC` (4) and `LARGE_COMMUNITY` (32) before `EXTENDED COMMUNITIES` (16), and `AS4_PATH`
(17) came last. No receiver may object (§5: "MUST be prepared to handle path attributes ... that are
out of order"), and routes with only the usual attributes were in order already.

The encoder now writes the multiprotocol attributes first and every other one by type code. That
includes attributes passed on unrecognized, and the `AS4_PATH` and `AS4_AGGREGATOR` it adds for a
two-octet peer. Two of the same type keep their order.

Only the order on the wire changes. Which routes share an UPDATE, how UPDATEs are split and the size
arithmetic use `encode_attributes`, which is untouched. A list already in order is written as it
stands; one that is not costs one small allocation per UPDATE encoded.

Tests: `message/attribute_order_tests.rs` (exact octets, and a property over every attribute type, in
any order, toward two- and four-octet peers) and `daemon/tests/attribute_order_on_wire.rs` (reflected
IPv4 and IPv6 routes). All but the no-copy check failed with the old encoder.
Of the 42 recorded UPDATEs in `testdata/origination_wire.golden`, one changes, in order only.

---

## 2026-12-23 (ironbgpd: `AddPeer` says whether the peer was added — issue #182)

`AddPeer` answered `OK` as soon as the request was queued. If the daemon then
refused the peer, or could not save it, only the log said so. It now answers
once the peer is saved and added, and otherwise adds nothing and fails:

- `FAILED_PRECONDITION`: the address is still being removed, also when the
  removal overtakes the call;
- `INTERNAL`: the TCP MD5 key cannot be put on the BGP listener, or the peer
  cannot be saved;
- `UNAVAILABLE`: the daemon stopped with the call waiting, so the peer may or
  may not have been added.

**Behaviour changes.** Where the sidecar cannot be written (a read-only
directory), `AddPeer` now fails; it used to add a peer that the next restart
lost. A peer the config file names is still added. A peer whose required MD5 key
the listener cannot take is refused; it used to be added with its inbound
connections rejected. `GetFeatures` lists `FEATURE_PEER_ADD_CONFIRMED`.
`RemovePeer` still answers before it is applied and saved.

---

## 2026-12-22 (ironbgp-loadtest: `equivalence` compares everything a peer is sent; `just wire-diff`)

`equivalence --observer` compared only each prefix's final attributes at the observer peer, so
a performance change that sent a peer an extra, missing or different intermediate UPDATE passed.
It now compares the observer's whole UPDATE stream: per prefix, every announcement with its exact
attribute bytes and every withdrawal, in order and tagged with the workload step it arrived in,
plus the steps of End-of-RIB markers. Message packing and the order between prefixes are not
compared. Each step ends at an observed barrier (the observer holds exactly the exportable
Loc-RIB prefixes, including a sentinel the daemon queued after the step's changes), which also
replaces the fixed 50-second MRAI wait. `--churn` adds five phases: the observer's export
default toggled to reject and back, and a Graceful Restart of a loader (stale routes kept,
partial refresh, End-of-RIB removing the rest); the API offers no community-rewriting export
policy, so none is exercised. `just wire-diff` runs it against a ref; `just wire-diff-control`
(`scripts/wire-diff-control.sh`) is the negative control, a throwaway build that adds one
community to one prefix, which must be reported `DIFFERENT`. The loadtest peer can now advertise
extra capabilities (`PeerHandle::connect_with_capabilities`). Unit tests of the normalisation,
with a negative control for each compared property, are in `observed.rs`.

---

## 2026-12-22 (ironbgpd: a full-table walk no longer puts every prefix through the unsent index — issue #706)

ADR-101 (#674) put every announcement a walk found owed into `UnsentIndex` at its visit and
took it out again when it was sent. A quiet-machine profile at 3M IPv4 routes showed that upkeep
at 9–10% of a full-table send's samples, and the advertise and reset phases used about 26% more
CPU than before. A walk's visit now only notes the prefix, with its place in the pending set
(`overlap::Unsent`); every reader of the index, and every change to it other than the removal
of a sent prefix, first puts in the notes still pending. So each reader sees the index it saw
before, and ADR-101's rules and proof are unchanged, while a prefix that is sent before anything
asks never enters the trie. The notes are bounded (`NOTED_MOST`); past it they go into the index.
New tests: `no_gap_when_the_old_route_is_withdrawn_while_the_walk_has_the_new_one_pending`,
the counted-cost test `a_walk_that_nothing_overlaps_leaves_the_index_alone`,
`the_notes_of_a_walk_are_bounded` and two unit tests of the notes; negative controls
`WalkedLeftOut` (also in the system model), `WalkedNotBounded` and `WalkedIndexedAtOnce`.
The CPU effect is to be measured on a quiet machine.

---

## 2026-12-22 (ironbgpd tests: the slow-reader log test checks that its reader read — part of #253)

`a_slow_reader_gets_every_line_up_to_the_last_of_a_stop` failed once in CI with
lines dropped. The daemon was right: under back-pressure it stops waiting for
a reader that takes nothing for a second (ADR-094), and on a loaded runner the
test's own reader, or the machine, had stopped that long. Freezing the test
process for 1.5 s reproduces it; 0.6 s does not. The test now records its
reader's longest gap between reads and how late a 10 ms watchdog wakes, and
runs again (at most three times) only when lines were lost and one of them
reached 500 ms. Lines lost without such a stop still fail it, as do a torn
line or a failed stop in any run. Controls: with both measurements blinded the
freeze fails the test; a daemon that gives up after 1 ms fails it at once.

---

## 2026-12-22 (ironbgp-stress, ironbgp-loadtest results: published figures re-measured on `main` at `5c71cc0`, and a comparison with other open-source daemons)

The capacity and head-to-head figures were re-measured on `main` at
`5c71cc0`, after #713 and #714, with the same harnesses, receivers, settings
and placement as the 2026-12-11 run, on a quiet host. The report is
`ironbgp-stress/results/2026-12-22-remeasure.md`. Its rows (`R-main`, `A2`,
`M29-1r`, `M29-2r`) are appended to `capacity.csv`, and
`ironbgp-loadtest/HEADTOHEAD.md` has the new results, with the 2026-12-11 and
2026-12-02 ones kept in dated sections.

- With one receiver at 3M, steady RSS is unchanged (848 MiB IPv4, 1,089 MiB
  IPv6). Origination to End-of-RIB fell from 6.7 to 6.1 s (IPv4) and from 7.1
  to 6.4 s (IPv6). Both block-latency targets were met in every run.
- With two receivers, a 3M table reaches both in 4.1 s, against 6.3 s, using
  939 MiB. Part of this gain belongs to the quieter host: the unchanged GoBGP
  sent the same table about 15 % faster than on 2026-12-11.
- Taking routes in from 4 and 8 peers, `5c71cc0` uses 8–9 % less CPU than
  `c6866d0`, measured in one session. Most of the 23–24 % increase reported on
  2026-12-11 came from that day's busy host.
- The performance page opens with a comparison with BIRD 3.4.1, FRR 10.7.1
  and GoBGP 4.12.0, rendered from the report's "Compared with other
  open-source daemons" section. ironbgpd converges first at 1 and 4 peers and
  uses the least CPU at every peer count; GoBGP converges first at 8 peers,
  with 7 times the CPU; BIRD uses the least memory at every peer count. At 3M
  routes, ironbgpd sends the table to two receivers 4.7 times as fast as GoBGP.

---

## 2026-12-22 (ironbgpd, ironbgp-rib: received routes share attribute sets across UPDATEs and peers — part of #506)

Received routes with equal communities (and the other rarely set attributes: large and
extended communities, CLUSTER_LIST, AGGREGATOR, OTC, unknown attributes) now share one
allocation daemon-wide, as originated routes have since ADR-025, instead of one per
UPDATE. On a full table from 8 peers the memory study counted 958,378 such sets holding
224,350 distinct values: about 134 MiB, 16 bytes a route-peer, saved. Unused sets are
freed by the next sweep, or within two heartbeats once routes stop changing, and their
number is published as `ironbgpd_rib_shared_attribute_sets{kind}`. Nothing selected,
stored or sent changes: a differential test runs a daemon with and without the sharing
through random announcements, withdrawals, Graceful Restart, End-of-RIB and policy
re-runs and requires identical tables and UPDATEs. A new `invariants` cargo feature
(off by default) checks in a running daemon that every received route holds the shared
allocation. ADR-104.

---

## 2026-12-22 (docs: the pilot uses crash replay, under two conditions)

The pilot page now sets `forwarding_state_after_crash = "replay"`, an owner
decision of 2026-12-21; the default stays off. It names the two conditions,
both a go/no-go box: the router's stale-route timer is finite and a recovery
measured at peak fits inside it, and the controller orders its replay against
live changes.

---

## 2026-12-22 (ironbgpd: originated routes keep their next-hop watch and ordered set — part of #506)

The memory study's step 3 is not taken (ADR-106). Originated routes carry the caller's
next hop, often a helper address, which resolves through the kernel like a peer's, so
its resolution must stay tracked; a new test shows an originated route giving way to a
peer's when its helper stops resolving. The ordered originated-route sets back the
resumable `ListOriginatedRoutes` listing, which the Loc-RIB cannot serve in order. With
the `invariants` feature the daemon now checks each heartbeat that the sets match the
Loc-RIB's local-origin candidates.

---

## 2026-12-22 (ironbgpd: every send path keeps a peer's `advertisement_interval` — issue #180)

RFC 4271 §9.2.1.1: "Two UPDATE messages sent by a BGP speaker to a peer that advertise feasible
routes [...] MUST be separated by at least MinRouteAdvertisementIntervalTimer". Only route changes
through `propagate_to_all_peers` passed the MRAI gate. Toward a peer with an `advertisement_interval`,
these all went at once and were not recorded:

- a lost session's replacement;
- the Graceful Restart paths;
- the first change after a new session's table dump;
- a ROUTE-REFRESH or export re-evaluation walk, which sent a change the gate was holding.

Every path now decides through `MraiTracker::decide`: a visit's or replacement's announcement
starts the interval, and a change to a route the peer holds waits for it. A ROUTE-REFRESH re-sends
the route the peer holds, and the held change follows when the interval ends. Withdrawals still
bypass MRAI (ADR-091), including the Graceful Restart withdrawals of #703. With no interval, the
default, nothing changes. ADR-091 amended.

The interval also starts where the UPDATE is handed to the session, not at the decision (Codex
review): a decision that waited in a full queue past the interval, and changed again once sent,
went at once, two UPDATEs for the destination less than the interval apart. Two routes selected
before either goes are one UPDATE of the last. A ROUTE-REFRESH's re-send does not postpone a held
change, however often the peer asks (`refreshes_do_not_postpone_a_held_change`, control
`MraiResendRestartsInterval`). A
re-evaluation's or ROUTE-REFRESH's hold now wakes the event loop for its release, instead of waiting
for the next 1 s heartbeat.

New tests: `daemon::mrai_all_paths_tests`, covering each path in both families. Before the fix,
five of its cases failed. Its negative control is `MraiOnChangesOnly`.
`a_stale_withdrawal_is_not_held_by_mrai` has the control `MraiHoldsWithdrawals`. The stalled-queue
cases (31 s, and the 1 s control) and the model's `a_decision_sent_after_an_expiry_starts_the_interval`
have the control `MraiStampsAtDecision`; `a_reevaluation_late_in_the_interval_is_released_at_its_end`
runs through the event loop, with the control `MraiLoopNotWoken`.

---

## 2026-12-22 (ironbgp-lab: the judge models stale routes, and a reconciling controller after an outage — issue #703)

The FRR judge could not verify #719. Its churn model started every session
from nothing, so #719's withdrawals of prefixes the router still held stale
from the previous session were counted as duplicates (`judge.churn` failed on
5 IPv4 and 9 IPv6 at 500,000 routes). A session now starts with what the
router holds stale (RFC 4724 §4.2: retained, replaced by the updates
received, removed at the family's End-of-RIB, at an OPEN with F clear or past
the Restart Time; RFC 8538 §4.1: kept through a second end only with the "N"
bit). A withdrawal with no stale copy is still a duplicate.

`speaker-outage`'s controller only replays, so it never reached #719's code.
A new scenario, `outage-reconcile` (`--graceful-restart`, a large
`--restart-routes`), asks again for the removals decided during the outage
once the new session is up, and `judge.gr.reconciled.<f>` requires each on
the wire before End-of-RIB within `--withdraw-limit`. The replay-only
controller's removals are now marked in the ledger as never told to the
daemon (`op: untold`) and judged as ADR-103 documents: due at the next
session's End-of-RIB, within `--latency-limit` of that session's start, not
against the withdrawal limit. `rejudge` now finds every scenario, the
`restarts` included.

`judge.gr.replay_margin` fails a run whose replay takes more than half of
`replay_timeout`, before it is slow enough to lose the hold. A debug build of
the daemon did lose it at 500,000 routes per family, so a run with
`--restart-routes` now refuses an image that is not a release build, the
report records the profile (`speaker_profile`), and the `just` recipes build
release images.

Checked at 500,000 IPv4 and 500,000 IPv6 routes with a 60 s hold. With #719,
`restart`, `outage-reconcile` and `speaker-outage` pass; all 8 re-sent
removals went before End-of-RIB, the slowest in 9 ms. With #719's change
disabled, `outage-reconcile` fails in both families. `restart` still passes
there: End-of-RIB comes in about 6 s, inside its limit. So `outage-reconcile`
is the scenario that covers #719, not `restart`.

---

## 2026-12-22 (container image: run ironbgpd as a user other than root — part of issue #239)

The published image (`tools/ironbgp-e2e/Dockerfile.ironbgpd`, stage `ironbgpd`) set no `USER`, so the daemon ran as root with every capability the runtime grants. It now runs as `10179:10179` (`ironbgpd`), which owns `/etc/ironbgpd` (where state the daemon keeps beside a configuration file mounted on its own can be written) and `/var/lib/ironbgpd` (the working directory, for a volume).

The daemon needs two capabilities: `CAP_NET_BIND_SERVICE` to listen on 179 and `CAP_NET_ADMIN` to write kernel routes. TCP MD5, `IP_MINTTL` and reading routes need none. A process that is not root gets nothing from `--cap-add` (only its bounding set changes), so the binary carries both as file capabilities that are permitted but not effective (`setcap cap_net_admin,cap_net_bind_service=p`). The daemon makes them effective at startup, before the Tokio runtime starts a thread, through `ironbgp_sys::raise_capabilities` (capget/capset). Capabilities belong to each thread, which is why the runtime is now built in `main` instead of by `#[tokio::main]`. With the effective bit instead (`=ep`), capabilities(7) has execve fail with EPERM when the bounding set lacks one: the image could not start at all without `NET_ADMIN`, which `fib_install = false` does not need. The daemon logs at INFO which of the two it holds.

`tools/ironbgp-e2e/tests/image_user.rs` checks the image's configured user. It checks each thread's user and capabilities (effective = permitted = bounding ∩ the two, from capabilities(7)) with `--cap-add=NET_ADMIN`, with Docker's defaults and with `--cap-drop=ALL`. It checks that 179 binds with `CAP_NET_BIND_SERVICE` where `ip_unprivileged_port_start` is 1024 and fails without it, and that a route GoBGP announces is installed in the kernel by the unprivileged daemon. Negative controls each failed it: no `USER`, `=ep` instead of `=p` (`exec ... operation not permitted`), a daemon that never raises, and one that raises after the runtime's workers start. The other e2e harnesses run the daemon as root (`HARNESS_DAEMON_USER`), as before: they mount owner-only temporary configuration files at `/etc/ironbgpd.toml`. The lab topologies set `user: "0"` on the speaker for the same reason and because their scripts change its interfaces, and the lab judge keeps that user when it recreates the speaker. The deploy guide's Privileges section documents the capabilities, the directories and the limits (prctl(2) says `no-new-privileges` disables file capabilities, though a Docker 29.10 test kept them). Comments that said `TCP_MD5SIG` needs `CAP_NET_ADMIN` are corrected. The image's SBOM, signing, provenance, checksums, scanning and digest pinning remain open in #239.

---

## 2026-12-22 (ironbgp-loadtest: head-to-head outbound mode — part of #669)

`headtohead --mode outbound` (`just headtohead-outbound`) times how long
ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP each take to send N
originated routes to one BIRD receiver: session established and first UPDATE
to the last route at the receiver, End-of-RIB
where the sender sends it, plus load time, peak RSS and CPU. Routes are
`capacity`'s base set. ironbgpd, GoBGP and RustyBGP are loaded through their
gRPC APIs, ExaBGP through its process API, and BIRD, FRR and OpenBGPD through
generated static configuration; `HEADTOHEAD.md` states the difference. ExaBGP
5.0.15 joins `just headtohead-images`.

A send ends when the receiver holds every prefix sent, measured at the
receiver; End-of-RIB is recorded where a sender sends it, and does not decide
the run (GoBGP, at its defaults, sends none). A run fails, with its cause, if
the receiver's table is not exactly the prefixes sent (one missing fails it),
it holds more routes than were sent, its session drops, it does not get every
route in time, or the sender exits. Holo is left out of outbound for now. No
figures yet.

---

## 2026-12-22 (ironbgp-loadtest: head-to-head adds OpenBGPD, RustyBGP and Holo — part of #669)

`headtohead` now runs the inbound full-table workload against three more
open-source daemons, each pinned to its latest stable release: OpenBGPD 9.3
(portable, built from the release tarball), RustyBGP 0.2.0 (release binary,
queried with GoBGP's CLI) and Holo 0.9.0 (holod built from its tag, holo-cli
pinned to a commit of the same day). `just headtohead-images` builds them; the
Dockerfiles are in `tools/ironbgp-loadtest/headtohead/`. Each daemon's
configuration and every setting that differs from its defaults is explained in
`HEADTOHEAD.md`, including what Holo cannot be configured to match (it listens
on port 179 only, attempts a kernel installation for every best route, and its
by-key state lookups walk the Loc-RIB, so the harness gates them on its table
size).

Each simulated peer now prepends its own AS to every replayed AS_PATH, as a
real eBGP neighbour does (RFC 4271 §5.1.2), so every daemon runs with its
default first-AS check (RFC 4271 §6.3): FRR's `enforce-first-as` and
OpenBGPD's `enforce neighbor-as` are no longer turned off, and Holo, which
always makes the check, takes the table in. Paths are one AS longer, so
earlier results are not strictly comparable. The harness refuses to start if
a peer's route does not begin with that peer's AS.

A run now counts only if the daemon's table holds at least 99 % of the
distinct prefixes sent, so a daemon that discards the workload cannot read as
the fastest. A daemon process that exits during a run fails that run at once with the
crash as its cause, and a run that times out says how many sentinels the
daemon held; containers are kept until the harness removes them, so each run's
directory has the daemon's output in `daemon.log`. `--routes-per-peer N`
truncates every peer's table for a quick check that a daemon runs. The
configurations moved to `configs.rs` and the output parsers to `parse.rs`,
each with unit tests; the four daemons measured on 2026-12-11 keep exactly the
configurations they were measured with, which a test pins. No new figures: the
new daemons are measured later, on a quiet machine.

---

## 2026-12-22 (ironbgpd: until End-of-RIB, a prefix withdrawn before the new session announced it is withdrawn explicitly — issue #703)

After a lost session, a peer that keeps our routes for Graceful Restart holds them stale until
End-of-RIB (RFC 4724 §4.2). A withdrawal the controller asked for while the new session's first
table was being sent, of a prefix that session had not yet announced, sent nothing: the new
Adj-RIB-Out held nothing for it, so the router kept the stale route until End-of-RIB, after the
whole table (17 to 19 s at 625,000 routes in the FRR judge). Confirmed first in a test against
`main`: no UPDATE for the prefix, removed only by End-of-RIB as UPDATE 297 of 298.

Now, until a family's End-of-RIB, toward a peer that sent a Graceful Restart capability while
ours carries one, and whose OPEN from us may have set the Forwarding State bit, a change that leaves the table with no route for a prefix owes its withdrawal,
whether or not this session announced it, and whether or not this process ever knew it (a
controller withdrawing again what it removed while the daemon was down). It goes as any single
change does (ADR-082), behind the announcements that replace it (ADR-101), and an announcement
made meanwhile is sent instead. `WithdrawOriginatedRoute` still answers `OK` for an unknown
prefix. At most 262,144 such withdrawals are owed at once per session and family; past that,
`ironbgpd_bgp_stale_withdrawals_deferred_total{peer, afi}` counts each prefix once, a WARN
names the peer, family and limit once per window and again at End-of-RIB with the count, and
End-of-RIB removes them, as before, if it is sent; otherwise the peer's stale timer must (ADR-103).

New tests in `daemon::transient_coverage_tests` (both families; a receiver modelled on RFC 4724
§4.2 and RFC 4271 §9) and `ironbgp-rib`'s `a_stale_route_is_owed_its_withdrawal_until_announced_or_sent`.
Negative controls: `StaleWithdrawalSuppressed`, `RemovalsDoNotWait`, `StaleWithdrawalsUnbounded`,
`StaleWindowNeverCloses`, `StaleWindowIgnoresOurCapability` and, in `ironbgp-rib`,
`StaleShadowsRoute` and `StaleHeldPastWindow`.

---

## 2026-12-22 (ironbgp-rib, ironbgpd: Loc-RIB candidates name their peer by a 4-byte index — part of #506)

The Loc-RIB names each candidate route's peer by a 4-byte index instead of its 17-byte
address, and stores a prefix's single candidate without a list allocation of its own
(ADR-105): at 20,000 prefixes, 81.6 bytes a prefix with one candidate instead of 113.6,
and 26.2 bytes a route-peer with 8 peers instead of 42.2. An index is reused only once no
candidate names it. Best-path selection still breaks ties by the peer's BGP Identifier and
address. A reference model of the old structure is compared with the new by a property
test and a fuzz target. New gauge `ironbgpd_rib_peer_slots{afi, state}`, judged by the
soak; with the `invariants` feature the daemon audits the slots each heartbeat.

---

## 2026-12-22 (ironbgpd, ironbgp-client, ironbgp: AddPeer sets the maximum-prefix limits — issue #170)

A peer added with `AddPeer` had no maximum-prefix limit and no way to get one: the
handler wrote `max_prefixes_v4`, `max_prefixes_v6` and `max_prefixes_restart` as unset
whatever the caller wanted. This also hit config-file peers: the documented way to clear
a prefix-limit hold-down by removing and re-adding the peer left it unlimited until the
next daemon restart.

- **`AddPeer`** carries `optional uint32 max_prefixes_v4 = 10`, `max_prefixes_v6 = 11`
  and `max_prefixes_restart = 12`, with the config keys' meaning and checks: one prefix
  over a family's limit closes the session with Cease / Maximum Number of Prefixes
  Reached (RFC 4271 §6.7, RFC 4486 §4); the restart wait starts it again after that many
  seconds, and unset or `0` keeps it down until `StartPeer`. A limit of `0`, or a restart
  wait with no limit, is accepted with the config file's warning in the log. A restart
  wait over 65535 is refused with `INVALID_ARGUMENT` and nothing is added. Requests that
  omit the fields are unchanged: no limit. How the limit acts is unchanged.
- **Nothing comes from the config file.** `AddPeer` for an address the file names gives
  the peer the request's limits, or none, until the daemon restarts and reads the file.
  The documentation of `max_prefixes_restart`, the operator guide and the limits chapter
  say so.
- **Saved with the peer** in `dynamic_peers.toml` (keys the format already had), so a
  dynamic peer keeps its limits across a restart.
- **`GetFeatures`** lists `FEATURE_PEER_MAX_PREFIXES = 7`. `ironbgp-client` sends a
  request that sets any of the three only to a daemon that lists it, and otherwise
  returns `ClientError::Unsupported` with nothing sent, since an older daemon would add
  the peer with no limit. `AddPeerParams` has the three fields (a breaking change,
  within the unreleased 0.3.0). `ironbgp peer add` has `--max-prefixes-v4`,
  `--max-prefixes-v6` and `--max-prefixes-restart`.

Tests: the handler passes each limit through on its own and refuses a restart wait past
16 bits with nothing sent (`grpc::tests`); `daemon::addpeer_max_prefix_tests` goes from
the RPC through the real command processor and event loop: a peer at its IPv4 or IPv6
limit keeps its session, the next prefix sends the Cease, the restart wait is scheduled
from the request, the limits are saved, and a peer added without limits is not limited
by the same UPDATEs. Writing the limits as unset again (the code before the fix) fails
all but that control; swapping the families or adding a default limit fails them too.
`ironbgp-client`'s feature-negotiation tests cover each setting.

---

## 2026-12-21 (lab soak: read the router's table only once it is written)

The soak compared the router's table with the controller's list as soon as
FRR's `dump bgp routes-mrt` command returned. bgpd writes the dump later, from
an event of its own, so at a million routes the soak read a file that ended
early on a whole record and reported most routes missing while the router held
them all. The soak now waits until no process in the router's container holds
the file open, seen twice a second apart, within the same 300 s.

The address held blocked for the whole run is now unblocked right after the
final checkpoint, and the whole table is withdrawn only after that has settled.
Sent after the withdrawal of the whole table, which is no phase of its own,
the unblock waited behind it at the router and was still judged at rest: 8.6 s
at a million routes, against a 2 s limit.

---

## 2026-12-21 (ironbgpd: a stalled log reader costs one logged batch a second, not every batch)

With per-route logging on (DEBUG on the route-log target), each origination or
withdrawal batch waits up to 1 s for a log reader that has stopped, then drops
the rest of its lines. That decision was forgotten when the batch ended, so
every later batch waited another second for as long as the stall lasted. With
at most four batches in progress, the API then answered about four a second
and refused the rest. The queue now remembers the stall, and no line waits for
the reader again until it takes something (#709, ADR-094).

The lab soak's controller now sends a request again when it is refused with
`ABORTED`, as the API asks clients to, after waits of 50 ms doubling up to
1.6 s (3.15 s in all). Before, a refusal counted as a change that never
arrived. The report gives how many requests were refused and sent again; one
still refused after the last wait fails the run.

---

## 2026-12-21 (project process: link work to its issues)

A triage of the 126 open issues found 21 partly done and 28 that were ideas rather than defects, RFC violations or readiness gates. No PR had named the partly done ones, so their issues still read as untouched. `AGENTS.md` now says to search for an issue before starting, to name issues in every PR (`Closes #N`, `Part of #N` with a comment after merge, or `No issue:` and a reason), and to update the issues a change touches. A pull request template asks for the same.

---

## 2026-12-21 (ironbgpd tests: a peer on its own listener no longer takes a dead daemon's connection)

When a port the test harness chose is taken, `Site::start` stops that daemon,
discards the connections it made, and starts another. It could only do so for
peers made by `FakePeer::new`. `originate_response_bound.rs` and
`urgent_during_batch.rs` built `FakePeer` directly, on a listener at their own
address, so after a port collision they shook hands with the daemon that had
been stopped and failed with "Broken pipe". This turned CI red on `main` once.

`FakePeer`'s listener is now private, so every peer goes through
`FakePeer::new`. `port_retry.rs` has a test for a peer on its own listener with
a taken metrics port; it fails if `new` does not register the peer. Test code
only; the daemon is unchanged.

---

## 2026-12-20 (ironbgpd: originated routes are sent with NO_EXPORT, NO_ADVERTISE and NO_EXPORT_SUBCONFED — issue #695)

A route the controller originated with NO_EXPORT (65535:65281),
NO_ADVERTISE (65535:65282) or NO_EXPORT_SUBCONFED (65535:65283) was never
sent to an eBGP router (and, with NO_ADVERTISE, to no peer at all), and a
well-known community a peer's export policy added kept the route from that
peer. A remotely triggered blackhole tagged NO_EXPORT, so that the router
uses it and passes it no further, therefore never reached the router.
`finish_export` applied RFC 1997's check after export policy, to every route.

RFC 1997 defines each of the three for "All routes received carrying a
communities attribute containing this value", and its "Operation" section
lets a speaker append or modify communities when propagating a route. RFC
7999 §3.2 has the receiving network add NO_EXPORT or NO_ADVERTISE. Now:

- an originated route is sent with these communities intact, to every kind
  of peer; the receiving router applies them;
- a received route carrying one is still kept from the peers RFC 1997 names,
  judged on its Loc-RIB communities **before** export policy, so an export
  policy that removes the community no longer lets the route out (it did
  before);
- a community export policy adds travels with the route and does not
  suppress it.

The send path, its walks, the export readback (`GetExportStatus`) and the
`EXACT` origination check all decide through `finish_export`, so they agree.
An `EXACT` origination carrying NO_EXPORT toward an eBGP peer that rewrites
the next hop is now refused like any other, since the route would be sent.

Tests: `outbound_well_known_tests.rs` (every source, community, export
policy edit and peer type in both families, read off the encoded UPDATE,
against a table written from RFC 1997; the withdrawal or announcement when
eligibility changes), `well_known_communities_readback_agrees_with_the_wire`,
`an_exact_origination_with_no_export_is_judged_on_its_next_hop`, and the
readback model, which now expects originated NO_EXPORT routes to be sent.
Negative controls `OriginatedWellKnownSuppressed` and
`WellKnownJudgedAfterPolicy`. The RFC 8642 claim in the old test comment
and in `crates/ironbgpd/RFC.md` is corrected: RFC 8642 concerns which
communities a "set" directive removes, not when the check is made.

---

## 2026-12-20 (PR-6: one release-gate soak, `lab/soak`; the loadtest soak's inactive workflow removed)

`PRODUCTION_READINESS.md` PR-6 and `tools/ironbgp-loadtest/README.md` both
described a 24-hour release-gate soak, so which soak the gate meant was
unclear. PR-6 now names `lab/soak` (`just lab-soak`) as the release-gate
soak. `ironbgp-loadtest`'s `soak` (`just soak`) stays: it covers the
multi-peer exit criteria that `lab/soak` does not (malformed-peer isolation,
RPKI changes, a slow outbound peer, several peers), and its recorded failing
workloads (`fixtures/`, re-run with `--reproduce`) are what the learning labs
and `config_examples_tests` use.

- Removed `tools/ironbgp-loadtest/ci/` (`soak-workflow.not-active.yml`,
  `run-bounded.sh`, its README): a proposed workflow that never ran.
- The loadtest README and PR-6 no longer list #164 and #237 as outstanding:
  both issues are closed, and their hooks are required.

---

## 2026-12-20 (ironbgp-session: a received NOTIFICATION keeps an unregistered Hold Timer Expired or FSM Error subcode; NOTIFICATION codes and path attribute flags pinned to the IANA registries; the max-prefix latch and confederation RR stripping tested)

The NOTIFICATION codes and subcodes were tested only by round trips, and
decode mirrors encode, so a variant given the wrong number would still pass.
The rows the RFC tables marked "wire value untested" or "untested" now cite
tests. One defect the new tests found is fixed; nothing else in production
code changed.

- `ironbgp-session`: every NOTIFICATION variant is compared with a table
  typed in by hand from the IANA "BGP Error (Notification) Codes" registry and
  its subcode registries (RFC 4271 §4.5, RFC 4486, RFC 5492, RFC 6608,
  RFC 8538, RFC 9234, RFC 9384, RFC 9687): 36 (code, subcode) pairs, sent as
  exactly those octets and read back as the variant. Values with no variant
  (unassigned, deprecated or reserved subcodes, codes 7 and 9, unassigned
  codes) are kept in `Unknown` and re-encoded unchanged; Send Hold Timer
  Expired ignores its subcode, as RFC 9687 §6 says.
- Fixed: a received Hold Timer Expired with a non-zero subcode, or an FSM
  Error with a subcode RFC 6608 does not register (4 to 255), was read as
  subcode 0, against `NotificationError`'s promise to keep unlisted values,
  so the log's `error_subcode` and a re-encoding showed 0 instead of what the
  peer sent. Both are now `NotificationError::Unknown` with the peer's code
  and subcode (named "Hold Timer Expired/Unknown" and so on). Nothing reacts
  to them differently: the RFC 4486 §4 retry bound and Graceful Restart
  retention treat them as they treat subcode 0. Send Hold Timer Expired
  still ignores its subcode (RFC 9687 §6, "not used").
  `unassigned_hold_timer_and_fsm_subcodes_are_kept_as_received` failed before
  the fix (`left: (4, 0)`, `right: (4, 1)`);
  `an_unregistered_hold_timer_or_fsm_subcode_refuses_retry_as_subcode_0_does`
  and `received_hold_timer_expired_is_handled_alike_whatever_its_subcode`
  check that the reactions are unchanged.
- `ironbgp-session`: each of the 18 path attribute variants the encoder writes
  is checked as exact octets (Attribute Flags, Type Code, length, value)
  against the IANA "BGP Path Attributes" registry and the flags each RFC
  defines, and those octets are read back as the attribute.
- `ironbgpd`: RFC 4486 §4. An UPDATE-error reset, which otherwise reconnects,
  queued behind the over-limit UPDATE on both batch paths, with and without
  the RFC 8538 "N" bit, does not bring a latched session back.
- `ironbgpd`: ORIGINATOR_ID and CLUSTER_LIST are left out toward a
  `ConfedMember` peer for IPv4 and IPv6 routes, while LOCAL_PREF and MED are
  still sent (RFC 4456 §8, RFC 5065 §4 and §5.2). A peer is a
  route-reflector client only when configured as one (RFC 4456 §11), and
  the `CLUSTER_ID` defaults to the BGP Identifier (§7).

---

## 2026-12-20 (docs: RFC compliance tables cite only tests that exist — pilot-profile audit G3, G4)

The RFC compliance documents cited 84 names, in 111 places, that nothing in
the workspace defines: tests renamed or deleted since the row was written.
Most were in `crates/ironbgp-session/RFC.md`, which cited
`test_cease_subcodes_all_defined`, `test_attr_*_roundtrip` and a dozen
others that never existed under those names.

- Each row now cites the test that proves its clause, judged by what the
  test asserts. Where none does, the row says so: seven RFC 4486 Cease
  subcodes and all four RFC 6608 FSM Error subcodes round-trip, but no test
  checks the number each is sent as ("wire value untested"); the RFC 4486
  latch against another queued reset, the `is_rr_client` default and
  `cluster_id`, and ORIGINATOR_ID/CLUSTER_LIST stripping toward a
  confederation member are untested.
- RFC 4271 §9.2 (`crates/ironbgpd/RFC.md`): the row for absent mandatory
  attributes claimed a NOTIFICATION. RFC 7606 §3(d) requires
  treat-as-withdraw, which the daemon has done since 2026-07-16; the row now
  says so, with the RFC 7606 §5.2 session-reset exception, and cites the
  tests for both.
- Rows whose claim had gone stale were corrected: `TerminationReason` has no
  `Clean` variant; an unknown optional non-transitive attribute is dropped by
  the daemon, not discarded by the codec; "Out of Resources" is sent by the
  session for an unconsumed event backlog, and the stalled-peer reset these
  rows described was removed with #281; a sidecar entry with AS 0 refuses
  the sidecar rather than being skipped.
- `scripts/check-docs.py` (the CI Book job) now fails when one of these
  documents cites a test that no `fn` in the workspace defines. Deliberate
  exceptions (a fix's history, BIRD and kernel functions) are listed per
  document in the script; an entry for an `RFC.md` that is no longer cited
  fails too.

---

## 2026-12-20 (docs: RFC audit of the pilot profile)

`RFC_AUDIT.md` gains a clause-by-clause pass over every claimed RFC on the path the pilot
uses: an origination-only speaker with one eBGP session, IPv4 and IPv6 unicast, Graceful
Restart with `retain`, ROUTE-REFRESH and NOTIFICATIONs. It covers RFC 4271 §5, §5.1.2–§5.1.3,
§9.2 and §9.4, RFC 7606 §5–§7, RFC 5492, 6793, 2918, 7313, 4486, 9003, 8538, 4760, 8654,
1997, 7999, 6608 and RFC 4724 §2–§4, each RFC text and its errata read fresh. Four gaps: path
attributes are not sent in ascending type order (RFC 4271 §5 SHOULD); an originated IPv4 next
hop is checked only for 0.0.0.0, so multicast, broadcast, loopback and 240/4 are accepted
where IPv6 refuses their equivalents (RFC 4271 §6.3); `crates/ironbgpd/RFC.md` still marks
the pre-RFC 7606 missing-attribute NOTIFICATION as met; and both crates' `RFC.md` cite test
names that do not exist. Three items need investigation: over-long capability values are
accepted, NO_EXPORT stops originated and policy-tagged routes toward eBGP, and the carried-over
RFC 6793 flags question. Audit only; no code changed. The roadmap records the pass.

---

## 2026-12-20 (ironbgpd: after a panic with the log queue's lock held, the exit flush could lose the last lines)

ADR-098 says the log goes on after a panic, including one on a thread holding the log queue's lock;
the queue recovers the poisoned lock. But its waits used `Condvar::wait_timeout_while` and
`Condvar::wait_while`, which return at the first wake-up once the lock is poisoned, whatever the
condition says: each wait in their loop returns the poison as an error, and `?` ends the loop. So
from then on a flush (at `log_output::exit`, when `main` unwinds, and the panic hook's 100 ms wait)
ended as soon as the writing thread took the lines or wrote one chunk of them, and reported success.
The process then exited with the rest unwritten. The queue now waits with a loop of its own that
re-checks the condition after every wake-up, poisoned or not.

Found as a one-off CI failure of
`panic_hook::tests::where_the_log_cannot_take_it_the_line_is_on_standard_error` (the `locked`
scenario lost `the log goes on`). With every core kept busy it failed 21 times in 300 runs, and 0
in 300 with the fix. A 20 ms delay injected between taking a batch and writing it made
that test fail 8 times in 10; with the fix, 10 of 10 passed. Regression test:
`log_queue::tests::after_a_panic_with_the_lock_held_a_flush_still_waits_for_the_lines`, which fails
on the old wait. Nothing in the daemon is known to panic with that lock held today.

---

## 2026-12-20 (lab: one Grafana front end, the soak dashboard; `lab/observe` removed)

The block topology had two Grafana front ends: `lab/observe` (cEOS with
Prometheus, gnmic and a live probe exporter) and the soak dashboard
(`just lab-soak-dashboard RUN_DIR`), which already served observe's
dashboards. The soak dashboard is now the only one, and its files live with
the soak:

- the dashboards and their provisioning are now in `lab/soak/grafana/`,
  `FLOW-DIAGRAM.md` and its image in `lab/soak/`. The dashboard and
  datasource uids are `ironbgp-soak`, `ironbgp-soak-flow` and
  `ironbgp-soak-prometheus`. The panels fed only by observe's cEOS, its
  gnmic and its probe exporter (probe latency, the router's gNMI counts and
  agents, remote-write rate) are removed: no lab feeds them now;
- `procmon.py` and `burst.py`, which the soak, the xrd lab and the learning
  labs use, are in `lab/common/hosts/`; observe's speaker configuration
  (metrics and reflection on) is `lab/common/speaker/ironbgpd-metrics.toml`;
- `observe_dashboards.rs` is `soak_dashboards.rs`, on `lab/soak`; it now also
  checks that every link to a dashboard names a provisioned one;
- `burst.py` defaults to `lab/frr-block`'s speaker, not observe's;
- `scripts/check-docs.py` checks that the `lab-soak` recipes build ironbgpd
  release (TESTING.md lesson 14), instead of observe's README.

Removed: `lab/observe`'s topology, gnmic and Prometheus configuration, cEOS
configuration, source and sink scripts, `export.sh` and README.

---

## 2026-12-20 (ironbgp-lab: the judge checks every intermediate state on the wire for coverage gaps — #673, #607)

Every lab verdict judged end states, so the lab would have passed #673: a block replaced by
overlapping routes, make before break, lost its last covering route at the router for a moment
when ironbgpd sent the old route's withdrawal ahead of the new routes under a backlog.
`judge.wire.coverage.<family>` folds the session's UPDATEs in order and, after each withdrawal,
asks whether an address lost its last covering route although the controller's table covered it
since the route the router held was made: ADR-101's promise, derived from the ADR and
`management.proto`, not from the daemon. The table comes from the ledger alone, which now records
when each RPC was answered (`answered` entries; older ledgers are read by request order). The
new `replace` scenario replaces /24s and /48s by halves, 256 pieces, nested halves and quarters,
and by single calls, behind a large batch and then behind its withdrawal, and fails if no
replacement was made with its new routes still on their way.

---

## 2026-12-20 (ironbgpd: origination refuses IPv4 next hops that are not host addresses — issue #686)

RFC 4271 §6.3 requires the NEXT_HOP to be "a valid IP host address", and RFC 7606 §3(e) makes the
receiver treat-as-withdraw an UPDATE whose NEXT_HOP is not, which withdraws every route in it.
`OriginateRoute` and `OriginateRoutes` refused only `0.0.0.0` for an IPv4 prefix, and accepted
loopback, multicast, the limited broadcast and class E addresses. Where such a next hop was sent
unchanged (`originated_next_hop_v4 = "preserve"`, an EXACT origination, an iBGP peer), the router
dropped every block sharing its attributes, and nothing in ironbgpd showed it.

Both RPCs now refuse, with INVALID_ARGUMENT and a message naming the address and why, an IPv4 next
hop in 0.0.0.0/8 or 127.0.0.0/8 (RFC 1122 §3.2.1.3), 224.0.0.0/4 or 240.0.0.0/4 (RFC 1112 §4), or
255.255.255.255 (RFC 1122 §3.2.1.3 (c)). Private, shared, link-local and documentation addresses are
still accepted. Received UPDATEs are judged by the same function, so a received NEXT_HOP in
0.0.0.0/8 or 240.0.0.0/4 is now treat-as-withdraw too, as 0.0.0.0, loopback, multicast and the
limited broadcast already were.

Regression tests: `grpc::origination_tests::an_ipv4_next_hop_that_is_not_a_host_address_is_refused_by_both_rpcs`
(on the old code both RPCs accepted every class but `0.0.0.0`),
`ipv4_unicast_next_hops_are_originated_by_both_rpcs`, `originated_next_hop::tests::ipv4_*` and
`daemon::ingress::tests::invalid_v4_host_addresses_are_syntactic_errors`.

The same defect had a second source. On a session with no IPv4 local address (IPv4 unicast over an
IPv6 session), an IPv4 route that needed this speaker's address as next hop was sent `bgp_id`,
which RFC 6286 §2.1 lets be any non-zero value; the configuration example uses `127.0.0.2`. That
fallback is gone (ADR-076 amended): such a session is sent no IPv4 route that needs our address, as
for IPv6 without `local_ipv6`. A WARN at session up, the gauge
`ironbgpd_bgp_ipv4_next_hop_missing{peer}` and the export status `EXPORT_SUPPRESSION_NO_LOCAL_IPV4`
show it; a route the export policy refuses is still reported as refused by policy. Routes that keep their next hop (iBGP without `next_hop_self`, originated under
`preserve`) are still sent. Regression test:
`daemon::session_next_hop_tests::ipv4_over_an_ipv6_session_is_never_sent_the_bgp_identifier`; on the
old code the eBGP peer received next hop `127.0.0.2`.

---

## 2026-12-20 (ironbgp-lab judge: the restart cases of `lab/xrd-restart` become judge scenarios; the lab is removed)

`lab/xrd-restart` (#283) was a second restart harness, XRd only, beside the
judge's `--graceful-restart` scenarios. Its cases the judge lacked are now
judge scenarios that run on FRR, XRd and vJunos, with `--graceful-restart`
only (`--scenario restarts`; `all` leaves them out):

- `withdraw-stop`: SIGTERM with `shutdown_mode = "withdraw"`. The router must
  remove the routes at the stop: a Hard Reset (RFC 8538 §3.2), or a Cease
  without "N" (RFC 4724 §4; ADR-026).
- `retain-no-f`: `restart` without `forwarding_state_after_crash`. The router
  keeps the routes stale while the speaker is down, then removes them at the
  new OPEN, whose F bit must be 0 (RFC 4724 §4.1, §4.2).
- `slow-replay`: SIGKILL, then a replay paced past `replay_timeout`. The
  timeout starts the session with F = 0 (ADR-073's amendment), the late
  `CompleteReplay` answers `TIMED_OUT`, and End-of-RIB comes only after it
  (ADR-062).

The judge's model of the F bit now follows the scenario's configuration
(`checks::Gr::replay_f`), and a `withdraw` stop is a reset the router does
not retain (`Reset::SpeakerWithdraw`). New negative controls, in
`just lab-judge-controls --graceful-restart`: `gr-retain-stop` (fails
`judge.gr.retained`), `gr-unexpected-f` (fails `judge.gr.open`) and
`no-complete-replay` under `slow-replay` (fails `judge.gr.eor`). Each passed,
and each control failed only its named verdict, against FRR 10.7.1.

Large tables, which `lab/xrd-restart` ran: `--restart-routes N` sizes the
restart scenarios' table (up to 4,194,304 IPv4 routes), and
`--replay-timeout` sets the speaker's replay timeout. Before each stop the
scenarios now wait until ironbgpd reports the whole table sent
(`GetExportStatus`, every wanted prefix); at 500,000 routes `restart` used to SIGKILL the speaker
part way through its table. The time the judge spends reading the router
during an outage (a new `paused` ledger entry) is no longer counted against
the speaker. At FRR with 500,000 IPv4 and 125,000 IPv6 routes `retain-no-f`
passed, and `restart` failed only `judge.latency.wire.ipv4`: withdrawals
asked for during a new session's first table wait for End-of-RIB (#703).

Removed: `lab/xrd-restart` (`restart.py`, `test_restart.py`, its topology
and router configuration) and `cargo test -p ironbgp-lab --test xrd_restart`.
Its recorded XRd results stay reachable at commit `66dc78f3`, which the
documents that cite them now link to.

---

## 2026-12-20 (ironbgp-e2e: End-of-RIB, Graceful Restart and ROUTE-REFRESH tests check what the peer saw)

Eight end-to-end tests passed whether or not the promise they named was kept: most waited a few
seconds and checked that the session was still Established. They now read GoBGP's own record of the
session, with the expected value taken from the RFC.

- `eor_on_empty_rib_does_not_cause_session_reset`, `eor_after_full_table_dump_does_not_cause_session_reset`:
  GoBGP received End-of-RIB for both families and exactly the expected
  number of UPDATEs, and the session was not reset (RFC 4724 §4).
- `gr_r_bit_set_in_open_when_restarting`, `gr_r_bit_not_set_in_open_when_not_restarting`: the exact
  Restart Flags GoBGP received, R and N (RFC 4724 §3, §4.2; RFC 8538 §2).
- `no_gr_gobgp_drops_our_routes_when_the_session_is_lost` (was
  `no_gr_gobgp_withdraws_routes_immediately_on_session_loss`): ironbgpd's capability names no family,
  and after a SIGKILL GoBGP drops our routes (RFC 4724 §4.2).
- `gr_phase2_clean_disconnect_flushes_routes_immediately`, `gr_phase2_rfc8538_hard_reset_bypasses_gr_window`:
  the peer advertises a 120 s Restart Time, the routes still go within 15 s, and the session ended
  with the Cease subcode under test (RFC 4724 §4; RFC 8538 §3.2).
- `soft_reset_triggers_readvertisement_and_session_survives`: GoBGP received the ROUTE-REFRESH and
  sent UPDATEs for it, in the same session (RFC 2918 §4).

---

## 2026-12-20 (ironbgp-e2e: a block and an unblock are checked at the receiving peer)

Two end-to-end tests now check what the peer receives, not only what ironbgpd holds.

- `{frr,bird}_{v4,v6}_exact_preservation_and_own_address` also originate a host route with an
  exact next hop and a community, as a controller sends a block, and check that FRR and BIRD store
  exactly that next hop and that community, and that routes originated without one arrive without
  one (RFC 1997: "All routes with this attribute belong to the communities listed in the
  attribute").
- `batch_withdraw_removes_specified_prefixes` unblocks a batch of IPv4 and IPv6 host routes and
  checks that GoBGP loses exactly those, and keeps the others (RFC 4271 §9.2, RFC 4760 §4). Routes
  originated afterwards arrive first, so a missing or extra withdrawal is not merely late.

---

## 2026-12-20 (ironbgpd: tests that a prefix that waited is offered once, not twice in one UPDATE — issue #700)

From #674 until #694 (#286), a pending prefix could be offered twice in one
window and packed twice into one UPDATE. The lane that puts a prefix ahead of
the other later changes (ADR-082) dropped its items lazily, matching them to
their entry by `seq`. A withdrawal that waits (ADR-101) left its item there,
stale (`set_aside`). When the withdrawal was no longer owed, `offer_again`
added a second item with the same `seq`, and the first turned live again. It
was reached by a single change followed by a withdrawal that waits behind a
policy walk and is re-announced, or by a prefix that waits and is offered
again twice. #694's lane, keyed by a ticket and emptied of the entry's item
in `set_aside`, holds at most one item per entry and so already prevents it.
This entry adds the tests.

Both copies were decided from the same Adj-RIB-Out in the same hold, so they
were the same announcement or the same withdrawal, never one of each. The
wire carried the prefix twice in one UPDATE's NLRI or Withdrawn Routes, or
once in each of two consecutive UPDATEs. That is well formed: RFC 7606 §5.3
lists what makes the field incorrect, and a repeat is not among them. A
receiver applies it twice to the same effect (RFC 4271 §3.1). What the peer
held at the end, and the Adj-RIB-Out's record of what was sent, were right.

Tests:
`outbound_queue::tests::a_prefix_that_waited_is_offered_once` (both
families, both ways in); the outbound model's shrunk case as a fixed
sequence, `issue_700_a_prefix_is_not_pushed_twice_in_one_batch`; and a
property test of the set's contract against a plain model,
`a_window_offers_each_prefix_that_does_not_wait_once`. Each failed on the
lane before #694, and each has a negative control (`Mutant::LaneItemTwice`,
a second lane item in `offer_again`). The property test is the one that
finds this class: about 3% of its cases fail with the defect, while the
outbound model found it in none of 260,000 cases (CI's one hit was a rare
draw).

---

## 2026-12-20 (ironbgpd: no pause under the state lock when a large pending set drains — issue #286)

Each session's pending sets (`DirtySet`, the prefixes it still owes its peer) had three costs that
were cheap on average but not per call, all under the state lock and outside the hold budget
(ADR-022, ADR-068):

- The order lists kept a stale record for each prefix sent or set aside out of order, and the next
  mark or removal rebuilt a list from all of its records once stale ones outnumbered live ones two
  to one. Draining 50,000 prefixes newest first, one removal looked at 50,001 records; at a full
  table, millions.
- When a set emptied, its entries table, sized to the most that was ever pending, was freed in
  place.
- Reading the age of the set dropped the batch times before the oldest pending prefix one at a time:
  50,000 in one call once a prefix pending since the first batch went.

A set now keeps exactly one record for each pending prefix: the mark order in a B-tree of blocks of
16 consecutive sequence numbers, each with a bitmap of those present (`SeqOrder`), and the prefixes
put ahead in a B-tree by their turn. Every mark, move and removal acts on that record alone, a
block is freed as soon as it empties, and the age of the set is the first record of two lists. The
batch times are cut at a binary search. The entries table of an emptied set goes to the pump, which
drops it off the lock with `retire_off_lock`, as #674 does for waiting withdrawals; `WatchRoutes`
subscriptions do the same.

The price is a little constant work on the common path. Rough numbers from a shared machine (release
test build, best of three runs): a 500,000-route load to two peers 1,532–1,570 → 1,575–1,611 ns a
route (about +2.5%), an initial walk to one peer 633–639 → 655–667 ns a route (about +3.5%). A plain
B-tree of records, tried first, cost +2–8%. A quiet-machine measurement is still to be made.

The waiting withdrawals' table (#674) and these now choose to free off the lock by their number of
segments: `capacity()` of a table emptied by removals counts only the room its deleted slots left
(34,894 for a table that held 50,000), so it could pass a large table as small.

Tests: `daemon::outbound_queue::tests::a_pending_set_drains_at_the_same_cost_however_many_are_pending`
(at most 4 units of work a call with 50,000 pending; 50,005 on the old code),
`an_emptied_set_keeps_its_storage_for_the_pump`, and
`transient_coverage_tests::what_a_large_pending_set_took_is_freed_off_the_lock`. Negative controls
`Mutant::PendingRebuiltOnDrain` and `Mutant::PendingDroppedInPlace` make them fail.

---

## 2026-12-19 (ironbgp-rib: `UnsentIndex`, which unsent announcements a withdrawal has to wait for — issue #673)

New, and not used by the daemon yet. It keeps one peer's unsent announcements
by prefix and by the time they have been waiting since, and answers which of
them overlap a prefix and are as old as a given time. ADR-101's rules need that
so that a withdrawal does not overtake the routes that replace it. A
path-compressed trie with the earliest time of each subtree: every operation
costs at most one way down, whatever is pending.

Checked against a plain map over random sequences in both families, with
negative controls. A benchmark, `unsent_index`, measures what it adds; no
figures yet.

---

## 2026-12-19 (docs: production-readiness statuses that had fallen behind their issues)

`PRODUCTION_READINESS.md` described finished work as open. Each status was checked against its
issue and evidence:

- **PR-7:** the gate before a pilot uses `forwarding_state_after_crash = "replay"` has passed, at a
  virtual router (XRd vRouter) only (#569, #586). Keeping originated routes at the router across a
  restart is described as opt-in (#282).
- **PR-6:** #281 is closed, and supervision and readiness (#235) are implemented.
- **PR-1, PR-3, PR-11** and one interoperability note: #421, #233, #101 and #361 are closed.

No gate was closed. `CONTRIBUTING.md` no longer counts the end-to-end tests, and two broken in-page
links in `crates/ironbgpd/README.md` work again.

---

## 2026-12-19 (docs: `TODO.md` and `plans/` are gone; open work is in GitHub issues)

`TODO.md` had 3,096 lines, most of them about finished work. Every entry was
checked against the code and the issues before it was removed. What was still
open and had no issue is now #666 (whole-table work in one state-lock hold,
gate PR-1), #667 (metrics), #668 (management API) and #669 (test tooling);
other entries were already in an issue, or are done, obsolete or dropped. The
removed text is in the git history before this change.

- Also removed: the old plans in `plans/` and two unused images.
- `AGENTS.md`: an idea that should outlive its PR goes into the umbrella issue
  of its area.
- References to `TODO.md` in documents and code comments name the issue, or are
  gone. Where documents said whole-table lock holds stay open in #107 (closed),
  they name #666.
- The `RFC.md` files no longer cite an RFC 4724 §3 "SHOULD" to suppress the
  Graceful Restart capability when the peer's Restart Time is 0. The RFC has no
  such clause.

---

## 2026-12-19 (ironbgpd: replacing a block by overlapping routes leaves no gap at the peer — issue #673)

A controller that replaced a /24 by its halves, and withdrew the /24 only after
the halves were accepted, could still have the peer told of the withdrawal
first. Until the halves followed, the peer had no route for addresses that
every table the controller asked for covered. It took a backlog, an initial
table transfer or a Graceful Restart to see it; the final table was always
right, so no test noticed.

Now a withdrawal goes after the overlapping routes that took over before it was
made, and brings them forward with it; so does End-of-RIB, for what a peer
would drop on reading it (RFC 4724 §4.2), and the withdrawal of a route that
has grown too large for an UPDATE. A route that replaces one still unsent
counts from when that one was made. Routes made after the withdrawal never
delay it, and a withdrawal that overlaps nothing unsent goes as before
(ADR-082). The exact promise, and what it leaves out, is in ADR-101 and in the
API documentation; the headroom it needs at a router with a maximum-prefix
limit is in `PERSISTENCE.md`.

Also fixed: a peer that asked for a ROUTE-REFRESH while a route's withdrawal was
pending was not sent the route again if it came back unchanged before that went
(RFC 2918 §4).

The system model now checks after every UPDATE, over random sequences, that no
address is left uncovered (#607), and each part of the rules has a mutant that
a test catches.

---

## 2026-12-19 (ironbgpd: `advertisement_interval` no longer delays a route to a peer that holds none — issue #673)

Only with `advertisement_interval` set (no peer has one by default). After a
peer was sent a route, the next announcement of the prefix within the interval
is held back. A withdrawal is meant to end that, but four paths withdrew a
route without doing so: the loss of the session it came from, stale routes
pruned after a Graceful Restart, the re-evaluation after export policy or VRPs
changed, and a route too large for an UPDATE. The prefix then stayed
unannounced until the interval ended, up to 600 s.

RFC 4271 §9.2.1.1 separates "two UPDATE messages sent". The gate now holds
back only a change to a route in the peer's Adj-RIB-Out, so no path can leave
an interval behind. A change held behind a route that proves too large is
released at once.

Tests cover each path in both families, and each has a control that fails with
the old behaviour (`Mutant::MraiTrustsStamp`,
`Mutant::MraiHoldOutlivesWithheld`).

---

## 2026-12-19 (docs: one testing document)

`TESTING_LESSONS.md` is now the Lessons section of `TESTING.md`: every lesson is kept as a
rule, the case it came from and a check, with its number unchanged and a table that says
which ones to read for a given test. The rest of `TESTING.md` no longer lists single tests
and invariants, which the test files state themselves, or commands the handbook has.

---

## 2026-12-19 (docs: one pilot page instead of a runbook and a profile)

`PILOT_RUNBOOK.md` and `ROUTE_ORIGINATION_PROFILE.md` are now one handbook page,
`docs/src/deploy/pilot.md`: the questions to answer about a deployment, the failure
policy, go/no-go, rollout, rollback and the accepted limits. It links to the operator's
guide and the Graceful Restart page instead of repeating them. `PILOT_RUNBOOK.md` stays
as a pointer.

The rollback steps are corrected. They relied on `shutdown_mode = "withdraw"`, but the
pilot runs with `"retain"` and the setting is read only at startup, so a stop would have
left the blocks at the router. The steps now call `RemovePeer` first (ADR-024).

---

## 2026-12-19 (ironbgpd: `ListCandidates` takes an IPv6 prefix)

`ListCandidates`, and so `ironbgp route candidates`, refused every IPv6 prefix with
`INVALID_ARGUMENT` ("not valid CIDR notation"): the handler parsed IPv4 only, while
`GetBestRoute` took both families. It now answers from the IPv6 Loc-RIB too. Nothing changes on
the wire: the request and the response already carried prefixes as text.

Tests, for both families: every peer's route is returned and not only the best, host bits name the
same destination (RFC 4271 §4.3, RFC 4760 §5), an absent prefix is an empty list, and a malformed
prefix is refused and named. Every other call in `grpc.rs` that takes a prefix, and the CLI
commands, already took both families.

---

## 2026-12-19 (ironbgp-lab: the router's maximum-prefix limit, and ironbgpd's own below it — issue #287)

`ironbgp-lab judge --scenario limits` crosses the router's maximum-prefix limit
at FRR, Cisco XRd and Juniper vJunos-router, in each action the router has:
log, end the session, end it for a time, drop or hide the excess. It judges what
happens to the blocks in place, what ironbgpd does and reports, what brings the
blocks back, and which routes the limit counts. `limit-own` shows
`max_originated_routes_v4`/`_v6` (ADR-093) refusing what would cross it, with
every block kept. Verdicts `judge.limit.router`, `.recovery`, `.visible`,
`.counts` and `.own`; negative controls in `judge-controls --scenario limits`.

The operator guide now says what to set on both sides, and the troubleshooting
page what the router's teardown looks like.

---

## 2026-12-19 (`just demo`: ironbgp blocking traffic on a real router, in one command)

`just demo` starts `lab/frr-block` (ironbgpd, an FRR router and two hosts),
blocks one address, shows the router drop its traffic, withdraws the block and
shows the traffic return. It checks each of those claims and exits non-zero if
one is false, then leaves the lab running with a few commands to try.
`just demo-down` removes it. Both are `scripts/demo.sh`; CI's End-to-end job
runs it, and once more with a router that refuses the route, which must fail.

- **The container image now also holds the `ironbgp` client**, so the demo and
  the labs need no Rust toolchain: `docker exec <container> ironbgp ...`.
- `lab/frr-block` and `lab/ceos-block` use the published image unless
  `IRONBGP_LAB_SPEAKER_IMAGE` names another.
- Every `just` recipe failed on a machine without `cargo-fuzz`, because just
  evaluates the Justfile's variables for each recipe. They no longer fail.
- Lab 1 and the containerlab tutorial start from `just demo` instead of
  building an image and a client by hand.

---

## 2026-12-19 (ironbgpd: the log names the reason a Hard Reset carries)

With Graceful Restart on, a peer may send the Cease that ends a session inside a
Hard Reset (RFC 8538 §3.1). The log then said only `Cease/Hard Reset`, so an
operator whose router had reached its maximum-prefix limit, and dropped every
route, was not told why. The route-limit lab runs (#287) found it at FRR and
Juniper vJunos-router.

`NOTIFICATION received` and `session down` now name both:
`Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)`. A new field,
`prefix_limit`, gives the address family and limit if the peer stated them (RFC
4486 §4). `error_code` and `error_subcode` are still those on the wire. A Hard
Reset that carries nothing readable is logged as `(no reason given)`.

`ironbgp-session` gains `NotificationMessage::encapsulated`, `names` and
`prefix_limit`.

---

## 2026-12-19 (ironbgpd: `check` warns about Graceful Restart settings that lose routes)

Some configurations were accepted without a word although the router would drop
every originated route. `ironbgpd check` and every start now warn, with what
will happen and the setting to change. Nothing that was accepted is refused, and
no default changes:

- `shutdown_mode = "withdraw"` (the default) with `graceful_restart_time > 0`
  and `fib_install = false`: every planned stop drops the routes.
- No Forwarding State setting with `graceful_restart_time > 0`, on a speaker
  that only originates: they go when the session returns.
- `graceful_restart_time = 0` on a speaker that only originates: they go at any
  stop, crash or session loss.
- `idle_hold_time` + `connect_retry_time` of a peer not under the Restart Time
  (the default 120 s against 120 s): after one failed dial the next is too late.
  `AddPeer` logs this one too.
- `replay_timeout` so long that one failed dial after it is too late.

"Only originates" means `fib_install = false`, no peer with an `import_default`
of `accept` (in effect), and at least one with an `export_default` of `accept`.

The WARN at session up for a peer without Graceful Restart now fires only when
the peer sent no capability. It also fired for a Restart Time of 0, which is
wrong: RFC 4724 §3 calls that value "irrelevant" for a sender that lists no
family, which still keeps our routes. The new text is `peer sent no Graceful
Restart capability (RFC 4724): it will drop our routes as soon as the session is
lost`; **change any alert that matches the old one** (`peer does not support RFC
4724 GracefulRestart`).

The error for a missing `restart_marker` points to the set-up page,
`docs/src/deploy/graceful-restart.md`.

---

## 2026-12-19 (e2e: a block's community and next hop, and a replaced route, are checked at the peer)

Two end-to-end tests checked less than their names say. Both now read what GoBGP decoded, for
IPv4 and IPv6, and compare the whole path:

- `originated_route_with_blackhole_community_propagates` looked for the BLACKHOLE community
  (RFC 7999 §5) only in ironbgpd's own Loc-RIB. A block that reaches the router without it is
  not enforced. It now requires that community and no other at the peer, with our address as the
  next hop (RFC 4271 §5.1.3).
- `re_originate_same_prefix_replaces_route` did not check that the replacement reached the peer.
  It now requires exactly one path there, with the new attributes and none of the old
  (RFC 4271 §3.1, §9).

`gobgp_paths` and `wait_for_only_gobgp_path` in the harness read GoBGP's RIB; `originated_med.rs`
uses the same reader. No daemon change: both tests pass against the code as it was.

---

## 2026-12-18 (ironbgp-lab: the soak's records and verdicts — issue #286)

The judging half of a soak of up to 24 hours: what a run records, and ten
verdicts taken from those records alone by limits written before the run
(`ironbgp-lab soak-judge --dir`). The router's table is compared with the
controller's list from the router's own MRT dump, request-to-router latency
is read from the session capture in bounded memory, memory growth is judged
between similar phases with warm-up set apart and a slow trend projected, and
a missing, torn or gapped record fails.

The table reader, the stream framer (held equal to the route judge's by a
differential test), the percentiles and the growth calculation are
unit-tested against values derived by hand. Each verdict is shown to fail on
a recorded run with one thing changed.

---

## 2026-12-18 (ironbgp-lab: the origination soak — issue #286)

`just lab-soak` runs one ironbgpd with one FRR router through repeating
cycles of a full load, steady changes, bursts and quiet, for minutes or for a
day, and ends in one report (`lab/soak/README.md`). `just lab-soak-controls`
injects thirteen faults, each of which must fail the verdict that watches for
it. `just lab-soak-dashboard` shows a running soak in the observe lab's
Grafana; no verdict reads it.

No 15-minute, 1-hour or 24-hour run has been made yet.

---

## 2026-12-18 (ironbgpd: a panic is one ERROR line with its location and backtrace — issue #650, ADR-098)

A panic was reported by Rust's default hook: several lines on standard error,
with no time or level, and a backtrace only with `RUST_BACKTRACE`. Under systemd
each line was its own journal entry.

ironbgpd now logs `ironbgpd panicked` at ERROR on the target `ironbgpd::panic`,
with `panic_message`, `thread`, `location` and `backtrace`, all on one line of at
most 16 KiB, whatever `RUST_LOG` says. In a session's task it names the peer. If
the log cannot take the line, it goes to standard error. One location is logged
at most ten times a minute. The new `ironbgpd_panics_total` counts every panic.
What a panic does to the process is unchanged, and `check` and `sidecar` keep
the default report.

A panic on the thread that writes the log no longer ends the log: the lines it
was writing are counted and reported as lost, and it carries on.

Out of memory, a stack overflow and SIGKILL leave no such line.

Tests: `panic_hook_tests.rs` (child processes that panic in each of these
places), `log_queue_tests.rs`, and the existing session-task and handler panics.

---

## 2026-12-18 (ironbgpd, ironbgp-client: the limits on originated routes through the API — issue #656, ADR-099)

A controller could learn the limit on originated routes (ADR-093) only from a
metric on another port or from the text of a refusal, and only once it was
refused.

- **`OriginationService.GetOriginationLimits`** returns, for each family, the
  limit (absent if none is set), the routes originated now and the places held
  by requests in progress, with the `daemon_instance_id`. The numbers are of one
  instant. It takes no state lock, so it is answered while batches run and at
  the limit. `FEATURE_ORIGINATION_LIMITS` in `GetFeatures` announces it.
- **A refusal carries the numbers.** The `RESOURCE_EXHAUSTED` of
  `OriginateRoute` and `OriginateRoutes` has the status detail
  `OriginationLimitExceeded`, for each family whose limit would be passed. Its
  code and text are unchanged.
- **`ironbgp-client`:** `origination_limits()`, a new required method of
  `DaemonClient`, and `ClientError::origination_limit_exceeded()`.
- **`ironbgp route limits`** shows the limits.
- The client crate's copy of `management.proto` had fallen behind in its
  comments. It is the same again, and a test now keeps it so.

---

## 2026-12-18 (ironbgpd: a limit on originated routes, per family — issue #621, ADR-093)

Nothing limited how many routes the management API could originate, so a table
that kept growing met the receiving router's maximum-prefix limit or the
host's memory, and either removed every originated route at once (gate PR-13).

- **`[daemon] max_originated_routes_v4` / `max_originated_routes_v6`.** An
  `OriginateRoute` or `OriginateRoutes` call that would take a family past its
  limit is refused whole with `RESOURCE_EXHAUSTED`, naming the limit and the
  count, before anything is written to the originated-route store or applied.
  Replacing a route that is already originated adds nothing to the count, and
  withdrawals are always accepted. The limit holds while batches are applied
  in pieces with other changes between them: a request claims its places when
  it is checked.
- **Unset means no limit, as before.** `ironbgpd check` and a start now warn
  about it, so a configuration that had no warnings can have one.
- **`/readyz`** reports `originated_routes_near_limit` (degraded, still ready)
  from `originated_routes_warn_percent` (default 90) of a limit.
- **Metrics:** `ironbgpd_originated_route_limit{afi}` and
  `ironbgpd_originated_routes_refused_total{afi}`.
- The limit is read at start only. Lowered below the table, it refuses part of
  the controller's next replay.

Tested with property tests against a model (a map of prefixes and two limits),
with requests made between the holds of a batch, with four negative controls,
and against the binary with a peer.

---

## 2026-12-18 (ironbgpd: a MED on an originated route is sent to eBGP peers — issue #530)

**This changes what is sent to peers.** If you already set `med` on
`OriginateRoute` or `OriginateRoutes` (or `ironbgp route originate --med`),
your eBGP peers start receiving it after the upgrade, and it can change which
link they choose into your AS. To keep sending none, stop setting `med`.
Nothing changes if you don't set it.

Until now the daemon accepted `med` and removed it toward every eBGP peer
without saying so. RFC 4271 §5.1.4 bars only a MED "received from a neighboring
AS" from being "propagated to other neighboring ASes". A MED set on a route
originated here is not one of those, so it is now sent, 0 included (0 and no MED
are different on the wire). A change to nothing but the MED is sent too.

Routes that share an UPDATE must have the same attributes, so originated routes
with different MEDs now go to an eBGP peer in separate UPDATEs. A controller
that gives every route its own MED sends one UPDATE a route.
A large backlog of such routes costs the daemon more to send than a backlog that
shares attributes, as it already did for iBGP peers.

A MED on a learned route is still never sent to an eBGP peer. That includes a
route learned over iBGP or from a confederation member, since that router may
have received the MED from another AS, and a MED that policy sets on a learned
route. iBGP and confederation peers are sent every MED, as before.

The removal now happens before the route is stored in the Adj-RIB-Out, not when
the UPDATE is built. So when only a learned route's MED changes, an eBGP peer is
no longer sent an UPDATE identical to the last one (RFC 4271 §9.2).

The lab judge and the soak harness now expect the originated MED at the router.
The judge's `--med-to-ebgp` option is gone: what it asked for is the behaviour.

Tests: `outbound::med_egress_tests` (bytes sent, every source by every kind of
peer, both families, with a property test and two negative controls),
`daemon::originated_med_tests` (from the RPC to each peer's UPDATEs), and the
e2e test `originated_med.rs` (the MED as GoBGP holds it).

---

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

---

## 2026-12-18 (ironbgp-session: malformed UPDATEs are counted, and a peer can no longer flood the log with them — issue #596)

Every malformed path attribute (RFC 7606) wrote a WARN line, and nothing counted them, so a
peer, or a table with many AS_SET routes, decided how much was logged.

- **New metric:** `ironbgp_session_malformed_attributes_total{peer, type_code, action}` counts
  every error. Types the daemon does not know share `type_code="other"`.
- **Bounded lines:** the first five errors in any hour from each peer are logged in full, the
  rest in one summary every ten minutes. At most 11 lines an hour, and a reconnect does not
  renew them (ADR-097). DEBUG has every error.
- **The line says more:** it has the prefixes and the message (the first 512 octets; DEBUG has
  it whole), as RFC 7606 §6 asks.

**If you parse this line:** `policy` is now `action`, with the metric's values; `peer` no
longer has a port; and the target is `ironbgp_session::transport::malformed_log`.

In the crate's API, `MalformedUpdate` has a new field `wire`, and `BgpMessage::MalformedUpdate`
holds it boxed. How a malformed UPDATE is handled has not changed.

---

## 2026-12-18 (ironbgpd: a log nobody reads no longer stops the daemon — issue #623, ADR-094)

Every log line was written to standard output by the thread that logged it.
When the reader stopped (a stuck journald, a full pipe), each such thread
blocked: once every async worker had, KEEPALIVEs stopped and peers dropped their
sessions. The heartbeat also logged the originated-route summary while holding
the state lock, so one blocked line could hold up every change.

Lines now go into a queue in memory, written out by one thread. At its bound
(4 MiB; INFO and below may use half, WARN three quarters, ERROR all) a line is
dropped, counted in the new `ironbgpd_log_lines_dropped_total{reason}` and
reported in the log once the reader is back. `ironbgpd_log_queue_bytes` shows
how much waits. The per-route lines of a batch wait for a reader that is slow
but reading, as before. A stop, a failed start and a panic in `main` wait up to
2 s for the last lines to be read. SIGKILL or an abort can now lose lines that
had been logged and not yet written.

The summary, and the other lines that could simply be moved, are logged with
the state lock released. `ironbgpd check` and `sidecar` still write directly;
an answer that cannot be printed is now exit status 1 with the reason, not a
panic.

Tests: `tests/stalled_log_reader.rs` (the real binary on a pipe that is
stalled, slow or closed), `log_queue_tests.rs` (the queue's contract), and a
probe that checks lines are logged with the state lock released.

---

## 2026-12-18 (ironbgp-session: a failed connection is logged with its cause and the next attempt — issue #636)

A connection to a peer that failed before the session was Established logged nothing: a
refused or unanswered dial, a peer that accepted and closed, a failed write. The session
could then stay down for 120 s with no reason in the log.

- `connection to the peer failed`, INFO on `ironbgpd::session`, so it is on by default. It has
  the `cause` (the operating system's error, or that the peer closed the connection), the
  `fsm_state`, `next_attempt` (the time left on the timer that is armed) and `failures`.
- Repeats are bounded (ADR-095): INFO for the first failure, each change of cause and an
  hourly reminder, at most five lines an hour for each peer besides the first; DEBUG for the
  rest.
- A read error before Established is this line and no longer a WARN per attempt.
- Stops, connections closed with a NOTIFICATION, collisions and the end of an Established
  session are not reported as failed connections.

No timer or protocol behaviour changes. Tests check each kind of failure, the bound on a
paused clock and against a model, and the daemon's own default filter.

---

## 2026-12-18 (docs: how ironbgp is tested under load — issue #286)

A new page, [How we test ironbgp under load](docs/src/performance/load-tests.md),
describes the soak, ceiling and burst tests and the limits they are judged by.
It is published before any of them has been run, so that the limits can't be
chosen to fit the results. Docs only.

---

## 2026-12-18 (ironbgp-stress: `limits`, a ceiling test with a receiver of its own — issue #286)

`limits climb` takes the originated table through 2.9M, 4M, 6M, 8M and 10M
routes, and further on request, until something gives, and says whether that was
ironbgpd, the receiver, the client or the machine. Each step loads, replaces,
withdraws, loses the session and reloads, and runs into
`max_originated_routes_*`, with urgent blocks timed throughout. `limits exhaust`
takes the limit away, caps the daemon's memory, and reports what happens when it
runs out. Neither has been run at full size yet.

Verdicts rest on the client's record of its requests and on a small BGP receiver
written from the RFCs, which shares no code with ironbgpd. `limits controls`
breaks what the checks look for and confirms that the right one fails.
`capacity` now shares its workload and host-reading code with `limits`; what it
does is unchanged.

---

## 2026-12-18 (ironbgp-stress: `limits bursts`, changes faster than the receiver takes them — issue #286)

`limits bursts` makes bursts of 1k to 1M additions and withdrawals of the same
routes, with no pause, on a table of 2.9M, from one connection and from four.
Meanwhile the receiver reads normally, slowly, or not at all (for less than the
Hold Time, for more, or for more than the Send Hold Time of RFC 9687), or is
still taking the full table. It passes if the receiver ends with the last state
the client asked for, the sessions end only when an RFC says they must, memory
comes back, urgent blocks keep their limit, and the client heard of every
refusal. Where connections race for the same routes, every end that some order
of the requests allows is accepted and nothing else. It has not been run at full
size yet.

---

## 2026-12-18 (ironbgp-lab: the route-by-route judge at Juniper vJunos-router — issue #287)

`ironbgp-lab judge --router vjunos --router-image <tag>` (`lab/vjunos-judge`)
runs the FRR judge's scenarios, ledger, session capture and verdicts against
Juniper vJunos-router. The router is read in Junos's own JSON over SSH: the
routing table, the routes as received before the import policy, and the
forwarding table. A reply that does not hold as many routes as Junos's own
header counts fails the run.

Two more verdicts per family: `judge.installed` (the forwarding table discards
exactly the accepted routes) and `judge.forwarding` (pings through the router:
blocked addresses do not answer, unblocked ones do). New negative controls:
`keep:N` leaves routes nobody wants at the router, and `short-read:1|2` cuts
the router's reply or takes one route out of it. The README records how Junos
behaves as a Graceful Restart helper.

The vJunos image is the user's own and is never committed or used in CI.

---

## 2026-12-18 (ironbgp-e2e: FRR is healthy only once it keeps connections — issue #253)

FRR-based end-to-end tests sometimes failed their first try with "did not reach
Established within 30 s" and passed on nextest's retry. FRR's `bgpd` refuses
its configured neighbors for a second or more *after* it has read its
configuration: it accepts the TCP connection and closes it at once. The image's
health check (`show bgp summary`) passed before that hold ended, and even with
no BGP instance. ironbgpd's first dial then landed in the hold, and its next was
due only after the 120 s ConnectRetryTime (RFC 4271 §8.2.2 OpenSent, §10).

The image is now healthy once at least one neighbor is configured and none is in
Idle, which `bgpd` leaves when the hold ends. Every FRR harness waits on this
check. `frr_is_not_healthy_while_it_still_refuses_its_neighbors` stretches the
hold to 12 s and fails against the old check. No timeout changed, and no daemon
code.

---

## 2026-12-18 (ironbgpd, ironbgp-client: a controller notices a restart by its next write or its watch stream — issue #644, ADR-100)

A gRPC channel reconnects by itself. After a daemon restart a controller's next
write could succeed on the new process, while every route it had originated
before was gone.

- **`expect_daemon_instance_id`**, optional, on `OriginateRoute`,
  `OriginateRoutes`, `WithdrawOriginatedRoute` and `WithdrawOriginatedRoutes`.
  Another process refuses the request whole with `FAILED_PRECONDITION` and the
  status detail `WrongDaemonInstance`, which carries its own ID. Set but empty,
  or set on an entry of a batch, is `INVALID_ARGUMENT`. Left out, nothing
  changes. `FEATURE_EXPECT_DAEMON_INSTANCE` announces it.
- **`CompleteReplay`** carries the same detail when it is for another process.
- **`WatchRoutes` and `WatchPeers`** name the process on their first event
  (`daemon_instance_id`), also with no routes or no peers.
- **`ironbgp-client`:** `expect_daemon_instance()`, a new required method of
  `DaemonClient`; `ClientError::wrong_daemon_instance()`; a first event
  `Instance` on both streams. It also sends HTTP/2 PINGs while a call is open,
  so a stream from a host that died ends within 50 seconds.
- **`ironbgp watch`** prints the ID on standard error.

---

## 2026-12-18 (docs: one page to set up Graceful Restart)

With the defaults a router drops every originated route when `ironbgpd` stops
or crashes, and what to set to prevent that was spread over seven documents,
none of which named a router's setting. `docs/src/deploy/graceful-restart.md`
is now the one place for it: what to set on `ironbgpd` and on Junos, IOS-XR
and FRR, the time budget, how to verify and rehearse it, and symptoms. The
operator's guide, the configuration page, the `ironbgpd` README,
`PERSISTENCE.md`, the pilot runbook and the origination profile link to it
instead of repeating it.

Corrected: the operator's guide's example said the router keeps our routes
"while this daemon restarts" but set `shutdown_mode = "withdraw"`, which makes
it drop them; it now sets `"retain"` and `forwarding_state_after_crash =
"replay"`. Statements that FRR and vendor routers had never been run, that the
store's #501 was open, and that a changed route can wait 45 s (#512) were out
of date. The new page's example is in the test that loads every documented
configuration.

---

## 2026-12-18 (ironbgp-session: reconnect damping counts failed recovery attempts, not discarded duplicates — issue #611)

When both speakers dial each other, one of the two connections is closed (RFC 4271 §6.8). If
the peer closed it first, the session counted that as a failure and doubled its next wait,
although it carried on over the other connection. If the other then failed too, it counted
again: the waits before the next dials grew 2 s, 8 s, 32 s instead of 1 s, 2 s, 4 s. After a
router reboot, when both sides dial at once, that delayed the return of the routes.

A duplicate that is discarded while the other connection carries on no longer counts, and an
attempt in which both fail counts once (ADR-023). Failures before it still do. Waits still
double to `max_idle_hold_time`, and no default changes.

Tests check the time of every dial on a paused clock, for nine ways a collision can end and
six races that close both connections, and a property test runs random sequences of them.

---

## 2026-12-18 (ironbgpd tests: a daemon that is ending is not killed — coverage job)

The coverage job failed with every test passed: `llvm-profdata` refused one
process's profile ("file header is corrupt"). An instrumented process writes its
profile as it exits, and a SIGKILL during that write cuts the file short.

When a BGP port is taken on both families, the daemon reports its management API
listening, then gives up and exits. The test harness could see the first, read
"cannot bind" and kill the daemon while it was exiting. `common::Daemon` now
leaves a daemon that has said it is ending to finish, for at most 20 s, before it
kills it. Test: `a_daemon_that_is_ending_by_itself_is_left_to_finish`. No change
to the daemon.

---

## 2026-12-18 (container image: the health check finds the default management API port — issue #516)

The published image exposed and health-checked management API port 51200, while
ironbgpd's `grpc_port` defaults to 50051. A container with neither `grpc_port` nor
`health_port` in its configuration was reported unhealthy for as long as it ran.

**If you run the published image:**

- **The default configuration is now healthy**, and the image exposes 50051. The daemon's
  default did not change.
- **`grpc_port = 51200` keeps working**, in the configuration, in published ports and in the
  health check. Only `docker run -P`, which publishes what the image exposes, now
  publishes 50051 instead: name the port with `-p`.
- **Any other `grpc_port` without a health listener** was always unhealthy, and still is
  until the new variable `IRONBGP_GRPC_PORT` names it. The check's output says so.
  `health_port = 9180` makes the port irrelevant to the check and is what we recommend.
- **Not ready is no longer unhealthy by default.** With `health_port = 9180` the check asked
  `/readyz`, so missing RPKI data or a busy event loop made the container unhealthy. Docker
  and Compose only mark such a container, but Docker Swarm and some other tools replace or
  restart it, which drops every session. The check now asks `/livez`, is healthy once startup
  is complete, and prints `healthy, but not ready: <reasons>` (see `docker inspect`).
- **To keep the old verdict, set `IRONBGP_HEALTHCHECK=ready`.** Do that if you alert on the
  container's health for readiness, or if Compose's `condition: service_healthy` should wait
  for a ready daemon. Degraded but ready is healthy, as before. It needs `health_port`.
- **Listening is no longer enough.** Without a health listener the check needs an answer
  from the management API (its HTTP/2 SETTINGS, or a TLS alert with mutual TLS), so a
  frozen daemon is now unhealthy.

The check is a script in the image, `ironbgpd-healthcheck`. It runs inside the container:
the management API still listens on loopback by default, and nothing needs to be published.
The Compose example and the e2e Compose file use 50051 and `health_port = 9180`.

Tests: `ironbgp-e2e/tests/health.rs`.

---

## 2026-12-18 (CI: only main saves caches)

Every pull request saved its own copy of the Cargo and image caches, about 3 GB,
and the repository was over GitHub's 10 GB limit, past which caches are evicted.
Only runs on `main` save now; pull requests still restore from `main`. A pull
request that changes a dependency or an image's early layers rebuilds them on
each push. No change to what CI checks.

---

## 2026-12-18 (ironbgp-stress: BIRD's "Since" jitter is not a replaced session — issue #608, first half)

`capacity` compared a receiver's "Since" readings as exact strings. BIRD 3
works that wall time out again at each `show protocols` from two separately
updated clocks, so one session can read `.270`, `.269`, `.270`, and the harness
failed a good run as "session dropped or replaced" (2026-12-12, IPv4 3M). All
six comparisons now treat times of day at most 5 ms apart as one session,
across midnight too; anything else must be equal. A replaced session can be
missed only if the old one was last read within 5 ms of its start; one seen in
two readings, which start 200 ms apart, is not missed. Tests drive every
comparison with the recorded readings and with a session a second newer.
Reporting a session lost during a measurement, from the capture, is still open
in #608.

---

## 2026-12-18 (ironbgp-stress: the capacity harness reports a lost session as an outage — issue #608)

The `capacity` harness learned of a receiver's session only from a reading every
200 ms. In a run of 2026-12-15 a session was up for 18 ms and then down for
seconds; no reading saw it, and 16 changes that waited for the next session were
reported as block latency, 18.6 s at worst.

It now reads every session's start, end and cause from BIRD's own log. A session
that ends while the harness did nothing to end it fails the run, with its phase
and cause, and the changes that were under way meanwhile are classed `outage`
instead of being counted as latency. The other half of #608, the jitter of
BIRD's "Since", was fixed earlier the same day. Tests read a recorded BIRD log; the
hidden `--change-reset` is the end-to-end negative control.

---

## 2026-12-18 (ironbgp-session: a write that fails on an adopted collision candidate ends the attempt — issue #643)

When a session carried on over a second connection from its peer (RFC 4271 §6.8, RFC 4724 §5)
and our OPEN or KEEPALIVE could not be written on it, the connection was dropped but the state
machine was not told. The session stayed in OpenConfirm with no connection until the hold time
ran out. With a hold time of 0 it stayed there for good, and refused the peer's own attempts
to connect, until an operator restarted it.

The failure now takes the session to Idle (RFC 4271 §8.2.2 OpenConfirm, Event 18), and it
dials again after `idle_hold_time`, as after any other failure there. `connection to the peer
failed` gives that as the next attempt, where it said `not scheduled`.

A write error in an Established session is now logged at WARN with the operating system's
error, as a read error was. `session down reason="unclean"` alone did not say why.

Tests drive a failed OPEN and a failed KEEPALIVE on an adopted connection, each with a hold
time of 90 s and of 0, on a paused clock.

---

## 2026-12-17 (ironbgp-session: tests for the cargo-mutants survivors — issue #617)

`cargo mutants -p ironbgp-session` left 149 mutants that no test caught, and 11
timeouts. 74 of the missed ones are in code that no test build compiles: the
`lab-mutants` feature (`lab_mutant.rs` and three `#[cfg]` blocks), the Kani-only
`update_proofs.rs`, and the non-Linux `restore_default`. 44 are equivalent or
change only a log line, a capacity hint, a tuning size or an unreachable
branch; the pull request lists each with its reason. The other 31 changed what
the session decides, and now have tests whose expected values come from the
RFC clause or the documented contract they cite:

- the hold and keepalive timers on the KEEPALIVE that establishes the session
  and with a zero Hold Time (RFC 4271 §8.2.2, §4.4), and the send hold
  fallback when the configured value equals the negotiated Hold Time
  (RFC 9687 §4.4, §6);
- OPEN and KEEPALIVE staying at 4,096 octets under Extended Message
  (RFC 8654 §4), and the IPv6 NLRI length (RFC 4760 §5);
- a malformed LOCAL_PREF judged by the neighbor type the codec and the socket
  reader are given (RFC 7606 §7.5), and treat-as-withdraw beside an
  unimplemented family not read as End-of-RIB (RFC 7606 §3(j), RFC 4724 §2);
- a new connection to an Established session without Graceful Restart closed
  at once (RFC 4271 §6.8, RFC 4724 §5), a late dial while a candidate is
  staged, and an AutomaticStop outside Established leaving a staged candidate;
- a failed KEEPALIVE write ending the session at once (Event 18), the retry
  bound counting again after a start (RFC 4486 §4), and no ROUTE-REFRESH sent
  before Established (RFC 6608 §4);
- the abort's zero linger (RFC 9293 §3.10.5), the write side's ROUTE-REFRESH
  deduplication and message tracking, and the close drains' expiry count that
  the stop relies on (ADR-075).

No test showed the code deciding wrongly. The 11 timeouts are loops that a
mutant stops from advancing; the tests catch them by timing out. Re-run, the
31 are caught and the 118 left are the 74 uncompiled and the 44 equivalent.

---

## 2026-12-17 (ironbgp-rib tests: the crate's cargo-mutants survivors — issue #617)

`cargo mutants -p ironbgp-rib` at ef41d30a left 85 mutants that no crate test
caught, and 4 that timed out. The 4 timeouts already failed crate tests before
they hung. Against the tests of `ironbgpd` and `ironbgp-session` as well, 23
more were caught. 30 are equivalent or harmless (debug text, diagnostics,
memory hysteresis, fast paths, code reached only with a hand-made control on).
The other 33 now have tests in the crate, whose expected values come from the
types' documented contracts and the RFCs:

- `GrowingTable`: a split while the directory is two bits deeper than the
  segment renames exactly that segment's slots (the module invariant, checked
  directly), which uniform hashes never reach at test sizes; churn at a steady
  size rebuilds a mostly deleted segment in place and never splits it; the
  growth and split counters; `insert`, `clear` and `values`.
- `RareAttrsInterner`: the documented sweep policy on both sides of 1,024
  entries and of the operation count, and a large release giving back table
  space.
- `AdjRibOut`: `contains`, and `AS_PATH` sharing between routes whose
  attribute sets differ.
- `LocRib::best_win_counts_consistent`: negative controls for the audit that
  other tests rely on.
- `CanonicalNlri`'s order, `Staleness::is_stale`, `EffectiveRouterId::is_known`,
  `next_hop_required`, the shared empty `AS_PATH`, and clearing empty large and
  extended community lists without copying.

No test showed the code wrong. Test-only change.

---

## 2026-12-17 (cargo-mutants: exclusions for the triaged survivors; AS 0 repeated in one segment — issue #617)

`.cargo/mutants.toml` now excludes every mutant the full runs on
`ironbgp-rib` (29), `ironbgp-session` (111) and the lab judge's verdict files
(88) triaged as one no test can or should catch, each with its reason:
equivalent, harmless (message text, detail counts, tuning sizes), or in code no
test build compiles (`lab_mutant.rs`, the Kani-only `update_proofs.rs`, the
`lab-mutants` `#[cfg]` blocks, the non-Linux `restore_default`). Nothing else
is excluded: `cargo mutants --list` over the workspace differs from the previous
configuration by exactly those 228 mutants. With it, the crates' own tests leave
no unexplained survivor; `ironbgp-rib`'s 15 remaining ones are caught by
`ironbgpd`'s tests and stay listed.

The verification run found one more survivor in `ironbgp-session`: with `|`
changed to `^` in the AS 0 scan, AS 0 twice in one segment cancelled out and
the UPDATE was accepted. RFC 7607 §2 makes AS 0 in `AS_PATH` or `AS4_PATH`
malformed however often it appears. New tests cover AS 0 twice and four times
in an `AS_SEQUENCE` (treat-as-withdraw), in an `AS_SET` or `AS_CONFED_SET` (AS 0
recorded beside the set), and in `AS4_PATH` (attribute discard), with three
times as a control; all three fail with the mutant. The existing property test
reached the case only by chance. Test and tooling change; no behaviour changes.

The mutation-checks docs give the state per crate and how to add an exclusion.

One `ironbgp-rib` survivor first triaged as harmless is not: `now_unix_secs`
stamps `received_at`, which best-path step 9 compares to prefer the older eBGP
route. It is not excluded; a new test checks that a route built without a time
of receipt carries the current Unix time.

The same holds for one judge survivor: `runs`, which groups prefixes for
`split_update`, with `+` changed to `*` lets a one-octet prefix (0.0.0.0/0) and
a two-octet one share a piece that has room for two octets, so the piece is
4,097 octets (RFC 4271 §4.1 caps a message at 4,096). It is not excluded; a
new test splits exactly that case and checks each piece's length.

And for the listener: when a socket is replaced after a TCP MD5 key change,
`take_queued` drains the old socket's queue, which is discarded as soon as the
drain ends. Mutants that ended the drain on a transient accept error
(`ECONNABORTED`, `EINTR`) would have dropped the connections still queued. The
decision is now a small function, `QueuedAccept::after_error` (same behaviour),
with a test for each class of error; the five exclusions are gone. The
drain's bound, `MAX_QUEUED`, is no tuning size either: it must cover a full
queue (the backlog plus one, by the kernel's full-queue check), and a test now
pins it.

---

## 2026-12-17 (dependencies: ipnetx 0.3.2)

`ipnetx` goes from 0.3.1 to 0.3.2, whose `IpSetBuilder` merges its buffer as
it grows, so a builder fed many overlapping or repeated entries no longer
holds every one until `build()`. ironbgp builds `IpSet`s only for policy
prefix-list conditions (`ironbgp-policy`), from configuration, so no change in
memory use at route scale is expected: the RIB, Adj-RIB-Out and origination
paths do not use `IpSet`. Both lockfiles change only the ipnetx entry.

---

## 2026-12-17 (PRODUCTION_READINESS: new blocking gate PR-13, a limit on originated routes — issue #621)

`PRODUCTION_READINESS.md` gains PR-13 among the blocking gates, and
`PILOT_RUNBOOK.md` lists it in the pilot's gate table. Nothing limits the
number of originated routes today, so a block list that grows past the
receiving router's maximum-prefix or the host's memory loses every route at
once. The gate requires a configured limit that refuses a change whole,
before anything is applied, while always accepting withdrawals. Until it
lands, the runbook's interim mitigation is a router maximum-prefix well above
the expected peak, an alert on `ironbgpd_bgp_originated_routes`, and a cap in
the controller.

---

## 2026-12-17 (ironbgpd tests: the #523 batch-hold trace stamps the journal's hand-over — CI run 50120954549)

`with_a_store_a_single_change_waits_for_at_most_one_batch_hold` failed once in
CI coverage. It reported "a single change waited for 2 batch holds" while the
daemon's own count was 0. The daemon was right.

The test stamped a single change's journal grant when the change's thread next
ran after the hand-over. Since ADR-088, an originate batch applies its
state-lock holds without the journal, so holds made while that thread was
preempted were counted as waits. The hand-over is now stamped by the releasing
`Journal`, under the journal (test-only `Drop`). This is a test-only change.

Under CPU starvation with slow chunk writes, the old stamp failed 33 of 60 runs
and the new one passed 60 of 60. `Mutant::BatchHoldsJournal` (the pre-#523
behaviour) still fails the check. TESTING_LESSONS entry 25.

---

## 2026-12-16 (ironbgp-types, tooling: cargo-mutants configuration and the first crate's survivors — issue #617)

`cargo mutants -p ironbgp-types` left 51 mutants that no test caught. 33 were
in `kani_proofs.rs`, which only Kani compiles. Two are equivalent mutants: a
`|` that is a `^` on operands with no common bit (`Community::from_parts`), and
the length switch between the two dedup strategies in `LargeCommunities`, which
give the same result. The other 16 had no test in the crate. Eight of them
were caught by other crates' tests; the other eight (the `AS4_PATH`
reconstruction count and join, both `is_empty`s, `clear`, the allocation check
and `SpeakerAsn`'s `Display`) survived every test in the workspace. All 16 now
have tests in the crate whose expected values come from the RFCs, not from the
code:

- `AsPath::reconstruct_with_as4_path`: counting down across a whole segment
  and joining the prepended AS numbers to the `AS4_PATH` sequence (RFC 6793
  §4.2.3, RFC 4271 §5.1.2 and §9.1.2.2).
- `AsPathSegment::is_set`, `AsPath::contains_as_set`, and `is_empty` for a path
  of zero-length segments (RFC 4271 §4.3, RFC 5065 §3).
- `Community::is_no_export_subconfed` and `is_blackhole` against the RFC 1997
  and RFC 7999 §5 values and their neighbours.
- `LargeCommunities::clear`, iteration by reference, and keeping the
  allocation when there is no repeat to drop.
- `Display` for `SpeakerAsn` and `ReservedAsZero`.

No test showed the code wrong. The new `.cargo/mutants.toml` runs the tests
with nextest, excludes `kani_proofs.rs` and the harness crates (`ironbgp-e2e`,
`ironbgp-stress`, `ironbgp-mrt`, `ironbgp-loadtest`, `ironbgp-fuzz`), and lists
the two equivalent mutants with their reasons. With it, the crate has no
survivors. The mutation-checks docs describe how to run the tool and triage
its results.

---

## 2026-12-16 (ironbgp-lab judge: a session's end is no longer counted as a delivered withdrawal; timer and continuity verdicts — issue #606)

`judge.latency.<f>` let a session's end stand in for a withdrawal the
speaker never sent, and counted it in `withdrawals_delivered_by_reset`. That
shows the route left the router, not that ironbgpd sent anything: with a
Hold Time of 30 s and a withdrawal limit of 1 s, a withdrawal asked 0.5 s
before the end the judge inferred from the speaker's silence, and never
sent, passed every verdict. The verdict is split into two classes that are
never mixed:

- `judge.latency.wire.<f>`: each request carried out by an UPDATE from the
  speaker, captured on the wire, within its limit; p50, p99 and max come
  from those UPDATEs only, and are the capture's times, not when the router
  processed them.
- `judge.latency.session_end.<f>`: each withdrawal satisfied only because
  its session ended (or, with Graceful Restart, by the next End-of-RIB or
  OPEN). It counts only in a scenario that ends sessions on purpose
  (`flap`, `restart`, `speaker-outage`, `partition-long`,
  `router-restart`), at an end the capture or the protocol bounds, and only
  once the router's table, read on a later session, shows the route absent
  while the withdrawal is still in force. A time decided by the Hold Time
  is reported as inferred.

A new `judge.timers` judges the speaker's KeepaliveTimer from the capture
(RFC 4271 §4.4: never silent for the Hold Time outside link cuts) and its
own Hold Timer where the router was silent for the Hold Time on a working
link (§6.5); no current scenario does that, and an expiry inside a link cut
cannot be judged, so the detail labels the speaker's Hold Timer unproven.
`judge.sessions` also fails a last session the router must have dropped
because it heard nothing from the speaker for the Hold Time, though the
capture shows no close. A session's end that took nothing (a prefix not
announced on it) is no longer an event. Every other verdict name is
unchanged. New tests: #606's counterexample (which every verdict of the old
judge passed), the issue's four negative controls, a model-based grid of
the rule, and continuity without a close; eight mutants of the judge are
each caught.

---

## 2026-12-16 (ironbgp-lab judge: a flushing OPEN that dates a session's end, and tests for the survivors of cargo-mutants — issue #617)

cargo-mutants on the judge's verdict files (`checks`, `wire`, `recovery`,
`model`, `corrected`, `rib`) left 210 mutants that no test caught. Each was
triaged: a gap in what a verdict decides, a gap in the decoder's handling of
malformed input, or equivalent or harmless (message text, a detail count,
an example limit, or an equality between two independently measured times).
The first two kinds now have tests, each deriving its expected outcome from
the verdict's meaning in `lab/frr-judge/README.md` or from the RFC clause
(RFC 4271 §4.1, §4.4, §6.5; RFC 4724 §2, §4.2; RFC 2545 §3; RFC 2918 §4;
RFC 1997; RFC 8654), never from what the code returns. Among them: the
router's own UPDATEs, End-of-RIB markers, ROUTE-REFRESH requests and
refused connections are never credited to the speaker; a zero Hold Time
runs no Hold Timer; the speaker's Hold Timer allows a crossing each way and
no more; the first of End-of-RIB and a flushing OPEN removes a stale route;
a new session sends the state in force, not the history; `split_update`'s
pieces are whole UPDATEs of at most 4,096 octets that say the same (a
seeded property test), with exact fits and cut attribute headers; and
February dates parse. `judge()` now uses `first_opens` instead of a second
copy of it. Fixed, found by this triage: when no close was captured, the old
session's end is dated by the next session's start, and that start can be
the speaker's OPEN itself. If that OPEN had the Forwarding State bit clear,
the judge did not credit it with removing the stale routes, though RFC 4724
§4.2 has them removed "immediately" then. It credited a later End-of-RIB
instead, or nothing. The error failed safe: a false failure, or a later time
with the wrong `by`, never a false pass. That OPEN now counts. An End-of-RIB
must still come strictly after the end, so one the old session sent at the
instant of its close is not credited.

---

## 2026-12-16 (ironbgp-lab judge: host loss, judged at the receiving router, with the recovery timeline — issue #283)

The restart scenarios killed ironbgpd's process. Its kernel then closes the
connection, so the router learns of the restart at once, and the restart
marker lived in the container's own filesystem. A lost host closes nothing
and takes its filesystem with it. The new `host-loss` scenario takes the
host away: the speaker's side of the link is silenced, its container is
destroyed for the hold time plus 15 s, and a new container comes up in the
same network namespace, now held by a node of its own (`netns`), with the
same state directory, now a directory of the run on the lab's host
(`speaker-state/`). The router detects the loss by its Hold Timer. The
controller reconciles the new instance from its own desired set.

- `judge.host_loss`: the loss was silent (no BGP message, FIN or RST from
  the speaker while it was down; afterwards only a RST on an old
  connection) and the container was replaced. The capture's FIN and RST
  pass now records the sender (`wire::speaker_closes`).
- `judge.recovery`: the recovery timeline at the receiver (#283): loss
  detected, routes retained or flushed, path and peer back, ironbgpd
  started, the next dial, Established, the desired table installed at the
  router, each interval labelled by its cause. It fails only when a
  milestone is missing or out of order: no maximum is set yet.
- Controls, in the Graceful Restart sweep: `host-loss-fresh-state` (a new,
  empty state directory: the new instance cannot tell it restarted, R = 0
  where RFC 4724 §4.1 requires R = 1; fails `judge.gr.open`) and
  `host-loss-noisy` (destroyed without silencing first; fails
  `judge.host_loss`).

Unit tests with hand-made timelines cover each verdict, with seven code
mutants of the new logic, each caught.

---

## 2026-12-16 (ironbgp-lab judge: a refused peer corrected, judged at the receiving router — issues #164, #283)

#164 made the per-peer session retry after a refused OPEN (ADR-023's
`IdleHoldTimer`), with a regression test inside the daemon. The new
`corrected-peer` scenario shows it from the router: the router's OPEN claims
the wrong AS (`local-as 64511`), so ironbgpd refuses it (RFC 4271 §6.2, Bad
Peer AS); the router is corrected, and ironbgpd is neither restarted nor
reconfigured. The router is passive, so only ironbgpd's own retry can bring
the session back. `judge.corrected_peer.refused` requires refused retries
while the router is wrong; `judge.corrected_peer.recovered` requires a session after the correction within a 180 s window
(three times ADR-023's longest hold), and exactly the desired table at the
router; its detail records the retry's pace and the time to recovery.

Control `no-retry`: a new `lab-mutants` mutant, `stop-restarts:K`
(`crates/ironbgp-session/src/lab_mutant.rs`), once a session has been
Established, arms the next K automatic restarts and no later one; with K = 3 they are
all refused while the router is wrong, the corrected router is never
dialled again, and `.recovered` fails. The verdict has unit tests with five code
mutants, each caught.

---

## Developer setup: cargo-llvm-cov, cargo-mutants and containerlab listed

- CONTRIBUTING's optional tools now list `cargo-llvm-cov` (the coverage commands and CI's coverage job), `cargo-mutants` (mutation checks, #617) and containerlab (the lab recipes), with how to install each.

---

## Quiet-window measurements, 2026-12-15

- Published the 2026-12-15 quiet-window measurements on `main` at `3f4d347`. With the originated-route store on, a 2.9M-route load now takes 5.9 s, and a single change during it reaches the peer in 15 ms at p99. One-receiver capacity at 3M: End-of-RIB in 6.1 s (IPv4) and 6.3 s (IPv6). PRODUCTION_READINESS PR-1's store re-measurement is done; running it on the target disk remains.

---

## Pilot: planned restarts keep blocks, and recovery gaps are an accepted risk

- PILOT_RUNBOOK now recommends `shutdown_mode = "retain"` for the pilot, so a planned restart no longer lifts every block, and says how to stop blocking on purpose: `RemovePeer` first, since `shutdown_mode` is read only at startup. Its example configuration uses `"retain"`.
- PILOT_RUNBOOK and PRODUCTION_READINESS record the owner's acceptance that blocks can lapse while a single-peer session recovers. Each drill records the recovery timeline by cause, and a bounded retry policy is built only if a drill shows retries caused or lengthened a lapse.

---

## Contributor setup on Linux

- `CONTRIBUTING.md` now gives Linux (Debian/Ubuntu) install commands beside the macOS ones, a copy-paste Linux setup block, and the optional tools for the fuzz, Kani, docs and MRT recipes.

---

## 2026-12-15 (ironbgp-lab judge: messages tshark's reassembly loses)

The judge now checks that the BGP messages tshark decoded account for every
payload octet captured on each side of the session. tshark 4.6 can lose a
message whose first octets end a segment it marked "window full", leaving
only an empty "Continuation". This happened in a large load run,
where it failed `harness.capture`. Where octets are unaccounted for,
the runner frames that side's messages from the captured segments by their
own lengths, and has tshark decode those in each frame it read short. New
hidden command `ironbgp-lab decode-capture --dir <run>/captures` repeats
the decoding offline.

---

## 2026-12-15 (ironbgp-lab judge: every failure case with Graceful Restart on, expiry inside an outage, partitions at XRd — issue #283)

`ironbgp-lab judge --graceful-restart` runs each scenario with the pilot's
Graceful Restart settings (a Restart Time of 120 s, `replay_timeout = 60`,
`shutdown_mode = "retain"`, `forwarding_state_after_crash = "replay"`, a
restart marker, `fib_install = false`) and Graceful Restart on at the
router; the controller calls `CompleteReplay` at the first start and after
each replay. Three new verdicts are derived from RFC 4724 §4.1 and §4.2,
RFC 8538 §2 and §4, ADR-062 and ADR-073: `judge.gr.open` (the speaker's
Restart Time, "N" bit, families and its Restart State and Forwarding State
bits on every OPEN), `judge.gr.eor.<f>` (one End-of-RIB per session and
family, never before `CompleteReplay`, after the initial table) and, at FRR,
`judge.gr.retained.<f>` (the router's table read during the outage: every
route the last session left, stale, where the RFC has the router keep
them, none where it removes them; nothing stale at the end). Where the
router keeps a route stale past the session's end, `judge.latency` takes
the next End-of-RIB, not the close, as what delivers a withdrawal. The
decoder now reads the Graceful Restart capability and End-of-RIB markers.
A new scenario, `speaker-outage`, kills ironbgpd and withdraws routes, lets
two expire and adds one while it is down; the partitions gain routes that
expire inside the cut. `partition-short` and `partition-long` now run at
XRd too, cutting BGP alone (TCP port 179) since the session shares the
management network. New negative controls (`judge-controls
--graceful-restart`): `gr-force-r`, `gr-no-crash-f`, `no-complete-replay`
and `gr-withdraw-stop`.

`judge.latency` dates the end of each session but the last by the earliest
of its captured close, the next session's start and the negotiated Hold
Time after the speaker's last message (RFC 4271 §4.2, §6.5, §6.8; RFC 4724
§4.2), and lists the three in `session_ends`. `ironbgp-lab rejudge` judges a
recorded run again offline and prints each verdict beside the recorded one.

---

## 2026-12-15 (ironbgp-lab judge: link partitions, router and controller restarts, call cuts, duplicates — issue #283)

Six judge scenarios for the failure cases #283 still listed, judged at the
router like the others: `partition-short` (the link cut for a sixth of the
negotiated hold time; the session must survive) and `partition-long` (cut
past the hold time; a new session must restore the table), both FRR only;
`router-restart` (FRR's bgpd killed and restarted by watchfrr; XRd's
`process restart bgp`); `controller-restart` (a new controller reconciles
from `ListOriginatedRoutes` and resends its whole table, which must not
reach the router); `duplicates` (the same originate and withdraw sent
again, in one call and singly); and `cuts` (the call cut between two batches
and after a whole batch, then resent). A new verdict, `judge.partition`,
fails when a message crossed the cut link or the cut carried no request;
`judge.latency` no longer counts the time the link was cut. New negative
controls: `partition-noop`, `partition-overrun` and `reconcile-resent`. Two harness fixes the cut needed: the capture is judged by the bytes of
the session it never saw (`wire::uncaptured`), not by tshark's lost-segment
flag, which fires even when a retransmission fills the gap; and tshark
reassembles out of order, without which a segment that crossed only after
the link came back was left undecoded. `reconnect`'s cut watches a page of
one route rather than listing the whole table, which had become slower than
applying the batch. The cut after a batch sends its call through a proxy
that delays the daemon's answer, so the cut comes before the answer is
read; a call that finished first now fails the run.

---

## 2026-12-15 (ironbgp-lab judge: decode UPDATEs longer than 4,096 octets — issue #287)

ironbgpd packs a large withdrawal into one RFC 8654 Extended Message when
both ends advertise the capability, which is allowed (RFC 8654 §4). tshark
4.6 does not decode such a message, so the judge failed `harness.capture`
("a BGP message without a type") on any scenario that withdrew a few
thousand routes at once: `reconnect`, and the 2.9M-route `load` that #287
needs. The runner now splits each oversized message into UPDATEs of at most
4,096 octets that say the same, and has tshark decode those at the original
message's place. A message over 4,096 octets to a peer that did not
advertise the capability fails the capture. The XRd BMP reader reports such
a PDU as a problem rather than skipping it.

---

## 2026-12-15 (ironbgpd, ironbgp-session: the Restart State bit from a restart marker, and the Graceful Restart collision override — issue #531)

**The R bit.** RFC 4724 §4.1: "To re-establish the session with its peer, the
Restarting Speaker MUST set the "Restart State" bit"; §4.2: it "MUST NOT be
set unless the Receiving Speaker has restarted". The bit came from `[daemon]
restarting` alone, for `graceful_restart_time` seconds after startup, so
`forwarding_state_after_crash = "replay"` with `restarting = false` (the
pilot's settings) sent F = 1 with R = 0 after a crash. The daemon now keeps a
restart marker, new setting `[daemon] restart_marker`, required whenever
`graceful_restart_time > 0` and with no default: the first start creates it before any session
(written, the file and then its directory flushed), and nothing removes it.
A start that finds it sets R on the first OPEN to each peer, after a clean
stop or a crash alike, until this process's first Established session with
that peer, however the replay hold ends, and with no time limit (the window
had no RFC basis, #174). A first start, and a reconnection within the
process, have R = 0. F is decided as before, apart from R. If the marker
cannot be read, created or flushed, the start goes on with R = 0 as a
fallback, logs a WARN, reports `restart_detection_unavailable` as degraded,
and sets `ironbgpd_gr_restart_detection{state="unavailable"}` to 1.
`restarting = true` still forces R, now on every start, a first start
included.

**Upgrading (action needed).** A configuration with `graceful_restart_time >
0` and no `restart_marker` is now refused, at startup and by `ironbgpd
check`. Add, for example, `restart_marker = "/var/lib/ironbgpd/restart-marker"`
to `[daemon]`, on persistent storage the daemon's user can write (not `/run`
or a `tmpfs`); `ironbgpd check` warns if the directory is missing or not
writable by the user running it. Configurations without Graceful Restart need
nothing. The first start of this version finds no marker and counts as a
first start (R = 0); every start after it sets R. Remove `restarting = true`
where it was set for a restart: it now sets R on every start. ADR-027's amendment. Tests:
`tests/restart_marker.rs` (first start, clean restart, SIGKILL, a
reconnection, refused and failed starts, unusable markers),
`restart_marker::tests`, `daemon::gr_local::tests`,
`daemon::replay_forwarding_tests::r_follows_the_restart_marker`; negative
controls `RestartOnlyWhenConfigured`, `RestartWithoutMarker`,
`RestartWhenDetectionUnavailable`, `MarkerDirectoryNotFlushed`,
`RestartMarkerNotRequired`; `validation::tests::graceful_restart_without_a_restart_marker_is_refused`,
`validation::host::tests::a_restart_marker_directory_that_cannot_be_written_is_a_warning`,
`tests/check_command.rs`. A `restart_marker` that is also another file the
daemon uses (the planned-restart record, the originated-route store, the
configuration file, the sidecar, the FIB journal or a temporary file of
one) is refused, compared resolved; negative control
`MarkerCollisionUnchecked`.

**The collision override.** RFC 4724 §5 replaces an Established session with
a new connection from the same peer only "if the Graceful Restart Capability
with one or more AFIs/SAFIs has been received for the session", and §3 has
the receiver "ignore all but the last instance". `peer_has_graceful_restart`
took any instance and ignored the families, so a new connection from a
helper-only peer (no family) replaced the session instead of being closed
(RFC 4271 §6.8). It now reads the last instance and requires a family. Each
override is logged at INFO and counted in
`ironbgp_session_gr_collision_override_total{peer}`. Tests:
`fsm::tests::collision_override_needs_a_family_in_the_last_instance` and its
property test, `transport::tests::gr_collision_override` over real TCP;
negative control `CollisionOverrideOnAnyGracefulRestart`.

---

## 2026-12-15 (ironbgpd tests: BLACKHOLE blocks through the replay, backpressure, refresh and unblock)

Two tests from an independent audit of main a85f465c; no behaviour changes.
`daemon::replay_end_of_rib_tests::each_end_of_rib_follows_the_live_blackhole_set_under_backpressure_and_refresh`
originates eight IPv4 /32 and eight IPv6 /128 BLACKHOLE blocks to a peer that
reads one UPDATE at a time, withdraws three of each while the queue is full,
completes a replay the timeout released, and asks for a ROUTE-REFRESH in both
families, with no `advertisement_interval` and with 30 s. Each family's
End-of-RIB must follow exactly the five blocks still originated (RFC 4724 §4,
§4.2; ADR-062), once; every announcement must carry BLACKHOLE (RFC 7999 §5),
read from the encoded bytes by a parser of its own; and no UPDATE may pass
4,096 octets (RFC 4271 §4). Against the binary,
`replay_gate::blackhole_host_routes_are_blocked_unblocked_and_blocked_again_on_one_session`
blocks an IPv4 and an IPv6 host over gRPC, unblocks both and blocks one again
on the same session. Negative controls: `EndOfRibAtTimeout`,
`EndOfRibIgnoresBarrier`, and two new mutants, `CommunitiesNotSent` and
`Ipv4OriginatedWithdrawalIgnored`.

---

## 2026-12-14 (lab/xrd-restart: SIGKILL with `forwarding_state_after_crash = "replay"` — issue #569)

Two scenarios run the setting #572 added at Cisco XRd: `sigkill-replay`
(the controller's `CompleteReplay` before any session, so F = 1; the run
fails if any route of the table was missing at any poll or installed again,
as for a planned restart) and `sigkill-replay-timeout` (`replay_timeout`
releases the sessions, so F = 0). Both fail unless XR's own record of the
speaker's last OPEN shows the bit the scenario requires (RFC 4724 §4.1).
Every run now also saves XR's BGP configuration and records its Graceful
Restart timers, the stale-path timer that RFC 8538 §4.1 makes mandatory
among them. The negative controls also run with `sigkill-replay`.

---

## 2026-12-14 (ironbgpd, ironbgp-rib: a received UPDATE's routes share one received time)

Every route decoded from a received UPDATE used to be stamped with
`received_at` at the moment it was built. An UPDATE decoded across a second
boundary therefore carried two times. Its routes were alike in every
attribute, but they kept two attribute sets in every Adj-RIB-Out, because a
shared set includes `received_at` (ADR-084).

An UPDATE is received at one time. `process_update` now reads the clock once
and stamps every route of the UPDATE with that time, using the new
`RouteBuilder::received_with_shared_as_path` in ironbgp-rib. This also removes
a clock read per route.

A regression test drives an UPDATE across a second boundary on a test clock.
It checks that the UPDATE keeps one set and that its routes carry the
UPDATE's time. The negative control stamps each route separately and gets two
sets.

---

## 2026-12-14 (ironbgpd tests: the unbindable management address is found, not assumed)

`a_management_address_that_cannot_be_bound_fails_startup` configured
198.51.100.1, on the assumption that no interface holds a documentation
address (RFC 5737). On a host where a container bridge held that address, the
daemon bound it and the test failed.

The test now uses the first RFC 5737 address that the host refuses to bind as
"not available". If every candidate can be bound, it fails with an
explanation. `the_address_found_cannot_be_bound` checks the address the search
finds. `the_search_fails_when_every_candidate_binds` is the negative control.
TESTING_LESSONS.md gains entry 24.

The startup-failure tests no longer decide on wall time. They wait for the run
to end, or for the health report to show startup finished without a failure,
which fails at once with that report rather than after a 10 s timeout. Each
wait keeps only a 120 s hang guard. `the_startup_verdict_fails_at_once_when_startup_succeeds`
is the control.

---

## 2026-12-14 (ironbgpd: a system-level model test across features)

Three defects (#546, #527, #570) passed tests whose models covered one feature
or one family. `daemon::system_model_tests` drives the real daemon state with
five mock peers through random interleavings of updates, originations, policy
changes, session loss, GR restarts, a daemon restart with replay, MRAI, queue
pressure and ROAs, in both families, and checks every peer's table, the FIB
and End-of-RIB against an independent model of RFC 4271 §9.1, RFC 4724,
RFC 9234 and RFC 8893. Negative controls show it finds each of those three
defects again, an egress validation term left out, an unchanged route
re-sent and withdrawals lost on a policy change (a new test-only mutant).
It found an unchanged route re-sent after its change was reverted while
queued (RFC 4271 §9.2), and independently found #369 and #323 again; these
are open and kept as ignored strict tests. See TESTING.md.

---

## 2026-12-14 (ironbgp-rib: best-path selection allocates nothing for up to eight candidates — issue #522)

`select_best_among` runs on every insert and withdrawal of a prefix with two or more
candidates. It built its sets on the heap: the reachable routes twice, the contenders
and a copy of them for RFC 4271 §9.1.2.2 (c), a `HashMap` (SipHash) of neighboring-AS
groups with a vector for each, and the group winners; 7 allocations for two
candidates from one neighboring AS. It now holds them inline (`SmallVec`) for up to
eight candidates, looks up each candidate's neighboring AS once for the grouping rather
than through a map, and keeps each group's winner by a scan of the winners so far. A larger set
spills to the heap, which changes the cost, never the result.

On a scaled-down inbound workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes, applied through `DaemonState::on_route_update`; the ignored
test `daemon::tests::import_workload::import_workload` from #589), user-space
instructions fell from 13.482G to 11.942G (−11.4%; three interleaved runs each, spread
under 0.03%).

Tests: `tests/selection_allocations.rs` (no allocation for 2–8 candidates, a bounded
number for 20; controls: an extra allocation is counted, and the code before fails),
and two proptests comparing the winner with the code before, kept as the oracle: one
over broad candidate sets of up to twenty under reachability and IGP-cost tables, one
over sets tied up to (c), where the grouping decides. Mutants caught: one group for
all routes (only by the tied sets), and (c) ignoring the neighboring AS.

---

## 2026-12-14 (ironbgpd: a selection step's budget is spent on selection only — issue #570)

After a restart, the RFC 4724 §4.1 selection of deferred prefixes runs in bounded
steps of at most `SELECTION_STEP_PREFIXES` prefixes. `step_selection` charged that
budget before it knew whether IPv4 had a prefix pending, so a scan of an empty (or
already released) IPv4 set cost one prefix. At a budget of one, every step was spent
that way and IPv6 was never selected, nor sent with its End-of-RIB. The production
budget of 4,096 hid it, and the budget can be changed only in tests, so no deployment
was affected; but the design requires correctness at any bound of at least one.

The budget now counts prefixes actually selected. The randomized model of the
deferral now covers IPv6 as well as IPv4: both families mixed (including one UPDATE
that carries both) or one family empty, per-family End-of-RIB release, the timer,
withdrawals and peer loss, at step budgets of one to four. It derives each family's
gate from the RFC clause, checks that a deferred family has nothing selected,
programmed or sent, that a released family finishes within a number of steps bounded
by the budget, and that the final Loc-RIB, FIB and the table a peer is sent equal
selection over the Adj-RIBs-In. Tests: `ipv6_selection_progresses_at_a_budget_of_one_with_ipv4_empty`,
`both_families_are_selected_one_prefix_per_hold_at_a_budget_of_one`,
`deferred_selection_matches_the_model`, and the negative controls under the mutant
`EmptyFamilyChargesStep` (the code before the fix), which the fixed-seed randomized
model finds as well as the hand-written cases.

---

## 2026-12-14 (ironbgpd: maps keyed by a configured peer's address hash with ahash, not SipHash — issue #522)

The daemon's thirty-odd maps and sets keyed by a peer's address (policies, Adj-RIBs,
update senders, outbound queues, capability sets, RIB gauges, max-prefix state, and the
MRAI tracker's per-peer maps) hashed with the standard SipHash, which several of them
paid for every prefix imported or sent. They now use `ahash::RandomState`, keyed at
random for each process, through `daemon::state::PeerMap`/`PeerSet`. Only maps whose
keys come from configuration (the file, or the authenticated management API) switch: a
connection from an address that is not a configured peer is closed before any of them
holds it. Maps whose keys the network chooses (`incoming_senders`, anything keyed by a
prefix or a path) keep SipHash. ADR-092 records the rule. `ahash` was already a
dependency of `ironbgp-rib`; no crate is added to `Cargo.lock`.

On the inbound measurement workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes, applied through `DaemonState::on_route_update`; the ignored
test `daemon::tests::import_workload::import_workload` from #589), user-space
instructions fell from 13.497G to 12.341G (−8.6%; three interleaved runs each, spread
under 0.05%).

Test: `peer_maps_are_keyed_at_random` (control: a fixed-key hasher fails it).

---

## 2026-12-14 (ironbgpd: the packer encodes a run of routes with the same attributes once — issue #509)

To group announcements into UPDATEs, the packer built and encoded every
route's path attributes and looked the bytes up among its groups: about a
dozen allocations and an encoding a route. A route with the same path
attributes as the route grouped before it (`Route::same_path_attributes`, new
in ironbgp-rib) now joins that route's group without either. Consecutive
routes often share their attributes: an origination batch, or a peer's routes
from one UPDATE. What is sent is unchanged: a property test packs random
batches for both families, every peer type and both message limits with and
without the shortcut, and compares the UPDATEs, the withheld prefixes and
what a message limit leaves over. A counted-cost test bounds the encodings at
one per run of routes that share attributes, with an encoding per route as
its negative control.

---

## 2026-12-14 (ironbgpd: a session's outbound gauges are registered once — issue #509)

The pump publishes each session's outbound gauges (pending prefixes, oldest
pending age, walk progress, per family) after every turn it gives the session.
It set them by name, which formatted the peer's address and looked eight series
up in the recorder's registry each time: about 4% of the daemon's instructions
for a 1M-route origination to one peer. Each session now registers its eight
series once, when its queue is made, and sets them through the handles. The
series, their labels and their values are unchanged, and a session that ends
still leaves them at 0. A counted-cost test bounds the registrations at eight
per session, whatever the number of turns, with setting by name as its
negative control. On a 300,000-route origination and withdrawal to one peer
the daemon runs about 4.5% fewer instructions (about 1,700 per route).

---

## 2026-12-14 (ironbgpd: no OTC naming a configured confederation member leaves the confederation — issue #527)

RFC 9234 §5: "on egress from the AS Confederation, an UPDATE MUST NOT contain an OTC
Attribute with a value corresponding to any Member-AS Number other than the AS
Confederation Identifier", and "Once the OTC Attribute has been set, it MUST be
preserved unchanged (this also applies to an AS Confederation)". The egress check
(`outbound::member_as_otc`) recognised only our own Member-AS Number and those in the
selected route's `AS_CONFED_*` segments. A route whose OTC named a member that the
configuration lists (a peer with `confederation_member = true`) but that the route's
path does not, such as one an external source marked with it, was sent to external
peers with that OTC, in both families.

The check now also takes the Member-AS Numbers of the configured member peers
(`RibSnapshot::confederation_members`, from the configuration file and `AddPeer`). The
route is withheld, as the OTC may not be changed, and counted and logged like the
other Member-AS refusals (`ironbgpd_bgp_otc_egress_blocked_total{reason="member_as"}`).
Every send path (UPDATE, initial dump, ROUTE-REFRESH, re-evaluation walk) goes through
the same check, and adding or removing a member peer that changes the set re-evaluates
every peer's exports, so routes sent before the member was added are withdrawn. A
member neither configured nor on the route's path is still unknown to the daemon.
Tests in `daemon/tests/otc_confederation.rs`, including a property test over the
configured members, the route's source and path, and the OTC value, and the negative
control `ConfiguredMembersIgnored`.

---

## 2026-12-14 (ironbgpd tests: the daemon's mutants are grouped by the file that checks them)

`daemon::mutants::Mutant` listed its variants in the order they were added, so every
change that added a negative control appended to the end of the enum, and any two
open changes that did so conflicted there. The variants are now grouped by the
source file that checks them, in path order, alphabetical within a group, and the
enum's documentation asks new variants to go in their group. A pure move: each
variant keeps its documentation unchanged, and no test or behavior changes.

---

## 2026-12-14 (ironbgpd, ironbgp-client, ironbgp: per-peer MinRouteAdvertisementInterval, released when it ends — issue #512)

A changed route toward an eBGP peer could wait up to about 45 s: the
MinRouteAdvertisementInterval (RFC 4271 §9.2.1.1) was a constant 30 s, and held
routes were released by a timer that ticked every 15 s. There was no setting, and the
API-driven origination profile's provisional target for a changed block is 5 s.

**Behaviour change for existing eBGP configurations: changed routes are no longer
rate-limited by default.** No peer, eBGP or iBGP, has a MinRouteAdvertisementInterval
unless one is set, as in FRR (the owner's decision, ADR-091). A replacement of a route
already sent to an eBGP peer now goes at once instead of up to 45 s later. To get the
old behaviour back, set `advertisement_interval = 30` on the peer (in `[[peers]]`, or
`AddPeer`); it is then released when the 30 s end, not on the 15 s tick.

- **`advertisement_interval`**, per peer, in seconds (0–600), in `[[peers]]`, in
  `AddPeer` (`optional uint32 advertisement_interval = 9`, listed by `GetFeatures` as
  `FEATURE_PEER_ADVERTISEMENT_INTERVAL`), in `AddPeerParams` and in
  `ironbgp peer add --advertisement-interval`. Unset or `0`: none. ADR-091 records
  the RFC text (§10's 30 s and 5 s are only suggested values), the defaults of FRR
  (0 since 2015), GoBGP (none applied) and BIRD (not implemented), and the owner's
  decision for 0.
- **A hold is released when its interval ends**, not on a 15 s tick, including a hold
  made by a management call while the event loop sleeps. Holds are indexed by when
  they end, one index entry per held destination, so a release touches only what is
  due and a destination cancelled and held again over and over cannot grow the index.
- **The dynamic-peer sidecar is format version 2** when a dynamic peer sets the new
  key, and version 1 otherwise, so a rollback is refused only when it would lose the
  setting.
- **Signals:** `ironbgpd_bgp_mrai_held_total{peer}` and
  `ironbgpd_bgp_mrai_hold_seconds{peer}`.
- Recorded in `crates/ironbgpd/RFC.md`: an announcement after a withdrawal is not
  held, and §9.2.1.2 MinASOriginationIntervalTimer is not implemented (deliberate
  deviations); the stamp is taken at the decision, not at handoff, and a release is
  not put ahead of a backlog (limitations that do not arise with no interval, the default).

Tests (`daemon/mrai_timing_tests.rs`, event loop running, paused clock, each
session's queue stamped on receipt): a changed route waits exactly its peer's
interval and carries the last route selected; a change late in an interval is
released at its end; withdrawals, an announcement after a withdrawal and a new prefix
go at once; a cancelled hold leaves the loop asleep; a peer added at run time gets its
own setting; the hold signals; and a property against an independent model of
§9.2.1.1 for any schedule. Negative controls (mutants): the setting ignored, the 15 s
tick restored (44 s for a 30 s hold), withdrawals held, and the loop not woken for a
management call's hold. Reverting the event loop to the tick fails
`a_changed_route_waits_exactly_its_peers_interval` at 44 s, 14 s and 14 s for the
30 s, 5 s and 10 s peers.

`a_destination_held_again_and_again_keeps_one_index_entry`,
`the_index_never_outgrows_the_holds` (property: index entries equal held destinations
after any events) and the control `control_a_leaking_index_is_caught` (mutant
`MraiIndexLeaks`) cover the release index.

### Rollout and rollback

**Rollout.**
- **eBGP peers are no longer rate-limited by default.** A peer that sets no `advertisement_interval` used to have changed routes held for 30 s (released on a 15 s tick, up to about 45 s); now it has none. To keep the old pacing on a peer, add `advertisement_interval = 30` to its `[[peers]]` entry before upgrading, or pass `--advertisement-interval 30` / `advertisement_interval: Some(30)` when adding it with `AddPeer`. It is then released when the 30 s end.
- iBGP and confederation peers are unchanged (none before, none now).
- Nothing else needs changing: no new key is required, and a sidecar without the key keeps format version 1.

**Rollback** to a build without this change. The older build refuses, at startup and in `ironbgpd check`, both a config file with the unknown key `advertisement_interval` and a sidecar of format version 2. So, before stopping the new build:
1. Remove `advertisement_interval` from every `[[peers]]` entry in the config file. Older builds hold eBGP changes for a fixed 30 s whatever you set.
2. Run `ironbgpd sidecar check <config>`. If it reports format version 1, go to step 4.
3. For each dynamic peer it lists with `advertisement_interval`, remove and re-add it without the setting: `ironbgp peer remove <address>`, then `ironbgp peer add <address> --remote-as <asn> ...` with its other options as before. This resets that peer's session. Once no dynamic peer sets the key, the daemon writes the sidecar as version 1. Run `ironbgpd sidecar check <config>` again to confirm.
4. Stop the daemon, install the older build, and run `ironbgpd check <config>` with it before starting.

If the older build is already installed and refuses the sidecar, take one of these routes:
- start the new build again and follow steps 2–4; or
- edit the sidecar with the daemon stopped: delete each `advertisement_interval = ...` line and set `version = 1`. Back it up first with `ironbgpd sidecar export`.

---

## 2026-12-14 (ironbgpd: the MRAI gate looks a destination up once and copies no route — issue #509)

For a peer with an MRAI interval, `MraiTracker::gate` (now in
`daemon/mrai.rs`) used to do the following for every
destination:

- look it up in the peer's MRAI stamps before the Adj-RIB-Out diff;
- inside the peer's interval, copy the route the peer held, whatever the
  diff then decided;
- for an announcement, look it up twice more to stamp it (`insert` searches
  before it stores).

The diff now returns the route its announcement replaced. That is what a held
announcement puts back, so the gate no longer reads the Adj-RIB-Out. It
searches the stamps once, and only for an announcement or a withdrawal. A new
destination is stored where that search found nothing, using
`GrowingMap::insert_absent`, new in ironbgp-rib.

Behaviour is unchanged. A property test runs random originations, withdrawals
and interval expiries through the new gate and the old one. It compares what
is sent, what the Adj-RIB-Out holds and what is held back.

A counted-cost test counts every search the stamp map makes. It bounds them at
one per changed destination, with no route copies. The old gate is its negative
control.

On a 300,000-route origination and withdrawal to one eBGP peer, the daemon runs
about 2% fewer instructions, about 740 per route.

---

## 2026-12-14 (ironbgp-rib: an insert or a withdrawal searches the Loc-RIB's prefix table once — issue #522)

`LocRib::insert` looked a prefix up to find or make its entry, found it again to
get it mutably, looked it up once more to run selection, and once more to clone the
winner for an announcement: four searches of a table as large as the Loc-RIB for a
prefix it already held. A withdrawal searched up to three times. Selection and the
change it reports now run on the entry already found, and
`GrowingMap::get_or_insert_with` finds or makes the entry with one search (the new
`GrowingTable::position` and `at_mut`). Behavior is unchanged.

On a scaled-down inbound workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes; the ignored test
`daemon::tests::import_workload::import_workload`), user-space instructions fell
from 13.470G to 13.368G (−0.75%; three interleaved runs each, spread under 0.03%).

Tests: `an_insert_or_a_withdrawal_searches_the_prefix_table_once`, with its control
`the_search_count_fails_when_the_prefix_is_looked_up_again` (mutant
`PrefixLookedUpAgain`, the code before), and the proptest
`the_loc_rib_behaves_as_with_the_extra_lookups` comparing every change, winner and
size against it.

---

## 2026-12-14 (ironbgp-lab: the route-by-route judge at Cisco XRd — issue #287)

`ironbgp-lab judge --router xrd --router-image <tag>` (`lab/xrd-judge`) runs
the FRR judge's scenarios, ledger, session capture and verdicts against Cisco
XRd vRouter. The router's view comes from its BMP stream to a listener in the
runner: RFC 9069 Loc-RIB (peer type 3) as the selected table, and RFC 7854
pre-policy Adj-RIB-In as what it received, so refused routes are judged too.
BMP framing is read by the runner; each encapsulated UPDATE is decoded by
tshark, as the session is. Two more verdicts, `judge.installed.ipv4/ipv6`,
check XR's `show route` and `show cef` counts against the accepted routes
and sampled prefixes in `show bgp`, `show route` and `show cef`. The session
decoder now accepts IPv4 routes in MP_REACH_NLRI (RFC 4760), which XRd's BMP
uses. The XRd image is the user's own and is never committed or used in CI.

---

## 2026-12-14 (ironbgp-lab: a route-by-route judge on the FRR lab — issue #287)

The labs judged ironbgpd by route counts or by whether a block stopped
traffic; a count hides a missing route offset by an extra one, a wrong
community, or a route left behind after a flip. `lab/frr-judge` and
`ironbgp-lab judge` (`just lab-judge`) judge every route, per address family,
in normal operation and in edge cases.

The driver feeds ironbgpd through its API and writes a ledger of every
request with its time; folded, last request wins, it is the expected state,
with the eBGP route derived from RFC 4271 (§5.1.2, §5.1.3, §5.1.5). The
router's truth comes from FRR's own table and from a capture of the session
decoded by tshark. Verdicts: exact set and attributes in the router and on the
wire, last request wins, latency per request (a generous correctness bound,
not a performance figure), churn (duplicates per RFC 4271 §9.2, unrequested
withdraw and re-announce, excess changes), refusal by the router's policy, and
the number of sessions. Thirteen scenarios: low pressure, IPv4-only and
IPv6-only, refusal, overlapping prefixes, rapid flips across MRAI, batch
boundaries, a controller disconnecting mid-batch, export policy turning to
reject and back, a session reset, ironbgpd restarts (SIGTERM, SIGKILL), and a
load with bursts and a soak.

Negative controls (`just lab-judge-controls`): the driver dropping, altering
or delaying every request for every Nth prefix, and ironbgpd sending duplicate
UPDATEs, must each fail its named verdict in both families. The duplicate
control uses a new Cargo feature, `lab-mutants` (ironbgpd, ironbgp-session),
which no default, e2e or published build enables; the Dockerfile takes
`CARGO_FEATURES` for it.

---

## 2026-12-14 (ironbgp-lab tests: replace marks.log whole, as the exporter polls it)

`a_marks_log_that_cannot_be_replayed_stops_the_run_until_it_can` failed once
on main's MSRV job (run 49377869772): `/cycles` judged no marks instead of
the two the test wrote. The test replaced `marks.log` with `std::fs::write`,
which truncates the file before writing it. If the exporter polled between
the two steps, it replayed an empty `marks.log`, which is valid because no
marks were made. The run was then judged with no marks, and `marks.log` is
not read again for a run once it is replayed. The exporter was right; the
test let it see a state the test did not mean.

The tests now replace `marks.log` whole, by rename, as they already did for
the sender and sink logs. The root-only path of
`an_unreadable_marks_log_stops_the_run_until_it_reads` swaps a link to a
directory for the file by rename, instead of removing the directory first.
The new test `a_marks_log_read_half_written_is_replayed_without_its_marks`
makes the race certain by truncating, waiting for the exporter's replay and
then writing. It shows the CI failure's `[]`.

---

## 2026-12-14 (ironbgpd: LOCAL_PREF is sent to every internal peer, and never to an external one — issue #369)

RFC 4271 §5.1.5: "LOCAL_PREF is a well-known attribute that SHALL be included in all
UPDATE messages that a given BGP speaker sends to other internal peers", and "A BGP
speaker MUST NOT include this attribute in UPDATE messages it sends to external peers,
except in the case of BGP Confederations". A route with no LOCAL_PREF of its own (an
originated route without one, or one learned from an external peer with no import
policy setting it) went to internal peers without the attribute. And an export policy
that set LOCAL_PREF toward an external peer put it on the wire, since `prepare_outbound`
removed it before export policy ran.

`outbound::egress_local_pref` now settles it after export policy, in both families: toward
an internal or confederation-member peer (RFC 5065 §5.2 removes the restriction, §5.3
has members select as within one AS) a route without one gets `LocalPref::DEFAULT`
(100), the degree of preference selection gave it; toward an external peer it is
removed. A policy-set value toward an internal peer is kept. The Adj-RIB-Out holds what
is sent, so the "unchanged" check compares what the peer receives.

Tests in `outbound_local_pref_tests.rs` read the attribute from the encoded UPDATE
(IPv4 and IPv6, each peer type, a property test over the value), and the system model's
`issue_369_local_pref_is_sent_to_internal_peers` is no longer ignored, its tolerance
removed. Negative control `EgressLocalPrefOff`, found by both. The origination golden
file was re-recorded: only LOCAL_PREF 100 was added to the iBGP announcements.

---

## 2026-12-14 (ironbgp-rib, ironbgpd: a change back to the route the peer holds sends nothing — issue #77)

RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible BGP route from its
Adj-RIB-Out if it would produce an UPDATE message containing the same BGP route as was
previously advertised." When a peer held route A, route B was decided but still pending
(MRAI let it go and the session's queue was full), and the best route went back to A,
`apply_verdict` compared A with the pending B and the pump sent A again. The system
model test (#578) found it. Likewise, an announcement withdrawn before it was sent cost
a withdrawal of a route the peer never had.

The Adj-RIB-Out now knows what the peer holds (ADR-022 amendment). Each stored route
records whether the peer has been sent it, in a flag that fits in padding. A sent route
that is replaced or withdrawn is kept aside, as a pointer to its shared attribute set,
until the change goes out. A change back to it returns `InsertOutcome::Held` and is no
change. The pump builds what `AdjRibOut::owed` says (the stored route if unsent, else a
withdrawal if the peer holds a route, else nothing) and records each accepted UPDATE
(`AdjRibOut::sent`). A ROUTE-REFRESH still re-sends what the peer holds
(`AdjRibOut::resend`), and the export readback reads the same answer.

Tests: `adj_rib_out` unit tests and a property test against a model of the peer; the
system model's `coalesced_change_back_to_the_held_route_sends_nothing` (no longer
ignored, its tolerance removed) and `a_withdrawn_announcement_never_sent_sends_no_withdrawal`.
Negative control `OwedIgnoresPeer`.

---

## 2026-12-14 (ironbgp-rib: an eBGP export makes a run's AS_PATH once — issue #509)

For an external peer, `prepare_outbound` and `prepare_outbound_v6` built a
new `AS_PATH` for every route. Each time they removed the confederation
segments (RFC 5065 §5.3) and prepended the public AS (RFC 4271 §5.1.2), which
cost about four allocations per route per eBGP peer. The Adj-RIB-Out then
shared the result and dropped the copy.

The last path made on each thread is now kept, together with the path and AS
it was made from. An equal path toward the same AS gets that path again.

What is sent is unchanged. A property test checks every prepared route
against an oracle written from the two clauses and against the old algorithm.
A counted-cost test bounds the paths made at one per run of routes with one
path, and its negative control makes one per route.

---

## 2026-12-14 (ironbgpd, ironbgp-session: `forwarding_state_after_crash = "replay"`, F = 1 after a crash by configuration — issue #569, part 1)

ADR-073's amendment (option 2) retires the originated-route store: its only
output was the permission to set the Forwarding State bit after a crash, and
what a Graceful Restart peer relies on when it sees F = 1 is already
guaranteed without it. The whole replayed set precedes End-of-RIB, which
never goes without `CompleteReplay` (ADR-062), and the peer's stale timer
(RFC 8538 §4.1), where the router runs one, bounds the rest. This adds the replacement.

`[daemon] forwarding_state_after_crash` now takes `false`, `"store"` (what
`true` meant, and still means) or `"replay"`. With `"replay"` the first OPEN
to each peer sets F for IPv4 and IPv6 unicast after any restart, by
configuration (RFC 4724 §4.1, "Unless allowed via configuration"), provided
the controller's `CompleteReplay` released the replay hold before any
session started. If the replay timeout releases the hold instead, every
first OPEN of the process has F = 0, a peer added later included, and
End-of-RIB still waits for `CompleteReplay`. Nothing is written to disk, and
a store an earlier `"store"` start left is removed. The mode is refused at
load without `replay_timeout > 0`, as the store mode is, with the same other
conditions. The worst case is the store's: a block withdrawn while the
daemon was down stays at the peer until End-of-RIB, or until the peer's
stale timer if `CompleteReplay` never comes, so the mode is safe only where
the receiving router's stale timer is enabled and finite (RFC 8538 §4.1 lets
it be disabled): verify it per deployment.

Held sessions are spawned with F = 0 and, when `CompleteReplay` releases
them, given their first OPEN's capabilities with a new session command,
`SessionCommand::SetCapabilities`, applied only while the session is Idle
and has never been Established.

The store mode is unchanged; it is removed once the XRd restart scenario has
shown `"replay"` (#569). Tests: `tests/forwarding_state_after_crash_replay.rs`
(the binary, SIGKILL, a peer on loopback: the replay first, the timeout
first, a controller gone mid-replay, refused without `replay_timeout`),
`daemon::replay_forwarding_tests` with three negative controls, the F
decision over all 48 combinations of its inputs, a property test of the
replay gate, and validation tests with a negative control.

---

## 2026-12-14 (ironbgpd: counted-cost tests for flushes, UPDATEs and shared attributes)

Two performance regressions reached `main` unnoticed: the originated-route store
flushing once a hold (#536, fixed by #548), and a resend of unchanged routes (#440).
Timed benchmarks cannot run in every PR, so these tests count the work instead,
which is deterministic and takes seconds: store flushes for a 2.9M-route load
(ADR-088), UPDATEs per management batch and per single change (RFC 4271 §3.1,
§4.3, §9.2; ADR-022, ADR-068), and attribute allocations for originated routes
in the Loc-RIB and each Adj-RIB-Out (ADR-025). Each bound is derived from the
design or the RFC, and each has a negative control: a test-only mutant that
puts the regression back (flush per hold, one route an UPDATE, a withdrawal
before every announcement, unchanged routes resent, originations not interned)
and must fail it. See TESTING.md, "Counted-cost tests".

---

## 2026-12-14 (ironbgpd: an OriginateRoutes batch's routes share one received time)

Before this change, every route in an `OriginateRoutes` batch was stamped with
`received_at` at the moment it was parsed. A batch whose parsing crossed a
second boundary therefore carried two times. Its routes were alike in every
attribute, but they kept two attribute sets in each Adj-RIB-Out, because a
shared set includes `received_at` (ADR-084). This also made the ADR-025
counted-cost test fail now and then, reporting two sets per peer instead of
one.

A batch is received at one time, so every route in it is now stamped once,
with the time the batch is handled.

A regression test drives a batch across a second boundary on a test clock. It
checks that the batch keeps one set per peer and that every route carries the
batch's time. Its negative control stamps each route separately against the
same clock and expects two sets.

---

## 2026-12-13 (ironbgpd: the originated-route store flushes by group commit — issue #548)

With `forwarding_state_after_crash` on, the originated-route store flushed (`fdatasync`)
once for every hold of a batch and once for every single change, one flush after
another (#536). Loading 2.9M routes took 53.1 s against 5.9 s with the store off.

The store now flushes by group commit (ADR-088). Writes do not flush; one thread flushes
in a loop, each flush covering every write made before it began, the next beginning as soon
as one ends. A batch of originations writes all its entries first and applies them as
flushes cover them, so it makes a few flushes rather than one per hold; a single change
waits for its flush without holding the store's lock. Nothing is answered, and no
origination is applied, before a flush covers its record, so ADR-073's guarantee is
unchanged. An origination written ahead and overtaken by a later change to its prefix is
written again before it is applied, so the store still replays to the RIB and the state
lock still decides the order. A flush that fails (EIO) turns the store off, as a failed
write does.

New metrics: `ironbgpd_originated_store_syncs_total` and
`ironbgpd_originated_store_writes_per_sync`.

Not yet benchmarked: re-run the 2.9M load with the store on in a quiet window.

---

## 2026-12-13 (ironbgpd: the restarting speaker defers route selection — issue #546)

RFC 4724 §4.1: the Restarting Speaker "MUST defer route selection for an address
family until it either (a) receives the End-of-RIB marker from all its peers [...]
or (b) the Selection_Deferral_Timer [...] has expired", and "prior to route
selection, the speaker has no routes to advertise to its peers and no routes to
update the forwarding state." `selection_deferral_time` deferred advertisement only,
after BIRD, so the Loc-RIB and the FIB changed with every UPDATE of a partial view
(#544 F4).

Now, while a family is deferred, peers' routes wait in their Adj-RIBs-In: nothing
reaches the Loc-RIB, the FIB or another peer. Locally originated routes enter the
Loc-RIB but are neither programmed nor advertised. At release (End-of-RIB from every
GR peer, or the timer) the family is selected in prefix order, at most 4096 prefixes
or 2 ms per hold of the state lock, the FIB follows each prefix's final state, and
then the table and End-of-RIB go to every peer as before. ADR-089 records the
decision and retires the export-only scope. Nothing changes with
`selection_deferral_time = 0`, the default.

Tests: `daemon/deferred_selection_tests.rs` (release at End-of-RIB and at the timer,
negative controls `SelectionNotDeferred`, `ForwardingNotHeld`, `SelectionInOneHold`,
a peer lost, a withdrawal and a second restart during deferral, a full-table release
in bounded holds, and the property test `deferred_selection_matches_the_model`);
the e2e `selection_deferral.rs` now checks that the route is received but not
selected before release; two GoBGP tests in `tests/gr_restart_gobgp.rs`.

---

## 2026-12-13 (ironbgpd: **breaking config change** — `[daemon.rpki] reject_invalid` is required — issue #550)

**Action needed:** a configuration with a `[daemon.rpki]` table must now set
`reject_invalid`. A file without it is refused at startup and by
`ironbgpd check`, with an error that names the setting and the reason. To keep
the old behaviour, add `reject_invalid = true`; for monitoring only, add
`reject_invalid = false`.

A missing `reject_invalid` used to mean `true`, so configuring an RPKI cache
also installed a reject-Invalid term on every peer's import policy, in both
families. RFC 8481 §5, which updates RFC 6811, says "Absent specific operator
configuration, policy MUST NOT be applied": a cache is a source of validation
data, not a choice of what to do with it. Defaulting to `false` instead would
have made existing files silently stop filtering, so the setting has no
default at all. The meaning of an explicit `true` or `false` is unchanged:
startup peers and peers added with `AddPeer` get the same term, and authorized
BLACKHOLE requests stay exempt from it (RFC 7999 §3.3).

Tests: `a_cache_without_reject_invalid_is_refused_with_what_to_set_and_why`
and `the_written_reject_invalid_decides_at_startup_and_for_added_peers`
(`daemon::tests::rpki_rov`: the file as startup reads it, startup and
`AddPeer` peers, IPv4 and IPv6, Invalid, NotFound and BLACKHOLE routes), and
`a_cache_without_reject_invalid_is_refused_by_both` (`tests/check_command.rs`:
`check` and a real start refuse it alike and write nothing).

---

## 2026-12-13 (ironbgpd: non-transitive extended communities stop at an AS boundary — issue #549)

RFC 4360 §6: "If a route has a non-transitivity extended community, then
before advertising the route across the Autonomous System boundary the
community SHOULD be removed from the route. However, the community SHOULD NOT
be removed when advertising the route across the BGP Confederation boundary."
Both wire attribute builders cloned the whole EXTENDED COMMUNITIES list onto
every announcement, so a community with the T bit (0x40 of the type octet) set
reached external peers (found by #547, GEN-1). The builders now remove those
communities toward `External` peers, including from a confederation member to
a peer outside the confederation, and keep them toward `ConfedMember` and
iBGP peers. The rule runs when the wire attributes are built, after export
policy, so it also covers communities that an originated route or a policy
adds. When every community is removed, the attribute is left off rather than
sent empty. The Adj-RIB-Out still holds the route as policy left it, as it
does for MED.

Tests: `outbound_extended_community_tests.rs` (UPDATE bytes for IPv4 and
IPv6 to every peer kind, with mixed, all-non-transitive and transitive-only
sets; the exact octets of the mixed set; a community added by export policy;
a property over random community sets), and the FRR/GoBGP confederation e2e
test `non_transitive_extended_community_stays_inside_the_confederation`.

---

## 2026-12-13 (ironbgp-mrt: a dump cut inside a record header is an error — issue #551)

The MRT readers read each RFC 6396 §2 common header with `read_exact` and
took any `UnexpectedEof` as the end of the dump, so a file cut after 1 to 11
header octets, alone or after complete records, was accepted as complete
(`parse(&[0][..])` succeeded). `parse` documents an error for a truncated
record. All record readers (`parse`, `parse_with_stats`, `peer_entry_counts`,
`parse_peer_views`) now share one `next_record`, which accepts the end of the
stream only before the first octet of a record and returns `UnexpectedEof`
for a partial header or Message. Tests cover every header fragment length
alone and after a record, zero-length records of skipped and read types, a
truncated Message, short and interrupted reads, a non-EOF read error, and a
property test cutting a generated multi-record stream at every offset; the
old blanket catch fails them.

---

## 2026-12-13 (ironbgp-rib: MED is compared between routes from the local AS, and the age step is skipped for parallel sessions — issue #70, part of #73)

Best-path selection never compared MED between two routes whose neighboring
AS is the local AS. RFC 4271 §9.1.2.2 (c) says the neighboring AS of a route
an iBGP speaker originated, or aggregated into a path that "is either empty or
begins with an AS_SET", "is the local AS", and "For IBGP-learned routes, the
MULTI_EXIT_DISC MUST be used"; RFC 5065 §5.3 (1) says the same of a
confederation-only path. Selection took the neighboring AS from
`AsPath::neighboring_as`, which is `None` for those paths, and treated `None`
as never comparable, in the pairwise comparison and in the set-level
elimination that decides whether the interior-cost step applies. The route
with the higher MED could win on its BGP Identifier. Selection now uses its
own rule (`best_path::neighbor_as`): the leftmost AS of the first
non-confederation segment if that is an AS_SEQUENCE, otherwise the local AS.
`AsPath::neighboring_as` is unchanged.

The local "oldest eBGP route" step was also applied to parallel sessions with
one router, where RFC 5004 §3 says its stability rule "SHOULD NOT be applied
when both paths are from peers with an identical BGP identifier" and RFC 4271
§9.1.2.2 (f)–(g) decide. It is now skipped for the whole set when two routes
still under consideration after (e) come from peers with the same BGP
Identifier; skipping it only for that pair would be cyclic. Whether to keep
the age step at all stays open in #73. Both defects were found by the
independent audit in #544 (F1, F2).

Tests: `crates/ironbgp-rib/tests/decision_process.rs`, with the audit's
probes (`empty_ibgp_paths_compare_med_before_identifier`,
`confed_only_paths_compare_med_before_identifier`,
`parallel_ebgp_sessions_compare_address_despite_age`), mixed shapes
(confederation-then-sequence, AS_SET first, empty against
confederation-only), the set-level steps, controls, and two property tests
comparing `select_best` and `select_best_with_oracle` with a reference model
of RFC 4271 §9.1.2.2 written in the test from the RFC text.

---

## 2026-12-13 (ironbgpd, CI: the tests build on macOS again, and CI checks that they do — issue #519)

`lock_timing::trace` called `getrusage(UsageWho::RUSAGE_THREAD)`. `nix` provides
that only on Linux, and the call had no `cfg` gate, so `cargo test -p ironbgpd`
did not compile on macOS. CI runs only on Linux and never noticed. The
per-thread counters are now read on Linux only. Elsewhere they stay zero, as
`blocked` is `None` there. Linux behaviour is unchanged. Test helpers that only
Linux-gated tests use (`ironbgp-session`'s `ttl_tests`, `ttl::tests::v4`,
`ironbgp-sys`'s `min_ttl::tests::v6`) were dead code on macOS and are now
gated or allowed, so the macOS test build is free of warnings.

A new CI job, "macOS type-check", runs `scripts/check-macos-tests.sh`
(`just check-macos`). It type-checks every crate's tests for
`aarch64-apple-darwin` from Linux with `-D warnings`. A stub C compiler and a
`links` override for jemalloc stand in for the C dependencies, and nothing is
linked. Removing any of the gates fails it.

---

## 2026-12-13 (ironbgp-session: the Extended Message receive limit applies from OpenSent — issue #545)

RFC 8654 §6 raises the receive limit to 65,535 octets "if the receiver has
advertised the BGP Extended Message Capability", and a speaker advertises it by
sending its OPEN, which RFC 4271 §8.2.2 does on entering OpenSent. The limit was
raised only at Established, so an early UPDATE of more than 4,096 octets in
OpenSent or OpenConfirm got Bad Message Length (1/2) instead of the FSM Error
RFC 6608 §4 requires (5/1 or 5/2, Data `02`). Found by the independent audit in
#544 (F3). The session now sets the limit from its own OPEN whenever the FSM
moves, and on a collision candidate when our OPEN is sent on it. OPEN and
KEEPALIVE keep 4,096 octets, and what is sent still waits for the peer's
capability, at Established. Tests: `tests/extended_message.rs` (the #544 probe
and its 100-octet control, OpenSent, a peer without the capability, OPEN and
KEEPALIVE over 4,096, the send side, and the property
`every_phase_type_and_length_gets_the_required_response`);
`rfc8654_the_receive_limit_is_raised_once_our_open_is_sent`,
`a_candidates_receive_limit_follows_the_open_sent_on_it`.

---

## 2026-12-13 (ironbgpd: RPKI egress origin validation, `[daemon.rpki] reject_invalid_on_export` — issue #552)

New setting, off by default: `reject_invalid_on_export = true` in
`[daemon.rpki]` withholds from every peer, in both families, a route whose
RFC 6811 validity is `Invalid` for the origin AS it would be announced with
(RFC 8893 §3). It covers locally originated routes, which import validation
never saw (RFC 8481 §4: every route is evaluated), and learned routes. The
origin is read from the AS_PATH as the peer will receive it, after the
daemon's outbound changes (our AS prepended toward an external peer,
confederation segments removed at the edge of a confederation) and after the
peer's export policy (RFC 8893 §4). A path that names no AS of ours yet is
validated against the confederation identifier in a confederation, else the
local AS (ADR-090). When the VRPs change, every peer's exports are judged
again: a route that becomes `Invalid` is withdrawn, one that stops being
`Invalid` is announced. Peers added with `AddPeer` get it too. With the
setting on, the daemon is not ready until RPKI data is loaded, as with
`reject_invalid = true`. A withheld route reads back as `EXPORT_POLICY`.

Cost: with the setting on, each VRP change starts a paced re-evaluation walk
of the table for every established peer.

Tests: `daemon::tests::rpki_egress` (learned and originated routes in both
families, confederations, VRP changes on the wire, `AddPeer`, installation and
readiness only when configured, and a property test against an independent
model), and the e2e `tests/rpki_egress.rs` over a real session with the mock
RTR server, with a control run without the setting.

---

## 2026-12-13 (docs: records corrected after the 2026-12-12 audit)

Claims in the ADRs, readiness, profile, book and RFC records that the audit
found wrong or stale, corrected without changing behaviour:

- ADR-073's #501 amendment now limits "a store can support the claim only if it
  holds every route a peer may still retain" to stores begun without believing
  their predecessor; a store read intact drops its stale part at
  `CompleteReplay` on purpose (RFC 4724 §4.1).
- ADR-002, ADR-025 and ADR-064 decision 6 note what ADR-033, ADR-083 and
  ADR-073 superseded.
- RFC 4724 §5: the collision override's equal-BGP-Identifier condition is
  recorded as a local choice.
- `PRODUCTION_READINESS.md`, `ARCHITECTURE.md`: how damaged durable state is
  handled; which long-lived tasks are not yet watched (#532); originated
  routes are "not restored" rather than "not saved".
- `ROUTE_ORIGINATION_PROFILE.md`: ADR-027 and ADR-073 (the opt-in F bit), and
  #281 closed.
- The origination chapter: MRAI and selection deferral can keep a peer's
  Adj-RIB-Out from being updated when `OriginateRoute` answers.
- `RFC_REQUIREMENTS.md`: RFC 7313 is ❌ (subtype encoding only, capability 70
  not advertised); RFC 3107, 4364, 4761, 5575 and 7432 are ❌ (SAFI constants
  only).
- `RFC_AUDIT.md`: the minimum NOTIFICATION length is correct by
  interpretation (§6.4 over §6.1); the RFC 6793 wrong-flags reading is
  recorded as open; `advertises_same` compares fields that are never encoded
  (#77); MRAI and §9.2.1.2/§10 deviations recorded (#512, #206).
- `outbound.rs`: the comments no longer cite RFC 4271 §5.1.4 for a rule it
  does not contain (#530).

---

## 2026-12-12 (ironbgp-session, ironbgpd: an MP attribute of a family not implemented is discarded and counted, not a reset — issue #525)

A well-formed `MP_REACH_NLRI` of a family whose next hop and NLRI encodings
ironbgp does not implement (L2VPN EVPN, VPN-IPv4/IPv6, labelled unicast, any
unassigned AFI) failed to decode and was handled as a malformed attribute,
treat-as-withdraw. Beside classic IPv4 NLRI, the IPv4 routes were withdrawn;
in the usual shape, the attribute with ORIGIN and AS_PATH and nothing else,
RFC 7606 §5.2 then reset the session. RFC 7606 §5.3 and §7.11 judge the next
hop and NLRI by the family's own encoding, and RFC 4760 §7 scopes even an
incorrect attribute's effect to its own AFI/SAFI, so this is not a path
attribute error. The decoder now keeps such an attribute as its family
(`PathAttribute::MpReachNlriUndecoded`, or an `MP_UNREACH_NLRI` with no
prefixes), and the daemon's ADR-057 gate discards it like any family the
session did not negotiate: counted in
`ironbgpd_bgp_unnegotiated_family_discarded_total{family="other"}` and logged
at WARN, rate limited, with the peer and AFI/SAFI. Its framing and flags are
still judged and still reset the session when wrong.

Tests: `rfc7606_mp_tests` (both shapes for EVPN, VPN-IPv4, VPN-IPv6, labelled
IPv4 and an unassigned AFI; framing still resets; a malformed IPv6 attribute
beside one still resets; a property over every AFI/SAFI not implemented),
`daemon::unnegotiated_family_tests` (the IPv4 route is installed and
propagated, the counter moves, controls), `malformed_update.rs`
(`an_unimplemented_family_is_counted_and_the_session_stays_up`, a real
session), and the `update_rfc7606` fuzz oracle.

---

## 2026-12-12 (ironbgp-session: an unassigned BGP Role is a Role Mismatch, and refused OPENs are counted — Closes #526)

RFC 9234 §4.2: "If the BGP Role Capability is advertised, and one is also
received from the peer, the Roles MUST correspond to the relationships in
Table 2", and differing duplicates MUST be rejected. The session decoded a
received Role Capability with an unassigned value (5-255) as an unknown
capability and then ignored it. A peer that sent only such a value reached
OpenConfirm, and one that sent Provider plus 200 passed as one consistent
Provider. Every code-9 capability now counts: an unassigned value corresponds
to nothing in Table 2, and it takes part in the duplicate rule. Each refusal
increments `ironbgp_session_open_refused_total{peer, reason="role_mismatch"}` (every OPEN refusal is now counted by subcode) and logs a WARN
`BGP Role Mismatch` line with the reason and values. Tests: all 1,536
(local Role, received byte) pairs against Table 2 written out in the test, a
proptest over sets of received Roles, and a loopback-TCP test of the
NOTIFICATION bytes, counter and log line.

---

## 2026-12-12 (ironbgp-session tests: Role Mismatch log test lost `peer=` under `cargo test`)

`an_unassigned_role_is_refused_counted_and_logged` (from #535) sometimes found
its WARN line without the `session{peer=...}` span: 4 failures in 2000 runs at
`cargo test`'s default parallelism. tracing-core caches per process whether a
span is wanted. While one subscriber is registered, it decides from the
default subscriber of the thread that reaches the span first, and the control
test in the same binary has none. The test now installs a global subscriber,
which every test in the binary sets up first. It also makes another thread reach
the span first on purpose; with the old thread-local subscriber that fails 20
runs in 20, and with the fix there were 0 failures in 4000 runs. Lesson 20 in
`TESTING_LESSONS.md`.

---

## 2026-12-12 (ironbgp-rib: link a prefix to a next hop only when it is new to the prefix — issue #522)

`LocRib::insert` added the prefix to its next hop's dependent set (ADR-034,
#421) on every insert, though another candidate of the prefix almost always
uses the same next hop already: eight peers sending one table insert each
prefix eight times into a set of about a million entries. Bisected as the
largest part of the inbound CPU regression in #522 (+3.0 s of 28.6 s at eight
peers). The insert now links only when no candidate of the prefix uses that
next hop yet; unlinking is unchanged.

Tests: a property test over random announcements (same or another next hop,
or none), withdrawals, peer teardowns and kernel route changes checks the
index against a model (each next hop's dependents are the prefixes with a
current candidate through it) after every step, and that a kernel change
re-runs selection for exactly the model's dependents of the next hops it
changed. Negative controls: the "already linked" check made after the new
candidate is stored (never links a new next hop), and a replacement through
another next hop that keeps the old link. A count of links shows eight peers
announcing one prefix twice through one next hop link it once (sixteen times
before).

---

## 2026-12-12 (ironbgpd: per-peer Adj-RIB gauges through cached handles — issue #522)

Since #464 (#459) every change to what a peer has received or been sent
sets that peer's `ironbgpd_bgp_adj_rib_in_prefixes` /
`ironbgpd_bgp_adj_rib_out_prefixes` gauge, and a propagation pass does so for
every peer on every UPDATE. Each set formatted the peer's address and looked
the gauge up in the registry: +0.9 s of 28.6 s CPU at eight peers in the
#522 bisect. `DaemonState` now keeps each configured peer's two gauge handles
from its first count until the peer is removed, and a set is one atomic
store. The gauges are still set wherever the counts change, so they read the
same as before. An address that is not a configured peer keeps no handle.

Tests: a property test over announcements, withdrawals, peer removal and
re-adding, with three eBGP peers, checks after every step that each peer's
gauges equal what it announced and what its queue was sent, and that what it
was sent is what RFC 4271 selection gives once MRAI has run. A peer added
again under a new recorder gets new handles. Negative control: a removed
peer's handles kept (a test mutant).

---

## 2026-12-12 (ironbgpd: OTC leaving a confederation is its identifier, and OTC drops are counted — Closes #527)

RFC 9234 §5: "If an OTC Attribute is added on egress from the AS
Confederation, its value MUST equal the AS Confederation Identifier. Also, on
egress from the AS Confederation, an UPDATE MUST NOT contain an OTC Attribute
with a value corresponding to any Member-AS Number other than the AS
Confederation Identifier." The daemon added the Member-AS Number toward every
peer, so a Peer outside the confederation treated our routes as leaks (ingress
rule 2), and routes carrying a member's OTC left the confederation. The OTC
added toward a peer outside the confederation is now the identifier (toward a
member it stays the Member-AS Number, RFC 5065 §4). A route whose OTC is a
Member-AS Number (ours, or one in its `AS_CONFED_*` segments) is no longer
sent outside the confederation. That route is withheld, because the OTC may not
be changed. Routes RFC 9234 §5 drops are now counted per peer and family:
`ironbgpd_bgp_otc_leak_rejected_total{peer, afi}` and
`ironbgpd_bgp_otc_egress_blocked_total{peer, afi, reason="member_as"}`. Each drop also
gets a WARN line: the first one, then a summary at most once a minute. An e2e
test uses FRR's own RFC 9234 ingress check, from outside the confederation,
as the oracle.

---

## 2026-12-12 (ironbgpd: a panic in a management handler ends the daemon as a lost required task — Closes #528)

A gRPC handler changes the daemon's state under a tokio lock, which a panic
does not poison. A handler that panicked left its change half made (a batch run
in the Loc-RIB but not sent to peers, a policy in the ledger but not in force),
and only its connection's task unwound: the daemon ran on, with nothing in the
logs, metrics or `/readyz` to say so.

The management server now catches a panic in any request, answers it
`INTERNAL`, and reports it to the supervisor as the loss of a required task:
an ERROR line names the RPC and the panic message,
`ironbgpd_task_failures_total{task="management_handler"}` counts it,
`/readyz` gives `management_handler_panicked`, and the process exits with
status 1. A policy change, which runs in a task of its own, reports its panic
the same way, also when its caller has gone. The panic strategy stays
`unwind`, so a session task's panic is still recovered (ADR-032). ADR-087.

Tests with test-only mutants: a batch that panics after its first run is
fatal, named and counted, and goes unnoticed without the layer; a policy change
that panics is reported, awaited or abandoned; a child process exits 1 with the
ERROR line. A panic while a `WatchRoutes`/`WatchPeers` stream is polled is not
caught.

---

## 2026-12-12 (ironbgpd: a Graceful Restart route refreshed in MP_REACH_NLRI survives End-of-RIB)

RFC 4724 §4.2: "The Receiving Speaker MUST replace the stale routes by the
routing updates received from the peer. Once the End-of-RIB marker for an
address family is received from the peer, it MUST immediately remove any
routes from the peer that are still marked as stale for that address family."

After a peer's session came back, ironbgpd listed the routes it held stale and
took a route off that list only when the peer refreshed it in the NLRI field.
An IPv4 unicast route refreshed in MP_REACH_NLRI (RFC 4760) lost its stale
mark but stayed on the list, so the End-of-RIB deleted it from the Adj-RIB-In,
the Loc-RIB and the FIB, and withdrew it from every peer. IPv6 was not
affected. End-of-RIB now removes only the routes the Adj-RIB-In still marks
stale, whatever encoding refreshed the others.

New counter `ironbgpd_bgp_gr_stale_routes_removed_total{peer, family, reason}`
counts the stale routes removed at End-of-RIB (`end_of_rib`) or by the RFC
8538 stale timer (`stale_timer`). The log lines for both now carry `afi_safi`
and `reason`.

Tests: `daemon::gr_mp_refresh_tests` (regression for IPv4 and IPv6, every
encoding pair, a property test over random routes, refreshes, withdrawals and
End-of-RIB families, the stale timer when End-of-RIB never comes, and negative
controls), and the e2e `routes_refreshed_in_mp_reach_survive_end_of_rib`
against the scripted GR peer's new `reconnect-f-set-mp` scenario.

---

## 2026-12-12 (ironbgp-e2e: every test image can run under a tag of its own)

Parallel checkouts on one Docker host shared the `latest` tags of the e2e
images, so one worktree's `just e2e-images` could replace the images another
run was about to start, and that run tested the other branch's binary.
`IRONBGP_E2E_DAEMON_IMAGE` moved only the daemon: the mock peers were started
as `GenericImage::new(NAME, "latest")`, which nothing could change.

Every image now resolves through `tools/ironbgp-e2e/src/images.rs`. A new
variable, `IRONBGP_E2E_IMAGE_TAG` (default `latest`, so CI is unchanged), sets
the tag for all of them; the Justfile's image recipes tag what they build with
it, so `IRONBGP_E2E_IMAGE_TAG=lane-x just e2e-images` and a test run with the
same variable agree. Each image also has its own variable (`name:tag`, or a
bare `name` that takes the run's tag), with `IRONBGP_E2E_DAEMON_IMAGE` keeping
its meaning. Each test logs the image ID it resolved for every image, and
`just e2e-image-ids` (run by `just e2e`) prints them, so a report can name the
builds it ran.

Unit tests check the resolution rule, that no harness names a tag of its own
(a source scan), and that the Justfile builds every listed image under the
shared tag; each check has a control that makes it fail. TESTING_LESSONS.md
entry 21 records the lesson.

The mock peers also kept their sessions alive unreliably. Most sent
KEEPALIVEs from a `sleep` created inside a `select!` loop, so every message
from ironbgpd restarted it; with the 9 s hold time they advertise, ironbgpd
sends a KEEPALIVE every 3 s, and messages arriving under 3 s apart stopped
the mock from sending any. The AS4_PATH observer sent none at all while it
waited for its route. They now use an interval that messages don't reset,
and the AS4_PATH observer sends KEEPALIVEs while it reads (as PR #540 does
for the attribute observer). A paused-time test shows the old loop sends
nothing while messages arrive 2.9 s apart and the new one sends every 3 s.

---

## 2026-12-12 (ironbgpd: with the originated-route store on, a single change waits for one hold of a batch, not the batch — issue #523)

With `forwarding_state_after_crash` on, `OriginateRoutes` and `WithdrawOriginatedRoutes`
held the originated-route store's journal from before their first hold of the state lock
until after their last, and a single `OriginateRoute` or `WithdrawOriginatedRoute` takes
that journal first. So a single change waited for the whole batch and its store write,
which broke ADR-064's bound (386 ms against 3 ms behind a quarter-size batch, debug build).

A batch now takes the journal for one hold at a time and writes only what that hold
applies: originations written and flushed before the hold, withdrawals after it. The
store's order stays the RIB's, prefix by prefix, and the store is never short of the RIB
(ADR-073). Writing the whole batch first and releasing the journal between holds was
rejected: a single change between two holds could then be written in a different order
from the one it is applied in. With the store, an origination hold applies the whole run
it wrote, and the time limit sizes the next run. One `fdatasync` per hold instead of per
batch; not yet measured on the target disk.

New metrics: `ironbgpd_originated_store_journal_wait_seconds{kind}` and
`ironbgpd_single_change_waited_past_one_hold_total{kind}` (also logged at WARN).

Tests in `grpc_batch_tests.rs`: the single change between two paused holds (fails before
the fix), at most one batch hold waited, counted from the lock trace (negative control:
`Mutant::BatchHoldsJournal`), a proptest that the store replays to the RIB after every hold
whatever the interleaving (negative control: `Mutant::BatchWrittenWhole`), and the shutdown,
cut-off and observability paths. ADR-064 amended; ADR-073 and ADR-082 updated.

---

## 2026-12-11 (CI, ironbgp-sys: cargo-deny, cargo-semver-checks, `forbid(unsafe_code)` in every crate root — ADR-085)

CI gains two jobs. **Supply chain** runs `cargo deny check` with the new `deny.toml`
against the workspace and the fuzz crate's lockfile: RustSec advisories (vulnerable,
unsound, yanked, unmaintained), a licence allow-list taken from today's tree, crates.io as
the only source, and duplicate versions as warnings. **Semver** runs `cargo semver-checks`
on `ironbgp-client` and `ironbgp-credentials` against their latest crates.io versions on
every pull request; a break fails unless the pull request bumps the crate to a breaking
version. Both tools are pinned prebuilt binaries; `just deny` and `just semver` run them
locally.

The first run found, and this change fixes by updating the lockfiles: `h2` 0.4.14
(RUSTSEC-2026-0258, unbounded empty DATA frames, reachable through the gRPC server) →
0.4.21; `tokio` 1.52.3 (RUSTSEC-2026-0386, unsound `AsyncFd::new`) → 1.54.1;
`crossbeam-epoch` (RUSTSEC-2026-0204) → 0.9.21; `serde_json` (RUSTSEC-2026-0649, -0650,
-0659) → 1.0.157; `url` (RUSTSEC-2026-0592, e2e harness only) → 2.5.9; `pulldown-cmark`
(RUSTSEC-2026-0414, -0433, build-time only) → 0.13.6; and the yanked `pin-project-lite`
0.2.17 and, in the fuzz lockfile, `serde` 1.0.229. Two "unmaintained" notices with no
fixed release are ignored with their reasons in `deny.toml`: `paste` and
`astral-tokio-tar`.

Every crate root, binary, example, bench, fuzz target and build script outside
`ironbgp-sys` now starts with `#![forbid(unsafe_code)]`, so a manifest edit cannot let
`unsafe` in. `ironbgp-sys` denies `unsafe_op_in_unsafe_fn` and
`clippy::undocumented_unsafe_blocks`, and asserts at compile time the length it passes
with `TCP_MD5SIG`, the `sockaddr_in` it copies into it, and the 4-byte `int` that
`IP_MINTTL`, `IPV6_MINHOPCOUNT` and `SIOCOUTQ` use. `ARCHITECTURE.md` said no crate could
opt out of the workspace's `unsafe_code = "forbid"`; `ironbgp-sys` does, and now says so.

---

## 2026-12-11 (ironbgp-stress, ironbgp-loadtest results: published figures re-measured on `main` at `c6866d0`)

The capacity and head-to-head figures were re-measured on `main` at
`c6866d0`, after #504, #505, #507 and #510, with the same harnesses, receivers
and settings as the 2026-12-02 and 2026-12-04 runs. The measurement ran on
16 of the host's 32 threads, on a host shared with other work. The report is
`ironbgp-stress/results/2026-12-11-remeasure.md`. Its rows (`R-main`, `A2`,
`M29-1r`, `M29-2r`) are appended to `capacity.csv`, and
`ironbgp-loadtest/HEADTOHEAD.md` has the new results, with the 2026-12-02 ones
kept in a dated section.

- With one receiver at 3M, steady RSS fell from 1,102 to 853 MiB (IPv4) and
  from 1,285 to 1,080 MiB (IPv6). Origination to End-of-RIB fell from 7.5 to
  6.7 s and from 7.8 to 7.1 s. Both block-latency targets were met in every
  run, but the median block latency during a full send rose.
- With two receivers, a 3M table now reaches both in 6.3 s, using 941 MiB. On
  2026-12-02 that dump failed (#281), and on 2026-12-03 it needed 2,705 MiB.
  At 2.9M, a second receiver costs 85 MiB.
- Taking routes in from 4 and 8 peers costs 23–24 % more CPU than the
  2026-12-02 build, measured side by side in one session. The increase came in
  more than one step, and its cause is not identified.
- One receiver reset its session without a NOTIFICATION during an IPv6 3M
  dump. That was 1 run of 12, and its cause is not identified. Four runs lost a
  fixed harness port at start and were replaced.

---

## 2026-12-11 (docs: one operator's guide, and documentation that contradicted the code)

The handbook has a new chapter, [Operator's guide](docs/src/operator-guide.md),
linked from the README and the handbook's front page. It takes a network
engineer who has never seen ironbgp from an empty host to a running, monitored
`ironbgpd` announcing routes to a router: install, users and directories, a
complete annotated configuration for the API-driven origination profile with
`fib_install = false` (and why), security, a systemd unit, verification at the
router, the API a controller uses (batches, paging, the reconcile loop,
`CompleteReplay`), metrics and alerts, backup and restore, restarts, upgrades,
troubleshooting and known limits. Its procedure was run against FRR 10.7.1.

Its TOML examples, and those of `docs/src/deploy/configuration.md`, are now
loaded by `every_example_configuration_in_the_repository_loads`.

Corrected where the documentation disagreed with the code:

- `docs/src/deploy/configuration.md` said `ironbgpd check` accepts an unknown
  key in `[[peers]]`; every table refuses one since #438.
- The container image has no `:latest` tag; pushes to `main` publish `:main`
  and `:sha-<commit>` (`docs/src/commands/daemon-cli.md`, the Compose example
  in `docs/src/topologies/index.md`, the comment in `publish.yml`).
- `crates/ironbgpd/README.md` gave `[[peers]] address` and `AddPeer`'s address
  as IPv4 only (IPv6 is accepted), and said no task is restarted and there is
  no restart counter (a peer's session task is replaced, ADR-032, and counted
  in `ironbgpd_task_restarts_total`).
- The `md5_password` rustdoc in `config.rs` said keys apply to outbound
  connections only; they are installed on the listener too (#66, closed).
- `docs/src/deploy/index.md` did not say that the only release, v0.1.0,
  predates the rename.

---

## 2026-12-11 (ironbgp-types, ironbgp-session: Kani proofs of prefix arithmetic, NLRI, AS width and attribute headers — ADR-086)

Six Kani harnesses, behind `#[cfg(kani)]`, prove the following for every input in their
bounds:

- `Nlri` length validation, masking, containment, overlap, and the default and host
  routes, for IPv4 and IPv6.
- IPv4 NLRI decoding and encoding over every buffer of up to six octets (RFC 4271 §4.3).
- One-AS `AS_PATH` segments at both session widths, `AS_TRANS` included (RFC 6793
  §4.2.2).
- The flags and length field of the attribute header for every flags octet, either side
  of the one-octet length limit (RFC 4271 §4.3, §5).

Expected values come from the RFC text, not the code. `just kani` runs them in about two
minutes, and so does CI's new Kani job, with Kani pinned to 0.68.0. Each proof fails on a
mutant of the code it covers. Three of those mutants pass every test in their crates: a
`contains` that is wrong only for `/1` prefixes, an NLRI decoder that keeps trailing
bits, and Extended Length used only above 256 octets (TESTING.md, "Kani proofs").

---

## 2026-12-11 (fuzzing: five targets with RFC oracles, and two defects they found)

The fuzz crate had five targets, and most checked only that a decoder did not
panic. Five new ones judge what is decoded against an oracle written from the
RFC or the design record, not from the code under test:

- `update_rfc7606`: an UPDATE at both ASN widths and from internal, external
  and confederation neighbors, judged clause by clause against RFC 7606 (§3,
  §4, §5.2, §5.3, §7), RFC 8092, RFC 9234 §5 and RFC 4271 §6.3; a clean
  UPDATE must encode to flags RFC 4271 §4.3 allows and decode again unchanged.
- `open_negotiation`: an OPEN received in OpenSent, judged against RFC 4271
  §6.2, RFC 6286 §2.2, RFC 7607 §2, RFC 6793 §4.1, RFC 9234 §4.2 and RFC
  4724 §3, both ways: what must be refused, and that what breaks no rule
  establishes with the negotiated values.
- `originated_store` and `fib_journal`: any bytes at the originated-route
  store's or the kernel route journal's path, opened by the daemon's own code
  (compiled by path; `build.rs` generates the protobuf types). Damage is set
  aside or refused and never half believed, and what a start leaves, the next
  start reads the same.
- `prefix_text`: CIDR text as every gRPC prefix field reads it.

**ironbgp-session: re-encoded attribute flags.** The encoder copied an
unrecognised attribute's received flags. A peer may set Extended Length on a
short value; the encoder wrote a one-octet length under that bit, so the
attribute list it produced could not be framed (RFC 4271 §4.3; RFC 7606 §4
makes it treat-as-withdraw for the receiver). It also sent the unused low four
bits ("MUST be zero when sent") and a Partial bit on an optional
non-transitive attribute ("MUST be set to 0"). The daemon's own outbound path
rebuilds these flags, so only a caller encoding a decoded UPDATE was exposed.
Tests in `message/attribute_flags_encode_tests.rs`; the first two fail without
the fix.

**ironbgpd: a journal line naming an impossible prefix is damage.** The FIB
journal read `192.0.2.0/204` as a route. No kernel held it and no start wrote
it; removing it failed at every start and left it owed for good. It is now
refused like any other damaged line, and the file left as it is.
`a_prefix_longer_than_its_family_allows_is_damage` fails without the fix.

**ironbgp-types: `Role::RsClient`'s documentation** said the peer is our
route server client; RFC 9234 Table 1 names each role for the local AS, so
`RsClient` means we are the client. The code was already right.

Negative controls (each a deliberate mutant the new targets catch) are listed
in the pull request.

---

## CI: package installs no longer fail when a runner's third-party apt source fails

Every CI and release job that installs Ubuntu packages now goes through
`.github/scripts/apt-install.sh`, which removes the runner image's unused
third-party apt sources (packages.microsoft.com, Launchpad PPAs, Docker's
repository) before `apt-get update`. On 2026-12-11 packages.microsoft.com
answered 403 and failed jobs before any project code ran.

---

## 2026-12-11 (ironbgp-rib: an Adj-RIB-Out stores a prefix and a pointer to a shared attribute set — ADR-084, #506)

Each peer's Adj-RIB-Out stored every route by value, about 88 bytes for IPv4 plus the
table's spare capacity: at 2.9M originated routes with one attribute set it was the largest
single cost, about 129 bytes a route, and every further peer paid it again. Now an entry
is the prefix's NLRI and an `Arc` to an attribute set (every field of the route but the
NLRI), interned per table, in a table that grows a segment at a time (ADR-071) so that many
distinct sets never make one insert rehash them all, and counted per stored route. A set is freed when its last route
is withdrawn, replaced or evicted by iBGP split horizon, so the sets held never outnumber
the routes. What is stored, read back and sent is unchanged (RFC 4271 §3.2, §9.1.3, §9.2):
`get` now returns an owned copy equal to what was stored, `routes` yields copies, and
`contains` answers presence. `AsPath` derives `Hash`.

Measured with 2.9M originated /32s and one FRR peer (container lab, release builds, 3 runs
each): steady RSS 1,126 → 834 MiB, peak 1,166 → 849 MiB; a heap profile puts the
Adj-RIB-Out at 68 MiB, from 356. With two peers (2 runs each): steady 1,506 → 930 MiB, so
a further peer costs about 96 MiB instead of about 380. CPU time to send the table was
unchanged within the noise.

Tests: `routes_with_differing_attributes_stay_distinct` (one variant per field; negative
control: a key that ignores the MED), `the_attribute_sets_shrink_with_the_routes` (a model
of inserts, replacements, withdrawals and evictions; negative control: sets never freed),
`no_insert_moves_more_than_a_segment_of_sets` (negative control: the sets in one
`hashbrown` table), `every_way_out_frees_the_set`, `storing_a_route_over_itself_keeps_its_set`,
`a_cloned_table_counts_its_own_routes`, and a per-prefix budget in `memory_per_prefix`
that routes stored by value exceed.

---

## 2026-12-10 (ironbgpd: a `WatchRoutes` subscriber converges at any rate of change — ADR-083, #462)

`WatchRoutes` subscribed to a 1,024-event broadcast, built its whole snapshot in memory,
then streamed it at the client's pace. More than 1,024 changes before the client caught
up ended the stream with `DATA_LOSS`, so under sustained churn a watcher reconnected,
rebuilt a whole-table snapshot, and fell behind again, never converging.

Now each subscriber is owed prefixes, not events, as the outbound queue owes a peer: every
Loc-RIB change marks its prefixes once each, and the stream sends each as the table has it
when it gets there. The snapshot is a walk with a cursor, sent a chunk at a time, not a
copy. A slow client is never cut off and slows no one else; its memory is at most twice
the largest the table has been, whatever the churn. Deltas are now coalesced to the latest
state per prefix, and a prefix that came and went unseen is not reported; the messages are
unchanged (ADR-083 lists what a client may assume). New metrics:
`ironbgpd_watch_routes_pending_prefixes`, and `ironbgpd_watch_lagged_total{stream="peers"}`
for `WatchPeers`, which keeps its 1,024-event buffer. Tests in `grpc_watch_tests.rs` drive
eight times the old buffer during a snapshot and 40,000 changes against a slow reader, and
fail on the previous code with `DATA_LOSS`; four negative controls.

---

## 2026-12-10 (ironbgpd: a new originated-route store is confirmed before a later start believes it — issue #501)

With `forwarding_state_after_crash`, a start that found the originated-route
store missing, damaged, unreadable or invalidated began a new one, and
nothing stopped a later start from believing it. If that start died before
any session (a port in use, a crash loop, SIGKILL), the start after read the
new store intact and set the Forwarding State bit. The peer, which never had
a session with the start in between, still retained the routes of the
process before it, which the new store does not hold. RFC 4724 §3 has F say
whether the forwarding state was preserved "during the previous BGP restart",
and from the peer's side that restart began with the earlier process.

The store's header (now version 2, `IRONBGP-ORIG\0\2` and a belief byte; no
store was deployed, so a version 1 file is treated as damage and there is no
compatibility code) marks such a store unconfirmed. It is confirmed once every
configured peer has had a session with the process that began it, whose first
OPEN cleared F, which has the peer remove what it retained (§4.2). A start
that reads an unconfirmed store sends F = 0 and logs a warning. A session
whose first OPEN set F after a planned restart (ADR-027) confirms nothing.
ADR-073 is amended.

Regression tests `a_store_begun_by_a_start_that_died_at_a_port_claims_nothing`
and `a_store_begun_by_a_start_killed_before_any_session_claims_nothing` fail on
the previous code (F = 1). Unit tests in `originated_store_tests` and
`daemon::store_confirmation_tests`; negative controls listed in ADR-073.

---

## 2026-12-10 (ironbgpd: a single change goes ahead of a batch's backlog to each peer — ADR-082, #281)

ADR-064 bounded how long a single `OriginateRoute` or `WithdrawOriginatedRoute` waits for
the state lock during a large batch, but not how long it waits to reach a peer. A batch's
routes are owed to each session oldest first, so with a peer that reads slower than the
daemon applies batches, a block made during the load was sent after the whole backlog.
Measured at the peer (a new `#[ignore]` measurement,
`crates/ironbgpd/tests/urgent_during_batch.rs`, release build, loopback, 3
interleaved runs): 2.9M /32s in batches of 100,000 to a peer reading 1 MB/s, a block
reached it after 6.6–6.9 s at p99 (8.4–8.5 s during the withdrawal), against the
provisional 500 ms target.

Now whatever a session still owes for a single change's prefix goes ahead of its other
later changes. Each UPDATE is still built from the Adj-RIB-Out when it is sent, and a
prefix is pending at most once, so only the order between prefixes changes (RFC 4271
§9.2 does not order them); the prefix keeps its place in the set's age, so the
`CompleteReplay` barrier and the oldest-pending metric are unchanged. Same measurement
after: 376–389 ms at p99 during the load, 445–451 ms during the withdrawal, which is what
the session's queue and the sockets hold at 1 MB/s. A peer that keeps up, and steady
state, are unchanged (p99 7–13 ms during the load, under 1 ms steady).

Tests: `a_single_change_during_a_batch_backlog_goes_ahead_of_it` (fails on `main`: the
block arrived 6,002 UPDATEs after it was made, now 18), its negative control
`the_backlog_check_fails_when_single_changes_wait_behind_the_batch`, `DirtySet` unit
tests, and single-change steps in the outbound model proptest.

---

## 2026-12-10 (ironbgpd, ironbgp-session: session lines on by default, logging conventions — issue #258)

The daemon now logs each session coming up and going down, and every NOTIFICATION sent or
received, with no `RUST_LOG` set. Before, its default (WARN, ADR-078) logged neither a
session established nor one ended by the peer's Cease, and an OPEN refused before
Established (Bad Peer AS, an unsupported capability) left no line above DEBUG.

- `session established` (INFO) and `session down` (WARN, or INFO when the daemon was asked
  to stop the session) on the target `ironbgpd::session`, with `peer`, `peer_as`,
  `reason`, the NOTIFICATION's `error_code`, `error_subcode` and its names
  (`notification=Cease/Administrative Shutdown`, from RFC 4271 §4.5, RFC 4486 §3 and the
  IANA registries), and what became of the peer's routes. `session down` replaces the two
  `session terminated` lines.
- `NOTIFICATION received` (WARN) and `NOTIFICATION sent` (WARN, INFO for an administrative
  Cease), in every session state, and on a collision candidate's connection
  (`connection="collision_candidate"`).
- Every line from a session's task is in a span `session{peer, peer_as}`.
- The default filter is `warn,ironbgpd::session=info`. `RUST_LOG` still replaces it.
- No INFO line is written per route, per UPDATE or per management call: the per-UPDATE
  summary and the origination calls' lines are DEBUG, so `RUST_LOG=info` is safe at any
  table size.

Conventions (levels, field names, filter recipes) are in the book's new Logging page and
ADR-079. Tests capture the log and check each line's level and fields, the span, every
NOTIFICATION name against the registries, and the filter; each has a negative control.

---

## 2026-12-10 (ironbgpd: per-route origination lines, a timed summary, syslog priorities — issue #258)

The origination API can now log each route it originates or withdraws, as the replaced
speaker did, without making the default log grow with the table:

- `route originated` (`prefix`, `next_hop`, `afi`) and `route withdrawn` (`prefix`, `afi`) at
  DEBUG on the target `ironbgpd::route`, written after the call applied them and off the
  state lock. `RUST_LOG=warn,ironbgpd::session=info,ironbgpd::route=debug` turns them
  on alone. When they are off a batch checks once and copies nothing.
- `originated routes changed` at INFO: routes originated and withdrawn per family since the
  last one, and how many are originated now, at most once every 10 s and only after a
  change. It is in the default filter, now `warn,ironbgpd::session=info,ironbgpd::route=info`.
- When standard output is the journal (`JOURNAL_STREAM`, systemd.exec(5)), each line starts
  with its syslog severity (`<4>` for WARN, RFC 5424 §6.2.1), which journald takes as the
  line's priority, so syslog sees WARN as `warning`. Colour escapes are written only to a
  terminal.

The book's Logging page has the measured cost at 2.9 million routes, the journald rate
limit that would drop most per-route lines, and how to get the log into syslog. ADR-080.

---

## 2026-12-10 (docs: the repository is now dbrucknr/ironbgp — ADR-081)

The repository was renamed. GitHub redirects old repository URLs, but GitHub
Pages does not, so the handbook moved to https://dbrucknr.github.io/ironbgp/
and links to the old address stopped working. Links in the code and
documentation now point to the new repository and handbook. Crate, program and
image names are unchanged for now; they follow in later changes.

---

## 2026-12-10 (all crates, image, lab: operator-facing names renamed to ironbgp — ADR-081, stage 2)

The names an operator or integrator configures, scrapes or calls take the name
`ironbgp`, the second of the three stages in ADR-081. There are no compatibility
aliases: the old names stop working with this change.

What an existing user must change:

- **Container image.** The image is `ghcr.io/dbrucknr/ironbgp`, with the same tags
  (`:latest`, `:vX.Y.Z`, `:vX.Y`, `:sha-<short>`). The old package is no longer
  pushed; images already there stay pullable by tag and digest.
- **Metrics.** Every metric is renamed: the daemon's are `ironbgpd_*` and the session
  library's `ironbgp_session_*`; labels and types are unchanged. The lab's Prometheus
  scrape job is `ironbgpd`. Dashboards, alert and recording rules and queries must
  use the new names. Series stored under the old names are not renamed; a query that
  spans the change needs both names.
- **gRPC.** The protobuf package is `ironbgp.v1`, so every method path is
  `/ironbgp.v1.<Service>/<Method>` (for example
  `/ironbgp.v1.OriginationService/OriginateRoutes`); service, method and message
  names are unchanged, and so is the wire encoding of each message. A client
  generated from the old `.proto` gets `UNIMPLEMENTED` and must be regenerated from
  `proto/ironbgp/v1/management.proto`; `grpcurl` calls must name `ironbgp.v1.…`. The
  `ironbgp-client` crate is updated. The `read_clients` and `write_clients` settings
  are unaffected: they name clients, and the daemon decides which methods are reads.
  The originated-route store keeps the same bytes: the package name is not part of a
  stored message.
- **Environment variables.** The client reads `IRONBGP_ADDRESS`, `IRONBGP_TLS_CA`,
  `IRONBGP_TLS_CERT`, `IRONBGP_TLS_KEY` and `IRONBGP_TLS_SERVER_NAME`. The image's
  health-check port is `IRONBGP_HEALTH_PORT`: a `docker run -e` that moves it must use
  the new name. Test and lab variables follow: `IRONBGP_E2E_*`,
  `IRONBGP_IDLE_ZERO_WINDOW_LIMIT_SECS` and `IRONBGP_SLOW_READ_RATES`, and the
  FIB-table lab script takes `IRONBGPD` and `IRONBGP` for its binaries.
- **Example paths.** The daemon has no built-in file paths, so nothing changes for a
  deployment that keeps its own. The examples in the documentation, the lab and the
  e2e fixtures now use `ironbgpd.toml`, `/etc/ironbgpd.toml`, `/etc/ironbgp/…` and
  `/var/lib/ironbgpd/…`. Moved files: `lab/common/speaker/ironbgpd.toml`,
  `lab/common/speaker/ironbgpd-gr.toml`, `lab/observe/speaker/ironbgpd.toml`,
  `tools/ironbgp-e2e/fixtures/ironbgpd.toml` and `…/mrt-ironbgpd.toml`.
- **Dashboards.** The lab's Grafana dashboards are `ironbgp-flow.json` and
  `ironbgp-lab.json`, titled "ironbgp lab: …", tagged `ironbgp`, in the folder
  "ironbgp lab"; their UIDs are unchanged.
- **Local test images and volumes.** `just e2e-images` and CI tag the test images
  `ironbgp-*-test:latest`; rebuild them before running the e2e tests. The
  `just lint-linux` cache volumes are `ironbgp-linux-cargo` and
  `ironbgp-linux-target-<hash>`; the old volumes can be removed (`docker volume rm`).
  Docker networks the e2e tests create, the FIB-table lab's volumes and the gobgp peer
  group in the e2e fixtures use `ironbgp-` too.
- **Lab records.** `results.json` carries schema `ironbgp-lab.run/1`; records written
  before this change carry version 0 under the previous name and are otherwise the
  same. Nothing that reads them checks the id.

Unchanged in this stage: the FIB journal's on-disk header, the lab's abbreviated
variable, container and topology names, and the prose in the book and READMEs, which
stage 3 renames.

---

## 2026-12-10 (all: no reference to the previous name remains — ADR-081, stage 3)

The last of the three stages in ADR-081. Nothing was deployed or released under the
previous name, so the owner decided the repository keeps no reference to it: the book,
READMEs, crate documentation, ADRs, the changelog and its fragments, results files,
plans, code comments, test names and fixtures all say `ironbgp`. ADR-081 describes the
name clash without naming the other project. The logo is `ironbgp.png`.

What an existing user must change:

- **FIB journal.** Its header is `ironbgp-fib-journal 1`. A journal written before
  this change is refused as "not a route journal", so `ironbgpd` does not start with
  one: delete it (by default `<config file>.fib-journal`). A test pins the header.
- **Originated-route store.** Its header is `IRONBGP-ORIG` and version 1 (14 bytes,
  was 8). A store written before this change is read as damaged: it is moved aside to
  `<path>.corrupt`, a new one is started, and that start has F = 0. A test pins the
  header.
- **Lab variables and names.** The lab's environment variables are `IRONBGP_LAB_*`,
  `IRONBGP_XRD_*` and `IRONBGP_OBS_*` (and the survey knobs `IRONBGP_SURVEY_N`,
  `IRONBGP_GROWING_N`, `IRONBGP_ENVELOPE_*`, `IRONBGP_281_*`). Containerlab labs,
  containers and networks are `ironbgp-*` (`clab-ironbgp-frr-block-router`), run
  names `ironbgp-lab-<time>-<pid>`, the lab exporter's metrics `ironbgp_lab_*`, the
  Grafana dashboard UIDs `ironbgp-observe` and `ironbgp-observe-flow`, and the lab
  routers' route-maps and route-policies `IRONBGP-IN-V4`, `IRONBGP-OUT` and so on.
- **Just.** The recipe that runs the CLI against the dev daemon is `just ironbgp …`.
- **Client library.** `ironbgp-client` no longer has a deprecated alias of
  `IronbgpClient` under the previous name; use `IronbgpClient`.

---

## 2026-12-10 (all crates: crates and programs renamed to ironbgp — ADR-081, stage 1)

The crates and programs take the name `ironbgp`, the first of the three stages in
ADR-081. The previous name belongs to an unrelated BGP project.

What an existing user must change:

- **Programs.** The daemon is `ironbgpd`, the CLI `ironbgp`, and the tool binaries
  `ironbgp-lab` and `ironbgp-mrt`. Scripts, service definitions and process monitors
  that name a binary (`ExecStart=`, `pgrep`, procmon's `--comm`) need the new name.
  Release archives are `ironbgpd-<tag>-<target>.tar.gz` and
  `ironbgp-<tag>-<target>.tar.gz`. The container image's entrypoint is `ironbgpd`.
- **Cargo.** Package names are `ironbgp-*` (`cargo run -p ironbgpd`, `cargo run -p ironbgp`,
  `cargo test -p ironbgp-session`) and crate paths are `ironbgp_*` (`use ironbgp_types::…`).
  Directories moved to match: `crates/ironbgpd`, `crates/ironbgp`, `crates/ironbgp-*`,
  `tools/ironbgp-*`. The e2e image built from this repository is tagged
  `ironbgp-e2e:latest`, from `tools/ironbgp-e2e/Dockerfile.ironbgpd`; rebuild it before
  running a lab or the e2e tests.
- **Log targets.** Tracing targets follow the crate names, so `RUST_LOG` directives
  must name `ironbgpd::session`, `ironbgpd::route`, `ironbgpd` and `ironbgp_session`;
  a directive with an old name matches nothing. The default filter is
  `warn,ironbgpd::session=info,ironbgpd::route=info`.
- **Client library.** The client is the `ironbgp-client` package, imported as
  `ironbgp_client`, and its client type is `IronbgpClient`. A project that depends on
  this repository by git must name the new package (`ironbgp-client = { git = … }`, or
  `package = "ironbgp-client"` to keep its own dependency key). Publishing
  `ironbgp-client` is a separate, manual step (`crates/ironbgp-client/RELEASING.md`).

Unchanged in this stage: metric names, the gRPC package, configuration and state file
names, environment variables, the container image name and the Prometheus job names.
Stage 2 renames those.

---

## 2026-12-10 (tests: a harness port retry puts the originated-route store back — ADR-073 tests)

`forwarding_state_after_crash.rs` failed now and then, more often beside another test
process: "first start: left [true, true], right [false, false]". When `Site::start` gives
up on a daemon start because a port it chose was taken, that start has already read the
originated-route store and begun a new one (after a first start, or a damaged or
unreadable store). The retry read that new store intact and set the Forwarding State
bit the test expected clear. The daemon did what ADR-073 says; the retry was not the
start the test asked for. This is #455's defect for the planned-restart record, on the
store. The harness now puts the store back as it was before a failed attempt
(`StoreBeforeStart`). Two tests force the retry with a held management port:
`a_first_start_claims_nothing_after_a_harness_port_retry` and
`a_damaged_store_claims_nothing_after_a_harness_port_retry`. Both fail without the fix.
`a_damaged_store_claims_nothing` now checks `/readyz` unconditionally. TESTING_LESSONS.md
entry 18.

---

## 2026-12-10 (docs: the handbook, ARCHITECTURE.md and code comments agree with the code; Graceful Restart and restart chapters written — #490)

Documentation and comments only; no behaviour changes.

- The handbook's two restart stubs are written in full. "Graceful Restart and
  End-of-RIB" explains the R, F and N bits, Hard Reset, stale routes and
  End-of-RIB for newcomers, then quotes RFC 4724 and RFC 8538 (re-read from
  rfc-editor.org) clause by clause and links the tests for each behaviour.
  "Restart and persistence" follows a `withdraw` stop, a `retain` stop and a
  crash through the next start: what survives, the F bit and when it is 1
  (ADR-027, ADR-073's definition of *preserved*), the replay hold and
  End-of-RIB (ADR-062), and the originated-route store, with a pointer to #501.
- ARCHITECTURE.md's inbound route path is redrawn from the code:
  `on_route_update` → `apply_update` → `process_update` (not the test-only
  `handle_update`), `select_best_among`, the full decision order, the import
  pipeline in `daemon/import.rs`, and the forwarder in
  `daemon/event_loop/forward.rs`.
- The `shutdown_mode` rustdoc no longer says a Cease is sent "in either mode":
  `retain` closes a Graceful Restart peer without "N" with no NOTIFICATION
  (ADR-026).
- Comments: `process_update` handles IPv6 too; the max-prefix comment says a
  withdrawal in the over-limit UPDATE still takes effect; the `metrics.rs`
  header lists the real `sessions_terminated_total` reasons; the FSM's
  connect-retry constant says the transport uses `connect_retry_time` instead.
- `management.proto`: `EXPORT_SUPPRESSION_NO_LOCAL_IPV6` describes ADR-076's
  session-address rule, and `OriginateRouteResponse` says why it stays
  `EPHEMERAL` with the originated-route store. Tutorial §5 likewise.
- `deploy/health.md` lists every reason code, `ironbgpd_bgp_ipv6_next_hop_missing`,
  and which series do not exist from the start. `how/route-lifecycle.md` adds
  the originated-route store and the 16-UPDATE session queue.

---

## 2026-12-09 (ironbgp-session, ironbgpd: a withdraw stop waits for its peers until just before the deadline, and exits 3 when one may not have read its Cease — ADR-075, follows #344)

In an IOS-XR lab run at about 2.9M routes, one `withdraw` stop in three left the router
holding our routes as stale until its restart timer ended. The daemon had written the Cease
and was draining the connection until the router ended its side, but stopped at half of
`shutdown_deadline` (2.5 s by default, and never more than the session's 5 s close deadline,
however large the deadline). Closed while the router could still send, the connection was
reset by the router's next segment (RFC 9293 §3.6.1, SHLD-3); a reset makes the router's TCP
flush what it had not read (§3.10.7.4), and without the Cease RFC 4724 §4.2 has it keep our
routes as stale. The daemon logged the expiry and counted it, and exited 0.

Now a stop holds every close drain until 250 ms before `shutdown_deadline` (never before the
sessions' half), and waits for them beside the kernel step, so a stop whose peers end their
side is no slower and none takes longer than the deadline. At expiry the connection is read
once more before it is closed, so that the close itself is not a reset. A `withdraw` stop that
did everything else but has a peer that had not ended its side exits **3**; `1` still takes
precedence, and `retain` stops are unaffected. The WARN lines and
`ironbgp_session_close_drain_expired_total` stay. Removing a peer at runtime keeps the 5 s
close deadline. The exit status is proposed, pending the owner's veto: one match arm reverts it.

`shutdown_deadline` is now the setting for a slow peer; keep `TimeoutStopSec` (or a container
runtime's stop timeout) above it. The time the target router takes at full table is an open
gate in PRODUCTION_READINESS.md.

Tests: `ironbgp-session` `close_drain_no_reset` (a KEEPALIVE during the drain is read and
acknowledged and the close sends no reset; control: data after a drain gave up is reset);
`shutdown_drain_tests` (the held deadline, past the close deadline, the counter, a drain
expired before the stop not counted); `coordinator` and `bootstrap::exit_code_tests`;
`tests/shutdown.rs` `withdraw_stop_exits_3_*` (fails before the change: exit 0),
`withdraw_stop_exits_0_when_the_peer_speaks_during_the_drain_then_ends_its_side`,
`retain_stop_exits_0_*`.

---

## 2026-12-09 (ironbgpd: an IPv6 next hop of ours is the session's own address; a session with none is reported — issue #309, ADR-076)

Where the daemon sends its own address as an IPv6 next hop (toward an eBGP
peer, under `next_hop_self`, and for a route originated with `""` or `::`),
every session was sent the single `[daemon] local_ipv6`, never its own local
address, so with several IPv6 sessions on different subnets at most one got an
address on its link. RFC 4271 §5.1.3's default is "the IP address of the
interface that the speaker uses to establish the BGP connection", and RFC 4760
§3 applies that rule to `MP_REACH_NLRI`. A session over IPv6 is now sent its
own local address; `local_ipv6` is the address for sessions that have none of
their own (over IPv4, or with a link-local local address, which RFC 2545 §3
does not let stand alone). An IPv4 route over an IPv6 session still carries
the router ID: RFC 8950's Extended Next Hop Encoding is not negotiated.

**Behaviour change:** with `local_ipv6` set, an IPv6 session is now sent its
own local address instead of `local_ipv6`.

A session that negotiates IPv6 unicast with neither address was sent no IPv6
route that needed one, silently. It now logs a WARN when it comes up and sets
the new gauge `ironbgpd_bgp_ipv6_next_hop_missing{peer}` to 1 until it
ends. One rule (`RibSnapshot::own_next_hop_v4`/`_v6`) now serves every send
path, the `EXACT` next-hop check and the export readback.

Tests: `daemon/session_next_hop_tests.rs` (two IPv6 sessions on different
subnets, one over IPv4 and one link-local; a change, the initial table and an
origination, with and without `local_ipv6`; the gauge; the rule for each kind
of session address). Link-local next hops beside the global one remain #384.

---

## 2026-12-09 (ironbgp-rpki, ironbgpd: an RTR answer may stage at most `max_answer_records` records — issue #413, ADR-077)

An RTR cache that kept sending distinct Prefix PDUs and never sent End of
Data grew the client's staged records, and its memory, without limit: the
response deadline (ADR-029) bounds silence, and every PDU is progress. One
answer may now stage at most `RtrConfig::max_answer_records` records (the
distinct records of a full load, or the distinct records an update mentions;
default 2 000 000, about 1.9 times the 1 045 005 unique VRPs the global RPKI
held on 2026-12-09). `ironbgpd` sets it with `[daemon.rpki]
max_answer_records`. The record past the bound refuses the answer: the client
sends Error Report 1 "Internal Error" with no PDU copied (RFC 8210 §12: "ran
out of memory"; §5.11: a generic error's Erroneous PDU field "MUST be empty")
and drops the session. Nothing of that answer is published. The completed
data and its serial stay, and still expire at the deadline their own End of
Data set (§6). `status().last_error` names the bound. A staged record
measured about 223 bytes in a full load and 69 in an update (release build,
x86_64 Linux), so the default bounds an answer in flight at about 450 MB.

An answer that reaches three quarters of the bound (1 500 000 at the
default) logs one WARN, giving the room left and the setting to raise; the
next answer to reach it warns again. `status().largest_answer_records` holds
the most records one answer has staged since the client started (completed
answers, and an unfinished one at the warning and at its refusal), beside
`status().max_answer_records`. `ironbgpd` publishes them as the gauges
`ironbgpd_rpki_answer_records` and `ironbgpd_rpki_answer_records_limit`,
refreshed each heartbeat, and `GetRpkiStatus` returns them in the new fields
`largest_answer_records` (8) and `max_answer_records` (9).

Tests: `regression_tests/answer_bound.rs` (a full load and an update past the
bound are refused, and the update's refusal does not extend the data's expiry;
an answer of exactly the bound commits; a record repeated in an update counts
once; reaching three quarters of the bound warns once per answer, and an
answer just below it does not), `config::tests::rpki_answer_bound_defaults_and_refuses_zero`,
the gauge tests in `daemon::tests::rpki_rov` and
`grpc::tests::get_rpki_status_reports_the_answer_size_and_its_bound`.

---

## 2026-12-09 (ironbgpd: RFC 8538 §4's Graceful Cease tested through the real binary; the GR helper log line names its reason — issue #360)

No test ran the real `ironbgpd` through RFC 8538 §4's non-Hard-Reset
NOTIFICATION path, and none timed the removal that follows it. The FRR stop
test covers RFC 4724 §4.2's TCP-loss path instead, because FRR 10.7.1 sends
no NOTIFICATION on stop. `tests/gr_notification.rs` now drives the binary
with a scripted peer on loopback. With the "N" bit in both OPENs (read from
the daemon's OPEN on the wire), a Cease / Other Configuration Change is
counted `ironbgpd_bgp_sessions_terminated_total{reason="notification"}`,
the peer's route stays in the Loc-RIB, and it goes no earlier than the
peer's Restart Time after the NOTIFICATION, and within a bound after it
(RFC 8538 §4, RFC 4724 §4.2). The controls use the same harness and route:
without the peer's "N" bit the same Cease removes the route at once (RFC 4724
§4); a Hard Reset does too, with the bit (RFC 8538 §3.2); and a TCP close
with no NOTIFICATION retains the route but is counted `unclean`, so the
counter, not retention, shows which branch ran.

The log line for entering Graceful Restart helper mode said "session
terminated uncleanly" for a NOTIFICATION with "N" as well. It now reads
"session terminated — entering GR helper mode", with a `reason` field that
uses the counter's labels (`unclean`, `notification`, ...). The e2e matcher
follows it.

---

## 2026-12-09 (ironbgp-session: a NOTIFICATION received in OpenSent is answered with an FSM Error — issue #391)

RFC 4271 §8.2.2 tells two received NOTIFICATIONs apart in OpenSent. A
version error (Event 24, `NotifMsgVerErr`) drops the connection and goes
Idle with no reply. Any other NOTIFICATION (Event 25, `NotifMsg`) is one of
"any other event (Events 9, 11-13, 20, 25-28)", to which the local system
"sends the NOTIFICATION with the Error Code Finite State Machine Error".
The session closed on both without a reply, on its own connection and on a
collision candidate that had our OPEN. It now sends FSM Error, RFC 6608 §4
subcode 1 ("Receive Unexpected Message in OpenSent State"), Data 3, for
Event 25, and still nothing for Event 24. OpenConfirm and Established send
nothing for either, as before. RFC 4271 §6.4 bars only reporting an error
in the received NOTIFICATION, so a malformed one still gets no reply. The
peer closes after its NOTIFICATION, so in practice the reply is seldom read.

`fsm/notification_received_tests.rs` covers every state that can read a
NOTIFICATION; `open_sent_answers_a_notification_by_its_rfc_4271_event` and
`candidate_that_sends_a_notification_in_place_of_its_open` check the bytes
on a real connection. The Event 25 tests fail without the fix; the Event 24
tests fail when a version error is treated as Event 25.

---

## 2026-12-09 (docs: "Learn ironbgp", a guided course)

A new part of the handbook, placed after "Start here": eleven short chapters
that lead a newcomer from what BGP is to running ironbgpd against FRR in
the containerlab tutorial. Each chapter opens with a TL;DR and its goals,
tours the code that implements each behaviour (file and function named, RFC
section cited), and ends with exercises and three self-checks. Chapter 0
offers an operator route and a contributor route. Six labs follow, from a
first session to back-pressure and failure drills; those not yet run end to
end say so at the top. The front page and
"Start here" link to it, and the glossary gains the terms the course uses.

---

## 2026-12-09 (ironbgpd: with `RUST_LOG` unset the daemon logs WARN and above — issue #489, ADR-078)

The daemon built its log filter with `EnvFilter::from_default_env()`, which
enables ERROR only when `RUST_LOG` is unset or empty. Every WARN an operator
is meant to act on was therefore discarded by default: an unconfirmed
NOTIFICATION delivery at a `withdraw` stop (ADR-075), a missing IPv6 next hop
(ADR-076), an RTR answer near its bound (ADR-077), close-drain expiry, and a
start's configuration warnings. The default is now WARN. A `RUST_LOG` that
names a directive still replaces it.

WARN and not INFO because some INFO lines are written once per received
UPDATE and once per single-route management call, so their number grows with
the table and with what the peer and the controller send (ADR-078). The deploy
and health pages document the default and what `RUST_LOG=info` adds.

`tests/default_log_level.rs` runs the binary with `RUST_LOG` removed and
empty, and asserts that a configuration warning is logged at WARN and an INFO
line is not; it fails on the previous filter. With `RUST_LOG=error` the
warning is not logged, and with `RUST_LOG=info` the INFO line is.

---

## 2026-12-09 (ironbgp: output into a closed pipe ends quietly — issue #432)

`ironbgp route list | head` printed "failed printing to stdout: Broken
pipe" and exited 101 once `head` had its lines: Rust ignores `SIGPIPE`, so
the write failed with `EPIPE` and `println!` panicked. The CLI now writes
its output through `outln!` (`crates/ironbgp/src/stdout.rs`), which
treats a closed pipe as the end of the output and exits with status 0 and
nothing on standard error. The status is 0, not the 141 of a process killed by
`SIGPIPE`, because the reader had what it wanted and a `set -o pipefail`
script should not fail. Restoring `SIGPIPE` would also need `unsafe`, which
the workspace forbids. Any other write error is reported on standard
error, and the CLI exits 1.

`tests/closed_pipe.rs` runs the binary against an in-process server
(`ironbgp_client::test_server::spawn_gated_route_server`, `test-util`)
that answers only after the test has closed the pipe's read end, so the
first line is already a write into a closed pipe, whatever a pipe holds. It
covers `route list` and `watch routes` (an endless stream). Both exited 101
before the fix.

---

## 2026-12-08 (lab: restarts and session resets judged at Cisco XRd — issue #283)

`lab/xrd-restart` stops and starts ironbgpd against XRd vRouter with
Graceful Restart on both sides (SIGTERM with `shutdown_mode` `withdraw` and
`retain`, SIGKILL, a planned restart with `forwarding_state_after_restart`,
and a controller slower than `replay_timeout` after a crash and after a
planned restart), or resets the session from the router (`clear bgp`, with
and without `graceful`), and judges from the router alone what it did with
the routes. Each run withdraws one block and adds one inside the outage. The
verdicts: whether the table was short at any poll of XR's RIB or CEF, and
when (before or after the session returned); which routes XR installed again
(a census of every BGP route's RIB age, and 200 sampled `Installed` and
`Updated` times); End-of-RIB received after `CompleteReplay`; and the router
ending with exactly the desired set. XR's BGP trace records when it marked
the routes stale and how many it purged. Five negative controls (a short
replay, an obsolete block replayed, no `CompleteReplay`, one route flapped,
a tenth of the table withdrawn for 5 s) each stop the run on the check they
break; `test_restart.py` (`cargo test -p ironbgp-lab --test xrd_restart`)
checks the verdict logic.

Findings on XRd vRouter 25.2 at 100k, 1M and 2.9M routes, all matching
RFC 4724 §4 and §4.2 except as noted: `withdraw` and a hard `clear bgp`
flush the routes at the stop; a planned restart (F = 1), the same with a
slow controller, and `clear bgp ... graceful` keep the whole table with no
route installed again, and remove only the withdrawn block, at End-of-RIB.
With F = 0 (SIGKILL, or `retain` without `forwarding_state_after_restart`)
XR does not purge the stale routes at once but in a tree walk a short fixed
delay after the session is up, removing only what the replay has not yet
re-sent: part of the table at 100k (none of it in the `sigterm-retain` run,
whose whole replay and End-of-RIB came first), most of it at 1M and 2.9M.
This explains why an earlier test lost nothing after a crash at
100,000 routes; that does not hold at 1M or 2.9M.

---

## 2026-12-08 (ironbgpd: opt-in Forwarding State bit after a crash, backed by a durable originated-route store — ADR-073, issue #282)

After a crash the first OPEN had the Forwarding State bit clear, so a Graceful
Restart router removed every block it had kept for us as the session returned
(RFC 4724 §4.2). The new opt-in `[daemon] forwarding_state_after_crash`
(default off; same conditions as `forwarding_state_after_restart`) writes
every accepted origination and withdrawal to an originated-route store
(`originated_route_store`, default `<config>.originated`), flushed: an
origination before it is applied, a withdrawal after, so the store never lacks
a route the daemon originates. A start that reads the store back intact, before any session, sets F
for IPv4 and IPv6 unicast: the routes this speaker had originated were
preserved (RFC 4724 §§3, 4.1). The stored routes are not advertised; the
controller still replays, and End-of-RIB still waits for `CompleteReplay`
(ADR-062), which also drops the previous process's part of the store. A
missing, damaged or unreadable store, or one a failed write invalidated, gives
F = 0 and a log line; damage and failures are degraded reasons on `/readyz`
(`originated_store_corrupt`, `originated_store_unusable`,
`originated_store_failed`). A write failure never refuses the change.

Tests: `originated_store_tests` (every start outcome, torn tails, each kind of
damage, a full disk, a crash during compaction, a model of compaction),
`tests/forwarding_state_after_crash.rs` (SIGKILL of the real binary, F at a
loopback peer for each branch), the F decision for every combination, and
validation. The negative controls are listed in ADR-073.

---

## 2026-12-08 (ironbgp-client 0.2.0: prefixes compare by value, paged originated readback, `get_export_status` on the trait — ADR-070)

`Prefix` compared its text, so `10.0.0.1/8` and `10.0.0.0/8`, or two spellings of one
IPv6 prefix, were different values, though RFC 4271 §4.3 says "the value of the
trailing bits is irrelevant" and the daemon already treats them as one destination.
Parsing now clears the host bits and writes IPv6 as RFC 5952 §4 recommends, so
equality, hashing and ordering compare destinations; comparing with a string parses
it. `Prefix::network()` replaces `address()`, which is deprecated (ADR-070).

`DaemonClient` gains `get_export_status` (until now only on `IronbgpClient`) and
`originated_routes_page`, so a test fake can answer both. `OriginatedPages` reads the
originated routes a page at a time from one daemon process, through any
`DaemonClient`, so a controller need not hold the whole table; `originated_routes()`
now reads through it and is otherwise unchanged.

The crate is versioned 0.2.0 for crates.io, with its own `CHANGELOG.md` (every breaking
change since 0.1.0, and how to upgrade) and `RELEASING.md` (bump, dry run, publish,
tag, and moving a downstream project from a git pin). `ironbgp-credentials` gains
the metadata to be published first. Tests: unit tests for IPv4 host bits and IPv6
spellings in `prefix.rs`; `tests/fake_client.rs` drives `get_export_status` and the
paged reader through a fake written against the public API (page count, page bound,
restart between pages, retry after an error). Each was checked against a mutant that
breaks the code it protects.

The workspace and `ironbgp-client` `authors` metadata is now the name alone, with
no email address, so the published packages carry none.

---

## 2026-12-08 (ironbgpd: no hold grows a table of the table's size; teardown and flush bounded — ADR-071)

A hash table that ran out of room moved every entry into a new one in the
insert that found it full. At 3M routes that was a 62 ms hold for the
Loc-RIB, and 1.7 s when eight peers' tables grew in the same management
batch hold. The tables that grow to the size of the table (the Loc-RIB,
each Adj-RIB-In and Adj-RIB-Out, each session's queue of changes, and each
peer's MRAI stamps) are now extendible hash tables: a directory of small
segments, of which a full one is split in two. No insert moves or allocates
more than one segment, whatever the size of the table. The Adj-RIB-Out is no
longer reserved for the whole table when a dump starts.

A session's teardown looked at every prefix of the Loc-RIB for the peer's
routes: 50–55 ms per peer at 3M routes, even for a peer that had sent
nothing. It now looks only where the peer's Adj-RIB-In says its routes are,
and not at all for a peer with none. The peer's Adj-RIB-In, MRAI stamps and
outbound queue are freed off the state lock.

An event batch's flush pumped each session with buffered decisions for a
hold's budget of its own, so eight sessions pumped for eight. They now share
one, and a session the budget does not reach gets a turn of its own.

Segments are allocated and freed as tables grow, and jemalloc returned freed
pages to the kernel inline, in whichever lock hold allocated next (up to
28.5 ms of system time in one hold at 8 receivers). The daemon's allocator now
purges on background threads (`tikv-jemallocator` feature
`background_threads`). At 3M routes, 1 and 8 receivers, every pump hold is
now at most 2.33 ms, and every management batch hold 2.46 ms (1.8 s before).
The phases take 5–14 % longer.

Still unbounded: the teardown of a peer that sent N routes withdraws them in
one hold, O(N) (out of the first deployment's profile, where peers send
nothing).

---

## 2026-12-07 (ironbgpd: pump holds end within their time; a dump's UPDATEs go out full — ADR-068)

In a release build the pump's lock holds ran past their 2 ms budget (p99
2.06–2.15 ms, 1.8–5.1 % of holds past 2.05 ms): the clock was read every 64
units of work and only ended a hold once the time had passed, and a window's
attribute grouping ran unpaced after the last reading. Now every kind of work
is paced (walk visits; each decision, its Adj-RIB-Out lookup and its attribute
encoding; each UPDATE handed over), the clock is read every 16 units, and each
reading predicts the next so a hold stops before its time. Pump hold p99 is
now 1.99–2.02 ms and 0.01–0.05 % of holds pass 2.05 ms, by up to 0.35 ms; each
such hold examined was the kernel's (page faults on first writes to the
Adj-RIB-Out, interrupts, or the thread descheduled).

A dump's UPDATEs carried 623–678 prefixes where 813 fit, because each hold
flushed its last, part-filled UPDATE. A new flush rule holds that UPDATE back
for the next hold to fill, but never a later change, never the oldest pending
prefix, never past the walk's end or ahead of End-of-RIB; and the walk marks
only what its hold can then send in whole UPDATEs, so nothing marked waits for
a later hold with its entries out of the cache. UPDATEs fall 17–20 % for a
dump of 1M or 3M routes and 38 % with changes during it. At 3M routes to 8
receivers the send takes 1.5–6 % longer (a quarter more, shorter holds, and
dearer Loc-RIB lookups in the walk); at 1M routes or one receiver, no longer.

`outbound_packing_tests` decodes every UPDATE of a dump (with changes, and
with RFC 8654 Extended Messages) and checks it against RFC 4271 §4.3's layout,
the size limit, no repeated prefix, the peer's final table and End-of-RIB's
place; it counts UPDATEs against the fewest the layout allows, the work done
between clock readings, the prefixes built twice and what a pump leaves walked
but unsent. Each check has a mutant that fails it.

---

## 2026-12-07 (lab: Cisco XRd vRouter, full-table absorb and urgent-route latency — issue #287)

`lab/xrd/` peers two release-build ironbgpd speakers with Cisco XRd vRouter
and measures the router: how long IOS XR takes to hold a full IPv4 table in
BGP, its RIB and CEF; how long an urgent route takes to be installed while it
does, on the table's own session and on a second session; and the router
container's CPU and memory. Every observation is read from the router: its
counts, its own RIB `Installed` and CEF `Updated` timestamps, and its cgroup.
`measure.py idle --control no-community|late-clock` are the negative
controls for the route oracle and the time-order check.

The figures are not published. The finding, on the release tested: routes
sent during a full-table load were installed in the router's FIB only after
the whole table, and a second session did not give them a separate lane.
Anyone with their own XRd licence can reproduce the measurements with the
lab.

XRd is licensed by Cisco and is not part of the repository: the lab takes
the image from `IRONBGP_LAB_ROUTER_IMAGE`, with no default, and its README says
how to obtain and verify it and how to set up the host (hugepages, inotify,
hyperthreaded CPUs, Cisco's `host-check`). vRouter accepts data ports only as
PCI devices, so the sessions run over XR's management interface, and nothing
here measures forwarding. containerlab's `cisco_xrd` kind, documented for
Control Plane only, deploys vRouter with two environment overrides that the
README describes.

---

## 2026-12-07 (ironbgp-session, ironbgp-sys: the Send Hold Timer counts what the peer acknowledged — issue #204)

**Behaviour change, Linux: a peer that stops reading is now closed within 9/8 of
the `SendHoldTime` of the last message its TCP took, even on an idle session.**
The RFC 9687 `SendHoldTimer` counted a message as sent when the local socket
accepted it. Behind a peer's zero receive window the socket kept accepting
KEEPALIVEs, 64 KiB of them (`TCP_NOTSENT_LOWAT`), and each restarted the timer:
about 28.7 hours at a 90 s `HoldTime` before the timer even started. RFC 9687
§4.1 drops the connection "because no BGP messages can be transmitted to its
peer", and §3 says a zero window stops a KEEPALIVE crossing "the network
socket". So a message now counts once the peer's TCP has acknowledged its last
byte (`SIOCOUTQ`, read after every write, at the deadline, and every eighth of
the `SendHoldTime` while a message is outstanding). Expiry goes the same way as
before: error log, `reason="send_hold_timer_expired"`, NOTIFICATION not waited
for, connection aborted. ADR-067.

Measured over loopback with a 4 s `SendHoldTime`: an idle session behind a
closed window, closed 4.0 s after the peer's last whole message (before: not in
30 s). With KEEPALIVEs alone at one a second it closed 58.2 s after going idle,
against 3,516 s before. A slow peer
that still reads is closed only if it completes no message for the
`SendHoldTime`: the boundary is about one message per `SendHoldTime`, measured
at 964–1,050 B/s for 4 KB UPDATEs against 1,007 predicted, 8.5 B/s at the
default 480 s. Before, in the same setup, a peer reading 5.7 KB/s was closed.

Until a peer's receive buffer fills, its TCP acknowledges what it is sent
whether or not BGP reads it; that is transmission by §4.1 and cannot be told
apart from a slow reader. macOS and other systems still count a written message
as sent (`TODO.md`).

Tests: `tests/send_hold_zero_window.rs` drives a real peer that stops reading
(fails without the fix) and a slow reader that must stay up, judged by the
peer's own record of when its TCP took each message; unit tests of the session's
looks against a mock that acknowledges on command; a property of the sink's
accounting against a model; `ironbgp-sys::send_queue` on real sockets. Each
verdict was checked against a mutant.

---

## 2026-12-06 (docs: measured pump and re-send figures in the flow model)

The flow model's "Measured" column now gives, for 3M IPv4 routes to one BIRD
receiver, how long the pump held the state lock during a first send (94–96 %
of it: the pump is the narrow stage) and its hold sizes. It also corrects the
re-send figure. A re-send takes 11.6–12.5 s only under the capacity harness's
default change load, which keeps BIRD busy; with about 8 changes per re-send
it takes 3.1–3.4 s, about as long as a first send. The old text said the slow
re-send went to a receiver that already held the routes; the receiver had
cleared its table first. A new "Measured 2026-12-06" section gives the
commands and all three runs of each.

The observe lab's documented build now passes `--build-arg
CARGO_PROFILE=release`. Before, it built the Dockerfile's debug default, so
the flow diagram's evidence (pump busy up to 98.6 %, pump hold p99 6.5 ms and
14.9 ms) described a debug build, not the daemon. `lab/observe/FLOW-DIAGRAM.md`
now says so and gives release-build figures: pump hold p99 2.06–2.09 ms,
longest 2.42 ms. `scripts/check-docs.py` (CI's Book job) fails if the lab's
build line loses the release profile.

---

## 2026-12-06 (docs: three more testing lessons)

`TESTING_LESSONS.md` adds three entries:
- 13: a wall-clock bound in a fairness test failed in CI because of CPU starvation on an async worker, not lock order (#469).
- 14: pump figures came from a debug build (#465, #470).
- 15: a replay barrier missed work queued through other structures, and its first fix added a livelock (#467).

---

## 2026-12-06 (ironbgpd, ironbgp-session, ironbgp-sys: per-peer session TTL, eBGP multihop and RFC 5082 GTSM — issue #338)

**Behaviour change: an eBGP session now sends at TTL 1 by default.** Before, no
socket option set a session's IP TTL, so every session used the operating
system's default (usually 64) and an eBGP peer several router hops away
connected without any setting. Such a peer now needs `ebgp_multihop` set to at
least its distance in hops, or the session never connects. Directly connected
peers, including those across a bridge or container network, are one hop and
are unaffected. iBGP sessions keep the OS default. ADR-065 gives the reasons.

New `[[peers]]` settings:

- `ebgp_multihop = n` (1 to 255): send with TTL `n`. Refused on an iBGP peer.
- `ttl_security_hops = h` (1 to 254): RFC 5082 GTSM. Send at TTL 255 and have the
  kernel drop every segment from the peer below `256 − h` (`IP_MINTTL`,
  `IPV6_MINHOPCOUNT`). Off by default (RFC 5082 §3). Linux only; elsewhere the
  configuration is refused.

The two cannot be combined (RFC 5082 §3 sends GTSM at 255). Both apply to IPv4
and IPv6, on the outbound socket before `connect()` and on an accepted
connection before it is used. The BGP listening socket now sends at TTL 255, so
the SYN-ACK reaches a GTSM peer; an accepted connection then takes its
session's own TTL, so a passive iBGP session goes back to the OS default. Not checked: the handshake of a connection the
peer opens, and anything that arrives before its session takes the connection,
because Linux keeps one minimum per listening socket. Peers added with
`AddPeer` get the defaults.

Tests read the options back from the kernel on the dialled and the accepted
socket, and drive GTSM on the wire over loopback: a segment one hop too far is
dropped and its retransmission at 255 is accepted, and a listener requiring 255
never sees a SYN at TTL 1. `ironbgpd check` refuses each invalid setting by
name. `lab/ceos-multihop` runs the session through a router hop against Arista
cEOS, with a negative control for each verdict.

---

## 2026-12-06 (ironbgpd: End-of-RIB waits for `CompleteReplay`, not the replay timeout — issue #282)

With `replay_timeout` set, a replay that outlasted the timeout got End-of-RIB after a partial
table: the timeout started the sessions, and each initial walk then ended in End-of-RIB over what
had been replayed so far. RFC 4724 §4.2 has a Graceful Restart peer that kept our routes (F set,
as after a planned restart with `forwarding_state_after_restart`, or on a reconnect within the
process) "immediately remove any routes from the peer that are still marked as stale" at
End-of-RIB, so every block the controller had yet to replay was lifted. Whether it happened
depended on the timeout being longer than the replay.

Now End-of-RIB is never sent for an originated table the controller has not declared complete
(ADR-062). The timeout only starts the sessions, which carry what has been replayed and the rest
as it comes; End-of-RIB goes on every session when `CompleteReplay` is called, however late
(it still answers `TIMED_OUT`), after every route accepted before the call, however far behind
a slow peer is: the call sets a barrier on everything each session owes, whether queued as a change, queued by a walk, or still owed by a policy re-evaluation under way. A controller that never calls it gets no End-of-RIB from that
process: a peer keeps what it retained up to its own stale timer (RFC 8538 §4.1). The wait is
visible as `ironbgpd_replay_incomplete` and `ironbgpd_replay_incomplete_seconds`, and after
the timeout as `replay_incomplete`, degraded, on `/readyz`. `replay_timeout = 0` is unchanged.

Tests: `replay_gate.rs` (a 2,000-route replay paced to outlast the timeout; a late
`CompleteReplay`; none at all), `forwarding_state_after_restart.rs` (F set after a planned
restart, replay slower than the timeout), `replay_end_of_rib_tests.rs`, `replay_tests.rs` (a day
past the timeout on a paused clock), `end_of_rib_follows_every_route_accepted_before_complete_replay`
(a peer that is not reading while 20,000 large routes queue), `end_of_rib_follows_a_replay_queued_by_a_policy_reevaluation`, and the gate and queue unit tests,
including a randomized one for the barrier. Each integration test
fails on the previous `main` at its End-of-RIB assertion.

---

## 2026-12-06 (ironbgpd tests: keep the planned-restart record across a harness port retry — issue #455)

The planned-restart tests in `forwarding_state_after_restart.rs` sometimes
saw F = 0 where they expected F = 1 (about 3% of iterations when the whole
file ran under stress). The daemon removes the planned-restart record before
it binds its listeners, so that a record serves one start or none (ADR-027).
When a concurrent test took a port the harness had chosen, `Site::start`
started the daemon again on other ports, and that second start found no
record and correctly claimed nothing. The daemon was right; the harness's
retry was not invisible to the test.

`Site::start` now keeps a copy of the record (a regular file only, with its
contents, modification time and permissions) before each attempt, and puts
it back after an attempt given up on for a taken port, if the path is then
empty. The failed attempt never opened a session, so this is what an
operator re-running the planned restart would do. Daemon behaviour is
unchanged.

`a_planned_restart_survives_a_harness_port_retry` forces the conflict by
offering a held management port and asserts F = 1; its control,
`a_port_retry_without_the_record_put_back_claims_nothing`, turns the copy
off and sees F = 0.

---

## 2026-12-06 (ironbgpd: an origination batch is applied in bounded holds, so a single change is not held up by it — ADR-064, part of #281)

`OriginateRoutes` and `WithdrawOriginatedRoutes` applied a whole batch, up to
4 MiB of entries (about 144,000 routes), in one hold of the state lock. A
single change made meanwhile, such as a block, waited for all of it: 147 ms
during a batch of the largest size in a release build, 28 ms during one of
1 MiB.

- A batch is now checked whole, then applied in request order in holds of at
  most 4,096 entries or 2 ms, like the outbound walk (ADR-022). The lock is
  first come, first served, so a single change waits for one hold of a batch,
  whatever its size: at most 13.9–15.9 ms during a batch of the largest size,
  3.4–4.5 ms during one of 1 MiB (three runs each).
- The `EXACT` next-hop check of a batch runs in holds of the read lock with
  the same limits (`grpc_originate_batch_check`), and still refuses the whole
  batch before any entry is applied.
- **Behaviour change:** a batch is no longer atomic to readers. A listing, a
  `WatchRoutes` stream or a peer can see its first entries before the rest,
  and a concurrent change to a prefix the batch also names is replaced by the
  batch's entry or replaces it, whichever is applied later. An answered batch
  is applied whole. A cancelled call may have applied its first entries and
  no others. A batch under way when the daemon begins to shut down stops and
  fails with `UNAVAILABLE`, naming how many of its first entries were
  applied.
- **A refusal reaches the client.** A refused origination request is answered
  with a message of at most 1 KiB: the number of problems, the first that
  fit, and how many are not shown. Before, a 4 MiB batch of conflicting
  entries was refused with a message of megabytes, and a tonic client got
  `RESOURCE_EXHAUSTED` ("h2 protocol error") instead of `INVALID_ARGUMENT`.
- Parsing and checking a batch runs on the blocking pool, not on an async
  worker. For a 4 MiB batch in a debug build that is some 600 ms of CPU. On a
  worker, that time could hold up a single change on the same worker before
  it ever asked for the lock.
- Each hold is one sample of `ironbgpd_state_lock_hold_seconds{kind}`
  (`grpc_originate_batch`, `grpc_withdraw_batch`, `grpc_originate_batch_check`).
- Tests:
  - The largest batch, and one a quarter of its size, with every hold traced.
    The order of lock events (queued, granted, released) is recorded as
    sequence numbers, and the test checks that no single change is granted
    after more than one batch hold that was held once it had queued. No clock
    decides this. A negative control applies the batch in one hold.
  - A property test against a model of per-prefix last-writer-wins, down to
    one entry a hold.
  - Shutdown and cancellation part way.
  - An end-to-end test against the daemon binary that counts the holds and
    reports, without asserting, how long the single changes took.

---

## 2026-12-06 (ironbgpd, ironbgp-client: an accepted origination batch is always answered — issue #461)

`OriginateRoutes` committed a batch and then answered each route with what every
peer had for it, so its response grew with routes times peers and could pass a
client's 4 MiB receive limit after the batch had been applied: the client saw
`OUT_OF_RANGE` for routes that were advertised. Measured before the fix: 50,000
/32s to four peers drew a 5.9 MB response; a 4 MiB request drew 6.2 MB with one
peer and 17 MB with four.

The response now carries the count only, at most 8 bytes whatever the batch or the
number of peers (ADR-061); what each peer has is read with `ListOriginatedRoutes`.
`results` stays in the schema, deprecated and always empty, and
`ironbgp-client`'s `OriginateRoutesOutcome` drops it (with `OriginatedPrefix`).
The 4 MiB request limit is now stated on every service (`MAX_REQUEST_BYTES`); a
larger request is refused with `OUT_OF_RANGE` before the method runs, documented
in the proto, and counted in the new `ironbgpd_grpc_requests_too_large_total{method}`.
The client docs said `RESOURCE_EXHAUSTED` for size failures; tonic returns
`OUT_OF_RANGE`, and they now say so.

Tests: `crates/ironbgpd/tests/originate_response_bound.rs` (a batch whose old
response passed 4 MiB with four peers; a request of exactly 4 MiB applied and
answered in the same bytes with one and with four peers; 4 MiB + 1 refused,
nothing applied, counted), all failing on the previous `main`; unit tests of the
counting layer.

---

## 2026-12-06 (lab: live observability stack — `lab/observe`)

A containerlab topology that runs the cEOS block lab with Prometheus,
Grafana and gnmic beside it, so a scenario can be watched on one timeline and
kept afterwards. The lab collects:

- ironbgpd's own metrics, scraped every second (no daemon change).
- Its per-thread CPU, RSS and BGP socket queues, from a small sidecar that
  reads `/proc` and `ss`, and the same for the router's EOS agents.
- Block and unblock latency, from `ironbgp-lab probe-exporter`.
- The router's BGP session state and prefix counts, pushed over gNMI
  ON_CHANGE (agents' CPU and memory as 1 s SAMPLE) into Prometheus by remote
  write, with the router's timestamps.

It also ships a provisioned dashboard, `burst.py` to load routes and run
block/unblock bursts, and `export.sh` to snapshot a run. All images are
pinned by digest, UIs listen on 127.0.0.1 only, and credentials are lab-only.

`ironbgp-lab probe-exporter` is new. It reads the probe sender's and
sink's logs as they grow, from a bind mount, so the sender's timeline never
travels the probed path. It reports `probe::block_window` and
`unblock_window` live, once each window is final. `ironbgp-lab
probe-judge` judges the exported logs offline, by the same rule functions, so
the two agree on any logs. That includes a copy taken while the logs grow:
probes not final yet are counted as such, never as lost. `probe::Join` is
`probe::parse`'s join, a line at a time. What the exporter holds is bounded
by its retention horizon and the probes not final yet, not by how long a
window stays open: each window folds its final probes into a summary. A
rejected sink record is skipped and counted, never left to hold the
receipts behind it.
A mark is accepted only once `marks.log` holds it, and it belongs to the run
whose sender start line it was made under. A redeploy into the same
directory therefore never judges an earlier run's marks. An I/O error, an
unreadable `marks.log` or a malformed line is reported, not defaulted to
empty. Such a run is not judged (`ironbgp_lab_probe_ready` 0, HTTP 503 with the
reason) until the file reads cleanly, which needs no restart.

---

## 2026-12-06 (lab: live flow diagram in `lab/observe`; full-table loads)

A second provisioned Grafana dashboard, "ironbgp lab: flow", draws the
flow model's chain of stages as a Canvas panel, refreshed every second: peer
TCP receive buffer, session task, forwarder, shared event channel, event
loop and state lock, management API, outbound queue, pump, per-peer UPDATE
channel, session writer and kernel send buffer, the peer router, the
router's RIB-to-FIB counts over gNMI, and the probe's block latency. Each
stage is coloured by the fraction of the last 5 s it spent at its bound
(amber above zero, red at half or more), or, for stages with no bound to
reach, by whether it holds work. Each arrow shows its rate. Stages with no
metric are drawn grey and labelled, never inferred from another stage.
`lab/observe/FLOW-DIAGRAM.md` maps every box and arrow to its metric and
query, explains each threshold from the stage's bound, and lists the metric
gaps (also in `TODO.md`). A new test, `tools/ironbgp-lab/tests/observe_dashboards.rs`,
checks that the dashboards parse and use the provisioned datasource, that
the canvas reads only its own queries, and that the document lists each
query verbatim.

Two fixes to the lab's tooling, found by loading 1,000,000 routes through it:

- `burst.py load` sent the whole table in one request, so ironbgpd refused
  any `--count` above about 100,000 (over its 4 MiB decode limit). It now
  sends `--batch` routes per request (default 10,000), splits a request
  refused as too large, and takes `--range` for tables larger than
  198.18.0.0/15. Tests in `tools/ironbgp-lab/tests/burst_script.rs`.
- The lab router kept EOS's default limit of 12,000 routes per neighbor and
  ended the session (`Idle(MaxPath)`) on a larger load. It now accepts any
  number (`maximum-routes 0`).

---

## 2026-12-06 (docs: the flow principle, the flow-model page, and three testing lessons)

An audit of the daemon's bounds found sizes that correctness depended on. It
filed #461 and #462, and added comments to #281, #282 and #115. These
documents record the rule the audit checked against, and where the code meets
it:

- `ENGINEERING_PRINCIPLES.md` gains "Let work flow through bounded stages". It
  covers streaming rather than materialising, backpressure from end to end,
  separate lanes for different urgencies (a direction, not yet true
  throughout), designed overflow, and "a size may affect performance, never
  correctness". It also asks that capacity be explainable from the narrowest
  stage.
- A new book page, *How ironbgp works → The flow model*, draws the inbound,
  management, outbound and watch pipes. It gives every stage's bound, its
  behaviour at that bound, its rate and backlog metrics, the measured figures
  that exist and the known gaps, and how to find a blockage from the metrics.
- `TESTING_LESSONS.md` entries 9–11 come from the lab's probe exporter (#458):
  don't measure through the channel you are perturbing; keep one
  implementation of an oracle; a value chosen because the tests pass is a smell.
- Comments only, no change in behaviour. `DaemonState::new` no longer claims
  that a lagging watcher loses no events; its stream ends with `DATA_LOSS`
  (#462). The metrics catalog in `metrics.rs` no longer describes a session
  task as "parked" on a full event channel. It now lists the six metrics it
  was missing, including `ironbgp_session_event_backlog_resets_total`.
- `TODO.md` lists the audit's smaller follow-ups.

---

## 2026-12-06 (ironbgpd: per-peer export readback, #359)

New read-only RPC `OriginationService.GetExportStatus` (ADR-066), feature
`FEATURE_EXPORT_STATUS`. For one peer and 1 to 1,024 prefixes of either family
it answers, per prefix, two separate things. *Eligibility*: whether the peer is
to hold the selected route now, and if not, why (export policy, an `EXACT` next
hop the peer would not be sent, no selected route, the peer's own address, no
`local_ipv6`, reflection or split horizon, the family not negotiated).
*Delivery*: `PENDING` (no session, or selection deferred), `QUEUED` (in the MRAI
hold, the coalescing buffer, the outbound queue or ahead of a table walk, with
whether it will be announced or withdrawn), `SENT`, or `NOT_ADVERTISED`. `SENT`
means handed to the session's outgoing queue; BGP acknowledges no UPDATE, so
receipt and installation are checked at the receiving router.

Each answer carries its scope: the daemon instance, the peer's export
configuration generation and session generation, and each family's End-of-RIB
status (including waiting for `CompleteReplay` or its barrier). A caller can
pin the generations and gets `FAILED_PRECONDITION` once they change; a change
between the request's holds of the state lock gives `ABORTED`. A request is
read at most 256 prefixes or 2 ms per hold.

Every status is computed by the code that decides what is sent: the export
decision of `propagate_prefix` is now a pure verdict that both the send path
and the readback call, and End-of-RIB readiness is one function the pump and
the readback share. `ironbgp-client` gains `get_export_status`. ADR-018 is
now fully implemented.

---

## 2026-12-06 (repository: shipped crates move to `crates/`, tooling to `tools/`)

The eleven crates the released binaries are built from (`ironbgp`, `ironbgpd`,
`ironbgp-bmp`, `ironbgp-client`, `ironbgp-credentials`, `ironbgp-policy`,
`ironbgp-rib`, `ironbgp-rpki`, `ironbgp-session`, `ironbgp-sys`,
`ironbgp-types`) now live under `crates/`, and the six test and development tools
(`ironbgp-e2e`, `ironbgp-fuzz`, `ironbgp-lab`, `ironbgp-loadtest`,
`ironbgp-mrt`, `ironbgp-stress`) under `tools/` (DECISIONS.md ADR-060). No code
behavior changed and no crate was renamed: `cargo -p <crate>` and `use` paths work as
before. The workspace members are the globs `crates/*` and `tools/*`, with
`tools/ironbgp-fuzz` still its own workspace. `codecov.yml`'s product and tooling
lists are now `crates/**` and `tools/**`, and `scripts/check-codecov-paths.py` fails
CI for a crate outside both directories. The Justfile, CI workflows, Dockerfiles,
docker-compose file, docs scripts, handbook and living documents use the new paths.
Links to the old paths on GitHub no longer resolve.

---

## 2026-12-06 (ironbgp-session: a collision candidate completes its handshake when the session's connection fails — issue #165)

A staged RFC 4271 §6.8 collision candidate whose OPEN was already validated was
installed on a session that had just fallen to Idle (a decode error, #397; a
NOTIFICATION; a rejected OPEN; a hold timer). Idle ignores the `TcpConnected` and
OPEN that followed (§8.2.2: "Any other event (Events 9-12, 15-28) received in the
Idle state does not cause change"), so the candidate was left open and unanswered
until a timer disposed of it. This happens on a reconnect after a restart or
failover when both speakers dial and the peer closes its losing connection early.

The candidate is treated as the connection with its own state machine that it is
(§8.2.1, §8.2.1.2). If the session is to restart by itself, it leaves Idle by
Event 5 (`AutomaticStart_with_PassiveTcpEstablishment`, new
`FsmInput::AutomaticStartPassive`) into Active, takes the candidate (Event 17),
answers its OPEN with a KEEPALIVE (Event 19) and is Established only on the
candidate's KEEPALIVE (Event 26). If the session is held down, the candidate gets
Cease / Connection Rejected (RFC 4486 §4). A candidate whose OPEN is read after
the failure gets the same treatment instead of being refused. ADR-063.

Tests: `transport/candidate_idle_tests.rs` (decode error in both orders, a candidate
that cannot complete then a normal restart, a held-down session, simultaneous dial
on reconnect with each identifier ordering, and negative controls for half-open
adoption and for reviving a held-down session); `tests/error_recovery.rs`'s
staged-connection test now expects recovery over that connection.

---

## 2026-12-06 (ironbgpd: RIB size gauges follow every change, including gRPC origination — issue #459)

`ironbgpd_bgp_adj_rib_out_prefixes` and `ironbgpd_bgp_loc_rib_prefixes`
were refreshed only by the event loop: at the end of a batch of session
events, and by two timers. Routes originated or withdrawn over the management
API never refreshed them, so on an origination-only speaker, whose peer sends
nothing, the Adj-RIB-Out gauge read 0 while the peer held every route. The
outbound pump's paced table walk did not refresh it either: after a 20,000
route initial walk the gauge read 1,092.
`ironbgpd_bgp_adj_rib_in_prefixes` had the same shape on the RFC 8538
stale timer, and the Loc-RIB gauge on a Graceful Restart Restart Time
deadline.

The gauges are now set where the state they report changes, not by the
callers that change it. The per-peer Adj-RIB-In and Adj-RIB-Out gauges are
set in `sync_received` and `sync_advertised`, which derive the per-peer
counts the management API reports, so a gauge and the API can no longer
disagree. The Loc-RIB gauges are set at the end of `flush_pending`, which
every write that changes the Loc-RIB ends with; the event-loop arms that
skipped it (session terminated, session retired, Graceful Restart deadline)
now call it. The refresh is O(1) per peer per propagation pass, never per
route: about 100 ns per gauge set, measured in a release build.

`tests/rib_gauges.rs` starts the daemon, originates 40 routes to a peer that
sends nothing, withdraws 15, and checks each gauge and the API against the
test's own count; a second test checks the gauge after a 20,000 route
initial walk. Both fail on the previous code. In `gr_stale_timer_tests.rs`,
two event-loop tests on a paused clock check the Adj-RIB-In gauge after the
stale timer removes N − M of N routes, and the Loc-RIB and Adj-RIB-In gauges
after a Restart Time deadline; each fails with its part of the fix reverted.

---

## 2026-12-05 (ironbgpd: routes of an address family the session did not negotiate are discarded and counted — ADR-057)

ironbgpd applied every IPv4 and IPv6 unicast route it received, whatever the
session had negotiated: an IPv6-only session's classic IPv4 NLRI, or an IPv4-only
session's `MP_REACH_NLRI` for IPv6, reached the Adj-RIB-In, the Loc-RIB, the FIB
and other peers. An End-of-RIB of a family that was not negotiated was recorded and
pruned that family's stale routes. RFC 4760 §8 requires each speaker to advertise a
family for it to be exchanged, and RFC 5492 §3 says a capability not advertised by
both peers "cannot be used".

Now, before any End-of-RIB handling or RIB change, each part of an UPDATE whose family
the session did not negotiate (the base Withdrawn Routes and NLRI fields for IPv4
unicast, each MP attribute for its family, and End-of-RIB markers of either form) is
discarded. The rest of a mixed UPDATE is applied. An OPEN with no Multiprotocol
capability still negotiates IPv4 unicast (ADR-055). No session is reset and nothing is
treated as withdrawn for this; malformed UPDATEs keep their RFC 7606 / RFC 4760
handling, which is judged on the UPDATE as received.

New metric `ironbgpd_bgp_unnegotiated_family_discarded_total{peer, family, kind}`,
with closed label sets (`family`: `ipv4_unicast`, `ipv6_unicast`, `ipv4_multicast`,
`ipv6_multicast`, `other`; `kind`: `announcement`, `withdrawal`, `end_of_rib`). A
warning is logged at a session's first discard of each family, then at most one
summary a minute.

Tests: `daemon::unnegotiated_family_tests` (each case, built from wire octets; a mixed
UPDATE; End-of-RIB; reconnect with different capabilities; sustained input; malformed
controls; five committed mutants) and `daemon::family_gate::tests`.

---

## 2026-12-05 (ironbgpd, ironbgp-session tests: wait for what is checked, not for a fixed time — issue #253)

Several tests slept for a fixed time and then checked a result. On a loaded
machine a fixed wait can end before the code under test has acted. A check
that something happened then fails spuriously. A check that nothing happened
passes without testing anything. Each test now waits for the event it
depends on.

- `listener_md5_tests` (seven sleeps of a fixed 300 ms `APPLY_WAIT`):
  - **Command applied.** After `AddPeer` or `RemovePeer`, a test now sends
    `CompleteReplay` and waits for its answer. `CompleteReplay` is queued
    behind earlier peer changes, and with no replay gate it changes
    nothing.
  - **Listener socket replaced.** Tests that need the replacement wait until
    the key has been installed on the new socket. The live-kernel test
    records calls with a pass-through `Recorded<KernelTcpMd5>` port.
  - **Not routed.** A check that a connection was not routed now first
    waits for the daemon to close it, then checks that the session's
    channel is empty. It no longer counts on 300 ms of silence.
  - **Precondition.** `add_peer_without_password_installs_nothing` now checks
    that the peer was added before checking that nothing was installed.
- `event_loop_batches::remove_peer_clears_incoming_senders` (50 ms): waits
  for the `CompleteReplay` answer.
- `policy_cancel_tests::an_aborted_request_leaves_what_a_restart_would_give`
  (100 ms before `abort()`):
  - It now aborts only once the request is queued for the state lock, so it
    tests the interleaving its name promises.
  - The test holds a read lock. tokio's `RwLock` gives a queued writer every
    free permit, so a `try_read` fails once a writer is queued. The test
    polls `try_read` until it fails.
- `late_dial_tests` (200 ms, then `!is_finished()`): the sleep is removed.
  The fixed wait proved nothing. The test's later check proves the winner's
  connection was kept: the loser's stop must reach the winner over that
  connection.
- `outbound_pacing_tests::a_stuck_peer_is_closed_by_the_send_hold_timer_and_a_healthy_one_is_unaffected`:
  - **The bug.** Its "closed before its SendHoldTime" check was vacuous.
    The test slept for SendHoldTime + 2 s before measuring, so the check
    always passed.
  - **The fix.** A watcher now stamps the close when the daemon drops the
    session. The test checks that the span from the dial, which comes before
    establishment, to that stamp, which comes after the close, is at least
    the SendHoldTime. Load cannot make a correct close fail this check. A
    close that comes earlier than the SendHoldTime by more than the
    watcher's observation delay (a 5 ms poll, plus any scheduling delay)
    fails it.
- `ironbgp-rib` `canonical_prefix` tests: compared whole routes, including
  `received_at`, which the builder stamps with the current second.
  - **The failure.** An expected route built just after a second boundary
    differed from the one in the RIB. `loc_rib_ipv4_default_route` failed
    once this way in a workspace stress run. This is the same shape as
    #440, but in the test oracle only.
  - **The fix.** The helper now fixes `received_at`.
  - **Check.** With a 600 ms sleep added to the helper, the old test fails
    every time and the new one passes.
- `outbound_pacing_tests::a_change_during_the_dump_reaches_the_peer_before_the_dump_ends`:
  - **The failure.** The test peer sent no KEEPALIVEs. Under load the dump
    outlasted the 90 s hold time, and the daemon correctly closed the
    session with Hold Timer Expired.
  - **The fix.** The peer now keeps the session alive.

Negative controls for the new waits. Each one breaks the condition a wait
relies on and shows that the test then fails. The committed controls use
two new `Mutant`s:
- `the_applied_wait_fails_when_add_peer_is_dropped` and
  `the_remove_peer_wait_fails_when_the_command_is_dropped`
  (`Mutant::PeerChangesIgnored`). The command processor drops `AddPeer` and
  `RemovePeer`, yet still answers the `CompleteReplay` queued behind them.
  Both tests fail.
- `the_refusal_check_fails_when_a_stale_connection_is_routed`
  (`Mutant::StaleInboundRouted`). `route_inbound` skips its re-check of the
  connection's stamp. The new `refused` helper waits for either the close or
  a routed connection, so the test fails at once rather than after a timeout.
- `a_read_is_refused_exactly_when_a_writer_is_queued` checks the detector
  the policy-cancel wait uses, in both directions.
- The policy-cancel test now asserts its precondition at the abort.

Two controls were temporary source edits, recorded in #445:
- A listener that never replaces its socket.
- A listener that admits a connection whose required key cannot be
  enforced.

---

## 2026-12-05 (docs: testing lessons log)

New `TESTING_LESSONS.md` records eight mistakes this project's tests actually
made in December 2026: one-off failures that were real bugs (#440, #446,
#447), assertions that could not fail (#442, #444, #445), choosing equality for
the property under test, test peers that sent no KEEPALIVEs,
wall-clock bounds under load, released ports, sleeps standing in for
ordering, and an unchecked design premise (#344). Each entry has the rule,
the real case and a review check. `AGENTS.md` and `ENGINEERING_PRINCIPLES.md`
point to it; `TODO.md` lists ways to enforce four of the entries in code.

---

## 2026-12-05 (ironbgp-rib, ironbgpd: a route repeated by its peer in a later second is not advertised again)

When a peer sent a route again with the same attributes, the daemon
re-advertised it to every other peer if the repeat arrived in a later
second of the clock than the first copy. The Adj-RIB-Out compared the new
route with the one it held using `==`, which includes `received_at`, the
second the route was received. That field is never encoded, so the second
UPDATE was identical to the first. RFC 4271 §9.2: "A BGP speaker SHOULD NOT
advertise a given feasible BGP route from its Adj-RIB-Out if it would
produce an UPDATE message containing the same BGP route as was previously
advertised."

The comparison is now `Route::advertises_same`. It compares every field an
UPDATE carries and ignores the local bookkeeping that is never encoded:
`received_at`, `peer_bgp_id` (a reflected route carries it as
`ORIGINATOR_ID`, which is compared), and `staleness`. Both families and
every destination use it. That covers eBGP, iBGP and reflected routes, and
the MRAI gate, which acts on the decision.

This was the cause of `repeating_an_announcement_does_not_re_advertise_the_reflected_route`
failing intermittently (about 1 run in 1,000 locally, and once in CI on
#435). It failed whenever its two announcements fell on either side of a
second boundary.

Tests:
- `rr_reflection_tests::a_repeat_received_in_a_later_second_is_not_re_advertised`
  ages the advertised copy by one second. It fails without the fix in every
  run, for IPv4, IPv4 in `MP_REACH_NLRI`, and IPv6.
- `route::tests::advertises_same_ignores_only_what_is_never_encoded`
  checks that each ignored field is ignored. It also changes each compared
  field, including a community, and checks that the routes differ.

---

## 2026-12-05 (ironbgp-session, ironbgp-bmp: a malformed LOCAL_PREF, ORIGINATOR_ID or CLUSTER_LIST is handled by the kind of neighbor that sent it — issue #406)

RFC 7606 §7.5, §7.9 and §7.10 handle these three attributes differently
from internal and external neighbors: "if received from an external
neighbor, it SHALL be discarded using the approach of 'attribute discard'";
from an internal neighbor a malformed one makes the UPDATE
"treat-as-withdraw". The decoder was never told the neighbor type. A
malformed LOCAL_PREF withdrew the route from every peer, so an eBGP peer's
broken LOCAL_PREF took down a route that should have stayed installed
without it. A malformed ORIGINATOR_ID or CLUSTER_LIST was discarded from
every peer, so an iBGP peer's broken one left a route installed that should
have been withdrawn. A zero-length CLUSTER_LIST was accepted, although
§7.10 calls it malformed ("not a non-zero multiple of 4").

`BgpMessage::decode_with_limit_and_caps` now takes the sender's `PeerType`,
and the transport gives the codec the one the FSM decided when the session
comes up. A confederation member is internal for LOCAL_PREF (RFC 4271
§5.1.5, RFC 5065 §5.2) and external for ORIGINATOR_ID and CLUSTER_LIST, as
the daemon already treated it (ADR-059). From an external neighbor a
malformed one is discarded whatever is wrong with it, conflicting Attribute
Flags included. The encoder no longer writes an empty CLUSTER_LIST.
`ironbgp-bmp` decodes a monitored peer's UPDATEs with that peer's type.

API change: `decode_with_limit_and_caps` has a fourth parameter, and
`BgpReader` and `BgpCodec` have `set_peer_type`. `BgpMessage::decode` and
`decode_with_limit`, which have no session, judge as for an internal
neighbor.

Tests: `ironbgp-session` `rfc7606_neighbor_tests` (each subsection from
internal, external and confederation-member neighbors through the
Established FSM, with well-formed controls), `test_empty_cluster_list_is_not_sent`;
`ironbgpd/tests/malformed_update.rs`
`an_external_peers_malformed_local_pref_is_discarded_and_the_route_stays`
and `an_internal_peers_malformed_local_pref_withdraws_the_route`.

---

## 2026-12-05 (ironbgp-session, ironbgpd: a retired session's NOTIFICATION survives a peer that keeps sending — #344, ADR-058)

PR #446 stopped an in-session close from resetting the connection, but
retirement (peer removal, configuration change, daemon shutdown) still
dropped the socket as soon as the NOTIFICATION was written. RFC 9293
§3.6.1 lets a peer keep sending on a half-closed connection, and data
"received after CLOSE is called" SHOULD draw a RST (SHLD-3). Linux sends
one and discards what it has not sent yet: here the Cease or Hard Reset,
queued behind UPDATEs a slow peer had not read. A Graceful Restart helper
that loses the connection without it keeps our routes as stale (RFC 4724
§4.2), where removal or a `withdraw` stop meant them gone (RFC 8538 §3.2).

A retiring session still reports `Retired` as soon as the NOTIFICATION is
written. Its connection now goes to a `CloseDrains`
(`SessionConfig::close_drains`), which reads it until the peer ends it, or
until the close deadline (`CLOSE_FLUSH_TIMEOUT` from the close, writing
included). An expiry is logged ("close drain expired, NOTIFICATION
delivery not confirmed") and counted in
`ironbgp_session_close_drain_expired_total{peer}`. The daemon shares
one `CloseDrains` among its sessions, so a removed peer's drain stays
tracked. Shutdown waits for all drains at once, within the existing
sessions' budget, and reports those still running as
`Closed::unconfirmed` without failing the stop.
`NotificationDelivery::Written` is documented as a local write only.

Tests: `retire_delivers_notification` (fails without the fix:
`Connection reset by peer` and no Cease, with `Retired(Written)`) and its
control; `retire_drain` (paused clock: drain ends on the peer's close,
expiry at the deadline and its metric, deadline shared with the write,
zero window, failed write, concurrency, cancellation); and
`daemon::shutdown_drain_tests`. Those cover `withdraw` (Hard Reset) and
`retain` (Cease) delivered intact to a slow peer that keeps sending, four
held peers bounded by the one 2.5 s deadline, and a removed peer's drain.
Evidence from a real router's Graceful Restart helper is left to #283.

---

## 2026-12-05 (ironbgpd tests: the "closed" peer port in `a_held_peer_that_dials_in_is_refused` stays closed — #253)

The test failed once in the `coverage` job with "expected an OPEN from the
daemon". Its peer's port came from `free_port()`, which releases the port
as soon as it is chosen. Any socket could then bind it, for example another
test daemon's HTTP endpoint or the daemon's own listener. When something
answered there, the daemon's dial after the release succeeded. It read a
non-BGP reply, failed the header check, and went to Idle (RFC 4271 §8.2.2,
OpenSent, Event 21). In Idle, "BGP FSM refuses all incoming BGP
connections", so it also refused the test's connection. The daemon behaved
correctly. The test's premise, a refused dial, did not hold. Putting a
listener on the port reproduces the CI panic every time
(`common/mod.rs:849`, after 1.56 s).

The test now uses a new harness helper, `ClosedPort`. On Linux it keeps the
port bound for the whole test on both wildcard addresses, without
`SO_REUSEADDR` and without listening, so dials to the port are refused and
no other socket can bind it. Elsewhere it is a released free port, as
before. macOS drops, rather than refuses, a SYN to a port that is bound and
not listening (TESTING.md), so holding the port there would leave the dial
hanging in Connect. `harness.rs::a_closed_port_stays_closed` checks that the
dial is refused within 5 s on every platform, and on Linux that the port
cannot be bound. With the helper changed to release the port, that check
fails.
With the daemon changed to refuse inbound connections in Active, the replay
test still fails with the original panic.

---

## 2026-12-05 (ironbgpd tests: the large-dump lock test bounds work and waits, not wall-clock time — issue #253)

`no_hold_of_the_state_lock_during_a_large_dump_outlasts_its_bound` failed
on `main` after #440 ("a management write waited 0.0434 s; bound 0.042 s").
It measured wall-clock time. On a loaded machine, that includes time the OS
keeps a thread off the CPU, which is not the daemon's work. With every core
busy (`just stress-tests ... load`), it failed 11 of 12 runs. Waits ran up to
2.9 s.

Two more defects in the test:
- **The hold check was vacuous.** The test read the histogram's samples
  twice, and `metrics_util`'s `Snapshotter::snapshot` drains histograms. The
  second read, which the hold assertion used, was always empty. In the CI
  failure the printed `outbound_pump` maximum was 46 ms, over the 42 ms
  bound, and the check still passed.
- **The test peer sent no KEEPALIVEs.** A dump that outlasted the 90 s hold
  time under load ended with Hold Timer Expired. The daemon was right to
  close it (RFC 4271 §4.4).

The test now traces the state lock's holds with `lock_timing::trace`, a
test-only record of each hold. It records the holding thread's CPU time
and, on Linux, the time the thread was blocked (from `schedstat`). The test
checks three things:
- No hold does more than `HOLD_TIME` + 40 ms of work, measured in CPU time.
- A management write waits through at most one of the event loop's holds.
  This is counted from the trace: the holds that began while the write was
  queued.
- The block and unblock calls also wait through at most one hold each.

So "a writer waits for at most one bounded hold" no longer depends on a
real-time tolerance. Wall-clock and blocked times are printed, not bounded.
Under load, a pump hold that used 2.5 ms of CPU time was blocked for 179 ms.
The likeliest cause is a lock shared with a descheduled thread (the
allocator's or the kernel's), which a test cannot tell apart from the daemon
blocking.

Negative controls:
- `the_hold_bound_check_fails_against_a_one_pass_mark` now catches its
  whole-table hold by CPU time (0.5 s).
- `the_trace_checks_catch_what_they_bound` gives the checks a writer that
  was overtaken twice, and a hold over the bound. Both are caught. A hold
  that is long only in wall-clock time is not flagged.
- `lock_timing::tests::a_trace_separates_work_from_time_off_the_cpu` tests
  the trace itself.

---

## 2026-12-05 (docs, lab/: a hands-on containerlab tutorial)

The handbook has a containerlab tutorial for newcomers and practitioners
(`docs/src/tutorials/containerlab/`). It deploys `lab/frr-block`, follows the
session up from FRR and from the `ironbgp` client, originates and withdraws
a route and checks it in FRR's BGP table and kernel FIB, blocks and unblocks
traffic, and then breaks things on purpose: an import policy that filters the
route, session resets with and without a NOTIFICATION, Graceful Restart
keeping a stale route across a lost connection (and where it does not), and a
session that never establishes. It ends with the same lab on cEOS, cleanup,
and troubleshooting. Every command was run against the lab and the output is
real. The topology and configuration excerpts are `{{#include}}`d from `lab/`
rather than copied, and `scripts/check-docs.py` now fails if an included file
or anchor is missing.

`lab/common/speaker/ironbgpd-gr.toml` is the speaker with
`graceful_restart_time = 120`, selected with `IRONBGP_LAB_SPEAKER_CONF`; the
harness still uses `ironbgpd.toml`. `.gitignore` ignores the directory
containerlab creates when a lab is deployed by hand without
`CLAB_LABDIR_BASE`.

---

## 2026-12-05 (ironbgp-lab, lab/: containerlab harness and one block-and-unblock cycle — #276, #277)

A new `ironbgp-lab` crate and `lab/` topologies judge `ironbgpd` from
outside, by what a receiving router holds and by whether packets arrive.
`lab/frr-block` puts `ironbgpd` on one eBGP session (IPv4 and IPv6 unicast)
to an FRR 10.7.1 router, with a probe source and a sink on either side of the
router and two sidecars in its network namespace: a timestamped kernel route
monitor and packet captures of the speaker and destination links.
`lab/ceos-block` is the same lab with Arista cEOS as the router.

The runner (`just lab`, `just lab-controls`) gives each run a unique lab name,
waits for the router to report the session Established, originates and
withdraws the target host routes through the gRPC API, and asserts from the
router's BGP table and kernel FIB and from a 50 packet/s sequence-numbered
probe stream that the target is blocked and then restored, that control
addresses are never touched, and that the kernel and traffic changes come
within the profile's provisional 5 s of the RPC (judged from the kernel's and
the probes' own timestamps). The router recognises a block by the lab
community `64496:666` and sets a discard next hop (#279 is still open).

The verdict fails closed: every assertion is declared before the run, and a
missing result, a timeout, unparsable output, a dead helper, an empty capture,
or a failed collection or teardown fails the run. The lab is destroyed on every
path, including Ctrl-C. Evidence (commit, image IDs, versions, configurations,
logs, the raw router output each assertion used, probe logs, captures) goes to
a run directory outside the repository. `lab-controls` shows that each oracle
can fail: an import policy that denies the route, a table-map that keeps it out
of the FIB, a non-discard next hop, a session that never establishes, a block
without its community, and killed helpers or a skipped assertion each fail on
the named assertion. Not in CI yet; see `lab/README.md`.

---

## 2026-12-05 (ironbgpd: an unknown key in the configuration is an error — issue #438)

**Breaking change.** A configuration that started before can now be refused. Until now
only `[daemon.management]` and `[daemon.management.tls]` refused a key they do not define.
The top level, `[daemon]`, `[daemon.rpki]` and `[[peers]]` read the file as if the key
were not there, so a misspelt setting was silently left at its default and
`ironbgpd check` said `ok`. The worst case was a prefix limit: there is no
`max_prefixes` key, only `max_prefixes_v4` and `max_prefixes_v6`, and a `config.rs` doc
comment still showed `max_prefixes = 500000`. A peer configured from it had no limit.

Every table now refuses an unknown key, at startup and in `ironbgpd check`, with exit
status `1` and nothing bound or written. The error names the key, its table and its line:

```text
failed to parse config ironbgpd.toml: unknown field `max_prefixes` in [[peers]], expected one of `address`, `port`, … (line 11)
```

The table is found by parsing the file, so a key in an inline table (`management = { … }`)
or written as a dotted key is named with its own table, and the name is printed from a
fixed list of the tables ironbgpd defines, never copied from the file: a line inside a
multiline `md5_password` that looks like a table header cannot appear in the message (PR
#441 review). As before, decoding stops at the first such error, so a file with several
misspellings shows them one at a time. No value is quoted, so a misspelt `md5_password`
does not reveal the password. The stale doc comment now shows `max_prefixes_v4` and
`max_prefixes_v6`.

No key has ever been renamed, so no old spelling is kept as an alias. The dynamic-peer
sidecar already refused unknown keys and keeps doing so; DECISIONS.md, ADR-056, records
both rules and why.

**What to do when upgrading.** Run `ironbgpd check <config>` with the new binary before
restarting. If it reports an unknown key, correct its spelling from the `expected one of`
list or the field tables in `ironbgpd/README.md`, or delete it: before this release the
key had no effect.

Tests: `config::examples_tests` refuses a misspelling in each table kind, with its table
and line, and loads every example configuration in the repository (`config.toml`, the e2e
and soak fixtures, and each TOML example in the READMEs, `PILOT_RUNBOOK.md` and
`config.rs`'s doc comments, which fails on the old `max_prefixes` example).
`tests/check_command.rs` drives `check` and a start against each table kind and the
issue's own file.

---

## 2026-12-05 (ironbgp-session: deterministic collision-order tests — issue #197)

#365 made a staged collision candidate adoptable whether its OPEN is read
before or after the primary connection fails (RFC 4271 §8.2.2, `OpenSent`,
Event 18: "changes its state to Active"; §6.8: "a connection collision cannot
be detected with connections that are in Idle, Connect, or Active states"). The
two tests for the two orders did not fix the order: one yielded twenty times
before closing the primary, the other slept 100 ms after closing it.

Both now order by observation. The session reports its FSM state after each
input it processes, and reports the state in which it validated a candidate's
OPEN; the OPEN-first test closes the primary only after the candidate was
validated in `OpenSent`, and the failure-first test sends the candidate's OPEN
only after the session reported `Active`. Neither waits for a fixed time.

The crate gains a test-only `mutants` module, as `ironbgp-rib` and
`ironbgpd` have. Three committed negative controls switch on
`CandidatePairedWithFailedPrimary` (the check before #365) or
`CandidateNotAdoptedAfterPrimaryFails` and show the candidate is then closed
with Cease / Connection Rejected instead of adopted.

---

## 2026-12-05 (ci: coverage badge shows the product; every crate must be classified)

The README's coverage badge showed the whole-workspace total, so test tooling
(`ironbgp-loadtest` at 64%, and `ironbgp-lab` at 39%) pulled it from 96%
to 90% while the daemon and libraries stayed at 97%. `ironbgp-lab`, added
in #442, was also in neither `codecov.yml` path list, so it counted in the total
but in no component. The badge now shows the product component
(`?component=product`), `ironbgp-lab` is listed as tooling, and the new
`scripts/check-codecov-paths.py` (CI test job, `just check-codecov-paths`)
fails when a workspace crate is in neither list or in both. Against `main`
before this change it fails on `ironbgp-lab`.

---

## 2026-12-05 (ironbgp-session: a closing session's NOTIFICATION is no longer lost to a reset, and a KEEPALIVE already received restarts the HoldTimer — #253)

Two defects, found together as the cause of
`no_gap_reaches_the_hold_time_during_a_long_dump` failing under load with
"the session ended: Closed" and no NOTIFICATION.

**A NOTIFICATION lost to a TCP reset.** RFC 4271 §6 ("a NOTIFICATION
message ... is sent, and the BGP connection is closed"), §6.5 for Hold
Timer expiry, and §8.2.2 (Established, Event 2: "sends the NOTIFICATION
message with a Cease") require the NOTIFICATION. RFC 9687 §4.3 excuses it
only for `SendHoldTimer_Expires`. The session wrote the NOTIFICATION behind
UPDATEs the peer had not read yet, stopped reading the connection, and
dropped it as soon as the kernel had taken the last byte. If any of the
peer's data was still unread, such as a KEEPALIVE that arrived after the
close, Linux reset the connection instead of closing it (RFC 1122
§4.2.2.13: "SHOULD send a RST to show that data was lost"). The reset
discarded everything the kernel had not sent: the rest of the UPDATEs and
the NOTIFICATION. With the "N" bit (RFC 8538), a lost Hard Reset also makes
the peer keep the session's routes as stale instead of flushing them.

Now, once a closing connection has written everything, the session shuts
down its sending side (a FIN after the NOTIFICATION). It keeps reading and
discarding until the peer ends the connection, within the existing 5 s
`CLOSE_FLUSH_TIMEOUT`, and then drops the socket with nothing unread. A
retiring session still reports `Retired` without waiting for the peer: it
shuts down its side and discards what has already arrived. A Send Hold
Timer close still aborts at once.

**A HoldTimer expiry with the peer's KEEPALIVE already in the socket.**
§8.2.2 (Established, Event 26): a received KEEPALIVE "restarts its
HoldTimer". Before expiring, the session reads messages that have already
arrived (`HoldGrace`). But it sees a socket as readable only after tokio's
reactor has polled the operating system. A starved process (a host under
load) could find the timer overdue before the reactor had looked again, and
expire with a KEEPALIVE that had been in the socket for up to 0.8 s. The
instrumented failures showed 19 bytes waiting, exactly one KEEPALIVE. Now,
once per expiry, the session yields to the runtime, which turns the reactor
before resuming it, and only then reads and decides.

Tests:
- `close_delivers_notification::a_cease_queued_behind_updates_survives_data_the_peer_sends_after_the_close`
  uses real loopback TCP with a 4 KiB peer receive buffer. Without the fix
  it fails in every run: the peer reads 39,600 bytes of UPDATEs, then
  `Connection reset by peer`, with no Cease. Its control,
  `..._reaches_a_peer_that_says_nothing_more`, passes either way. That
  shows the unread data is what triggers the reset.
- `hold_timer_unseen_keepalive::a_keepalive_in_the_socket_when_the_hold_timer_falls_due_restarts_it`
  writes the peer's KEEPALIVE, then blocks the runtime's only thread for
  3.2 s, longer than the 3 s Hold Time. Without the fix it fails in every
  run with `HoldTimerExpired`. Its control,
  `the_same_stall_without_a_keepalive_expires_the_hold_timer`, shows that
  a genuine expiry still happens.
- `schedule::tests::hold_grace_turns_the_reactor_once_per_restart`.

---

## `just ci` runs the fuzz lockfile check and the e2e lint; `just stress-tests` added

- `just ci` now also runs `fuzz-lockfile` (CI's "Fuzz lockfile is current" step) and
  `lint-e2e` (CI's "Lint ironbgp-e2e" step). A stale `ironbgp-fuzz/Cargo.lock`
  previously passed `just ci` and failed CI. The recipe's comment no longer claims
  "green here = green on push"; it names the jobs it covers and the ones it leaves out
  (e2e, fuzz smoke, coverage).
- `just stress-tests <filterset> [count] [load]` runs matching tests `count` times
  (default 50), optionally with every core kept busy. It builds first, then adds the
  load. The timing-dependent tests found so far failed only under load or on slow
  runners.

---

## 2026-12-04 (ironbgpd, ironbgp-session: a change made during a table dump reaches the wire sooner; no Nagle delay; the pump's hold bound covers building an UPDATE; a teardown frees its table off the lock — issue #281)

A block made while a 3M-route table dump went to a receiver that reads
slower than the daemon writes reached the wire 0.5 s (p50) to 3.9 s (p99)
after the call, in tcpdump at a BIRD receiver. The pump queued it within
milliseconds, but two FIFOs sat ahead of it:

- the session's UPDATE queue, 256 deep (up to 187 UPDATEs ahead);
- the kernel send buffer, autotuned to its 4 MiB maximum (up to 3.8 MiB of
  unsent dump ahead).

Every BGP connection now sets `TCP_NOTSENT_LOWAT` to 64 KiB on Linux, and
the UPDATE queue is 16 deep. The rest of a dump waits in the daemon, where
changes take turns with it. With a receiver at 30 ms round-trip time, the
p50 of a mid-dump block's delay to the wire fell from about 130 ms to
about 80 ms, and the p99 from 323–905 ms to 246–316 ms; the dump took as
long as before (+2% median).

Every BGP connection also turns off Nagle's algorithm (`TCP_NODELAY`). A
lone UPDATE, such as one block in steady state, waited for the ACK of
earlier data: at 30 ms round-trip time the steady-state p99 was 27 ms,
and without Nagle it was 0.6 ms.

The bytes on the wire are unchanged: the same UPDATEs, in the same
per-prefix order. See ADR-022's amendment for the measurements and
trade-offs.

The pump checked its 2 ms hold bound only between UPDATEs. Building one
UPDATE's decisions for a large batch could hold the state lock for 4–6 ms.
It now reads the clock while building them too.

A session's teardown held the state lock for 1.0 s at 3M routes, about
half of it freeing the peer's Adj-RIB-Out. A block made then waited for
all of it. The replaced table is now freed on a blocking thread, at
teardown and at establishment.

Tests:
- `a_hold_whose_time_is_up_stops_building_its_updates` fails with the
  `DecisionsUntimed` mutant.
- `a_replaced_table_is_freed_off_the_lock_holders_thread` fails with the
  `RetiredInline` mutant.
- `link::notsent_tests::a_connection_bounds_its_unsent_data` and
  `a_connection_sends_without_delay` fail without their socket options.
- The capacity harness can now run the change-during-dump phase against
  GoBGP. It records each change's wall-clock start, and times blocks made
  while the daemon tears its sessions down (`--teardown-changes`). It can
  put the receivers on a Docker network with added round-trip time
  (`--receiver-network`, `--receiver-delay-ms`).
- In the harness, each block and unblock, and the wait for the teardown
  task, give up after `--timeout-secs`. A stalled teardown task is aborted.
  A daemon that holds its API connection open without answering now fails
  the run instead of hanging it. The tests use a server that accepts
  connections and never writes, and fail with the bounds removed.
- The harness's histogram tests compare counts within rounding instead of
  with `==` on `f64`, so `just lint-linux` (Rust 1.88 clippy) passes
  (#414).

---

## 2026-12-04 (ironbgpd: a session loss re-sends only what changed, with each peer's next-hop setting — issue #405)

When a session ended, the daemon re-evaluated every IPv4 prefix in the
Loc-RIB for every other peer, treating each peer as if it rewrote the next
hop of originated routes. A peer set to `originated_next_hop_v4 =
"preserve"` was then sent:

- its originated routes again, with the daemon's own address as the next
  hop;
- a withdrawal of every route originated with `next_hop_requirement =
  EXACT`.

This happened because of an unrelated peer's loss, against ADR-018. A
`watch_routes` subscriber was also sent an event for every prefix in the
table.

Now only the prefixes whose best path the teardown removed or replaced are
re-propagated (RFC 4271 §9.2), each peer's next hops are treated by its own
settings, and RouteEvents go out for those prefixes only, as the IPv6 path
already did. At 3M routes this also takes about 0.4 s off the teardown's
hold of the state lock (#107).

Tests:
- `another_peers_session_loss_leaves_a_preserving_peer_unchanged`;
- `session_loss_emits_route_events_only_for_changed_v4_prefixes`.

Both fail on the previous code.

---

## TCP MD5 uses the kernel's own `struct tcp_md5sig` (#60)

`ironbgp-sys` defined the `TCP_MD5SIG` argument itself, with a one-byte key
length and a padding byte where Linux has a native-endian `u16`. On
little-endian hosts the bytes were the same, so x86_64 and aarch64 behaved
correctly; on a big-endian host the kernel would have read a 1-byte key as 256
and refused it. The struct now comes from `linux-raw-sys`, which is generated
from the kernel headers, and its layout is checked at compile time.

---

## 2026-12-04 (ironbgp-loadtest: stalled-peer checks follow the no-reset outbound contract — #281)

PR #379 (#281 part 2) removed the reset of a peer whose outbound queue is full:
the work now waits for room, and only the RFC 9687 `SendHoldTimer` closes a peer
that stops reading. The soak harness still required the old reset, so its next
run would have failed a correct daemon and passed one that resets peers.

Revised from that contract and RFC 9687 §4.3, §5, §6, §7 and §9:

- `slow-peer-cut-off-others-unaffected` becomes
  `slow-peer-held-others-unaffected`: during a stall far shorter than the
  `SendHoldTime`, the session is kept, the queue backs up
  (`ironbgpd_bgp_outbound_queue_full_total`), and the others converge on
  time. `slow-peer-recovers` now requires the current table, withdrawals
  included, on the same session, and nothing left pending.
- `overflow-from-management-changes-acted-on` now requires that what a stalled
  peer is owed from management changes alone reaches it once it reads again,
  on the same session, instead of requiring the session to end.
- `batch-larger-than-update-channel` and `table-dump-larger-than-update-channel`
  are required: delivery on a session that stays up, with a full queue shown.
- New required hook `stalled-peer-closed-by-send-hold-timer`: a peer that stops
  reading for good stays up until its `SendHoldTime` (480 s here) and is closed
  then, as the peer sees on its own socket (end-of-file or a reset, recorded
  within 10 s of the first recorded sign of the end; reading a NOTIFICATION on
  a connection left open is not a close), with NOTIFICATION
  8/0 if one is read and never Cease / Out of Resources,
  an error logged and the reason reported; the others are unaffected. It adds
  about 8.5 minutes to each full run.
- The cap of 200 on `burst_routes`, which avoided the old reset, is removed.
- The harness configuration caps `max_idle_hold_time` at 2 s and sets
  `automatic_retry_limit = 0`: since PR #383 the daemon damps a peer whose
  sessions keep ending, and the workload resets the same peers every cycle, so
  a smoke run on `main` aborted waiting for one. Recorded with the other timer
  workarounds.
- `soak --fail-fast` ends a run at its first failed check or hook, so that a
  negative control against a broken daemon holds a host for minutes, not a
  whole run.

Each verdict is a pure function with unit tests that reject the pre-#379 reset,
dropped pending work, a missing `SendHoldTimer`, a wrong NOTIFICATION and a late
or early close. Recorded with `--reproduce` and full smoke runs against `main`
and against copies with each defect put back; see the harness README.

---

## 2026-12-04 (ironbgp-session: a peer's shutdown communication is checked and logged — issue #104)

The reason a peer gives when it ends a session (RFC 9003) was never logged,
and `decode_shutdown_message` accepted a Length longer than the data.

- A received communication is logged at info with the peer and the error,
  for Administrative Shutdown and Administrative Reset, also inside a Hard
  Reset (RFC 8538 §5.2). It is written escaped, since the peer chooses it.
- A Length past the data, or text that is not UTF-8, is logged as a warning
  with the octets in hexadecimal and is never read as text.
- **API:** `NotificationMessage::shutdown_communication` and
  `ShutdownCommunication` say which of these a NOTIFICATION holds.
  `decode_shutdown_message` now returns `None` for a Length past the data.

Tests: `message/shutdown.rs` and `tests/shutdown_communication_log.rs`.

---

## 2026-12-04 (ironbgpd: replace a peer's session task that dies — issue #223, ADR-032)

A session task that panicked, or ended without being retired, while its peer stayed
configured was only reported (`peer_session_task_dead`). The peer kept every route it
had sent, its Adj-RIB-Out still counted as sent, and no session was started until
`RemovePeer`. A daemon originating blocks would stop changing them with nothing
recovering.

The death is now handled as the lost connection it is to the peer (RFC 4271 §8.2.2
Event 18): an Established session is torn down through the same path as a connection
that dropped without a NOTIFICATION. Without Graceful Restart the peer's routes are
deleted and withdrawn from the other peers, and its Adj-RIB-Out is reset. With Graceful
Restart they are retained as stale under RFC 4724 §4.2, bounded by the peer's Restart
Time. The command processor then spawns a replacement session from the peer's
configuration, as `AddPeer` does, after 1 s, doubling with each death in a row up to
5 min (a death 10 min after the previous one starts over). The replacement is not
started while the startup gate or a maximum-prefix hold-down holds the peer.

The peer stays in the degraded reason `peer_session_task_dead` until the replacement is
Established or the peer is removed. Deaths are counted in
`ironbgpd_task_failures_total{task="peer_session"}` and replacements in the new
`ironbgpd_task_restarts_total{task="peer_session"}`.

Tests: `daemon/session_task_death_tests.rs` runs real session tasks over loopback TCP,
injecting a panic into the session task through its transport, and reads what peers are
told off the wire: withdrawal to another peer and re-establishment without GR (fails on
the previous code), retention with GR, a repeated death backing off while reported
degraded, and removal during the backoff. `daemon/session_restarts.rs` checks the
schedule; `daemon/supervision_tests.rs` checks `/readyz` through the real composition
root.

---

## 2026-12-04 (ironbgp-rpki: report duplicate announcements and unknown withdrawals — issue #92)

An RTR cache that announced a record the router already held, or withdrew one it did not hold,
was silently tolerated. RFC 8210 §5.6 says the router SHOULD raise Duplicate Announcement
Received (§12 code 7); §12 makes that and Withdrawal of Unknown Record (code 6) fatal.

Each Prefix PDU is now checked as it is staged. A contradiction is answered with the matching
Error Report carrying the PDU, the session is dropped, nothing of that transfer is published, the
last completed data stays in use and the next query is a Reset Query. A withdrawal in a Reset
Query response of a record the same response announced is code 0 (§5.5 allows only
announcements). A replay after an interrupted transfer, and an update overtaken by expiry, are
not conflicts. `RtrError` has a new variant, `RecordConflict`, and the public enum of the same
name says which kind. `DECISIONS.md` ADR-028 records the policy and its cost.

Tests: `regression_tests::record_conflicts` drives the client against a scripted cache (the four
defect tests fail on the previous code), and two property tests compare the staging rules with a
set model.

---

## 2026-12-04 (ironbgp-rpki: deadlines on a silent RTR cache, Retry Interval kept across reconnects — issue #93)

A connection attempt that never completed, a query that was never answered and an answer that
stopped part way through were waited on forever. The client now allows 30 s to connect and 60 s
without progress on a query, then drops the connection and retries; `status().last_error` says
what stalled. A transfer that keeps arriving has no total limit, Serial Notify does not count as
progress, and nothing is timed between queries. These limits are not RFC requirements
(`DECISIONS.md` ADR-029).

The Retry Interval a version 1 cache advertised was forgotten when the connection ended. It is now
honoured across reconnects (RFC 8210 §6), together with the other advertised intervals, until the
next completed sync. This can make the retry after a lost connection later than before: up to the
2 h the RFC allows.

For library users: `RtrConfig` has two new fields, `connect_timeout` and `response_timeout`, so a
struct literal without `..RtrConfig::default()` no longer compiles; `RtrError` has a new variant,
`TimedOut`, with the public enum `RtrWait`; and `RtrClient::spawn` now holds out-of-range
intervals to their ranges, with a warning, instead of using them as given.

Tests: `regression_tests::deadlines` runs the client over in-memory streams on a paused clock.
Of the eleven written before the fix, eight fail on the previous code and three are guards.

---

## 2026-12-04 (ironbgp-rib, ironbgpd: IPv6 routes cost what IPv4 routes do — capacity envelope #286)

The Loc-RIB kept each prefix's winner in a stride-4 prefix tree without path
compression. A /128 with its own interface ID built a chain of 16–20
single-child nodes, so 3M originated IPv6 routes took 9.5 GiB of RSS against
1.5 GiB for IPv4, and random /128s about 5.8 KB a route. The tree's only extra
capability, longest-prefix match, had no production caller.

Each prefix's winner is now an index into its candidate list, stored in the
candidate map's entry; the per-peer win counts and the ordered set of prefixes
used by walks are unchanged. `LocRib::longest_match` keeps its contract and
probes each prefix length. `best_routes()` now yields prefixes in ascending
order, as `best_prefixes_after` does (it followed the tree before). The
Adj-RIB-Out no longer stores each prefix twice: it is keyed by the route's own
NLRI. ADR-050 records the choice and the options measured.

`capacity` harness, one eBGP receiver, steady-state RSS (2 runs at 1M, 3 at 3M; IPv6 mix
75% /128, 22% /64, 3% /48):

| Routes | Family | Before | After | Bytes/route before → after |
|---|---|---|---|---|
| 1M | IPv4 | 592 MiB | 455 MiB | 603 → 460 |
| 1M | IPv6 mix | 3,297 MiB | 547 MiB | 3,440 → 557 |
| 1M | IPv6 random /128 | 5,566 MiB | 529 MiB | 5,819 → 537 |
| 3M | IPv4 | 1,462 MiB | 1,054 MiB | 506 → 363 |
| 3M | IPv6 mix | 9,502 MiB | 1,284 MiB | 3,315 → 443 |

Originating 3M IPv6 routes takes 4.6 s instead of 8.2 s, and Originate →
End-of-RIB 7.8 s instead of 13.9 s. Steady-state block latency is unchanged
(p99 under 1 ms). Block latency during a full 3M IPv6 send rose from a p99 of
128–240 ms to 151–291 ms, the same as IPv4's (255–332 ms before and after),
now that the IPv6 send is as fast as IPv4's; it stays within 500 ms.

Also: on Graceful Restart re-establishment, a peer's old IPv6 Adj-RIB-Out is
now freed off the state lock, as IPv4's already was (about 250 ms at 3M
routes).

Tests: `ironbgp-rib/tests/memory_per_prefix.rs` holds Loc-RIB state to
200 / 250 bytes a prefix and the Adj-RIB-Out below a keyed map, counted with
dhat, and fails on the previous code; `best_table` unit tests cover the
winner index across removals; `daemon::retire_on_establish_tests` show the old
IPv6 table outlives `on_established`, and fail with the previous `insert` or
the `RetiredInline` mutant. The existing Loc-RIB property tests are the
behaviour oracle and pass unchanged.

---

## 2026-12-04 (ironbgpd: RIB-size gauges refreshed when a batch's first UPDATE ends in a NOTIFICATION — issue #172)

When the first event of an event-loop batch was an UPDATE that needed a
NOTIFICATION (a max-prefix Cease, or an RFC 7606 session reset), the loop
flushed, sent the NOTIFICATION and returned without calling
`update_rib_sizes`, so `ironbgpd_bgp_loc_rib_prefixes` and
`ironbgpd_bgp_adj_rib_out_prefixes` kept their old values. A max-prefix
Cease deletes the connection's routes (RFC 4271 §8.2.2), so the Loc-RIB gauge
went on reporting routes that were gone. That path now refreshes the gauges as
the `Terminated` and `Retired` paths do. Test:
`notification_ending_first_update_refreshes_loc_rib_gauge`.

---

## 2026-12-04 (session: RFC 7606 handling of broken multiprotocol attributes and attribute lengths — issues #353, #354, #406, #407)

**An incorrect `MP_REACH_NLRI` or `MP_UNREACH_NLRI` now resets the session**
(RFC 7606 §3(j), §5.3, §7.11). Before, a broken `MP_REACH_NLRI` was dropped and
the session was reset only if the UPDATE carried no other NLRI, so with classic
IPv4 NLRI present the routes it was replacing stayed installed; a short
`MP_UNREACH_NLRI` was discarded and its withdrawals were lost. The NOTIFICATION
is UPDATE Message Error / Optional Attribute Error with the attribute as Data.
Families whose encoding is not implemented keep the previous handling of a bad
next hop or NLRI (ADR-030).

**An attribute length that conflicts with the Total Attribute Length is now
treat-as-withdraw** (RFC 7606 §4). Before, it dropped the connection and every
route from the peer. The session is still reset when the broken attribute is a
multiprotocol or an unrecognized well-known one, or when the UPDATE has no
reachable NLRI to withdraw (§5.2).

**A malformed MULTI_EXIT_DISC, Community, Extended Community or Large Community
now withdraws the UPDATE's routes** (RFC 7606 §7.4, §7.8, §7.14, RFC 8092 §6).
Before, the attribute was dropped and the route kept without it. A community
attribute of length zero is malformed, and none is sent. LOCAL_PREF,
ORIGINATOR_ID and CLUSTER_LIST depend on the neighbor type and stay open (#406).

**The Unrecognized Well-known Attribute NOTIFICATION now carries the whole
attribute**, including the flags octet (RFC 4271 §4.3, §6.3).

A BMP view fed a broken multiprotocol attribute is now marked out of sync, and
one fed an overrunning attribute stays in sync.

Tests: `rfc7606_mp_tests.rs`, `rfc7606_length_tests.rs`,
`rfc7606_attribute_tests.rs`,
`ironbgpd/tests/malformed_update.rs`, and one in `ironbgp-bmp`.

---

## 2026-12-04 (ironbgp-stress results: IPv4 and IPv6 capacity on `main` after #429; stale documentation fixed)

A fresh `capacity` run of `main` at `3197a95`: IPv4 and IPv6, 1M and 3M
originated routes, one BIRD receiver on loopback, 3 interleaved runs per point.
`main` at `d06ba43` (before #429) ran once per point as a baseline. Block
latency is read from a packet capture. It runs from the API call to the UPDATE
on the wire.

At 3M:

- steady RSS was 1,102 MiB for IPv4 and 1,285 MiB for IPv6, against 1,462 and
  9,502 MiB before #429;
- origination to End-of-RIB took 7.5 s and 7.8 s;
- a block made during the full send had a p99 of 286 ms (IPv4) and 248 ms
  (IPv6), against the provisional 500 ms target;
- in steady state the block p99 was under 1 ms, against 100 ms.

A steady-state unblock can still take up to about 150 ms; the cause is not
identified. The report is
`ironbgp-stress/results/2026-12-04-capacity-ipv4-ipv6.md`, and the rows are
in `capacity.csv`. These are the first IPv6 rows.

Documentation that contradicted `main` was corrected:

- The session's outbound queue is 16 UPDATEs since #411, not 256. Fixed in
  `PRODUCTION_READINESS.md`, `ROUTE_ORIGINATION_PROFILE.md`,
  `ironbgpd/README.md`, `ironbgp-session/README.md` and
  `ironbgp-loadtest/README.md`.
- `README.md` and `ironbgp-loadtest/HEADTOHEAD.md` no longer say the daemon
  cannot send a full table. It can since #379, #386 and #411. The
  "not production-qualified" caveats stay.
- `PRODUCTION_READINESS.md` and `TODO.md` no longer describe the initial dump
  as one lock hold. They give peer teardown as measured before #412 and #411,
  and say what has not been re-measured.
- `ARCHITECTURE.md` no longer says gRPC reads never contend with the event
  loop. The tokio `RwLock` is fair, and the bounded holds (event batches,
  walk steps, ADR-033 chunked listings) are what keep the waits short.

---

## 2026-12-04 (ironbgp-session: required capabilities are matched by what they define — issue #103)

A required capability was met by any capability with the same code, so a
session requiring IPv6 unicast accepted a peer offering only IPv4 unicast.

- A required Multiprotocol capability now needs that AFI and SAFI (RFC 4760
  §8). The Unsupported Capability NOTIFICATION names each missing one once.
- **API:** `required_capabilities` in `SessionConfig` and `FsmConfig` is now
  `Vec<RequiredCapability>`, whose variants hold only what is compared: a
  family for Multiprotocol, presence for Route Refresh, Extended Message,
  four-octet AS and Graceful Restart. Unrecognized codes can no longer be
  required.
- A required Role that the peer does not send is answered with Role Mismatch
  (RFC 9234 §4.2 strict mode) and, unlike Unsupported Capability, retried.

ironbgpd requires no capability, so its behaviour is unchanged.

Tests: `fsm/required_capability_tests.rs` and, over TCP,
`tests/required_capability.rs`.

---

## 2026-12-04 (ironbgpd: a peer's `shutdown_message` is checked like the daemon's — issue #341)

`[[peers]] shutdown_message` was a plain string. One longer than 128 bytes was
cut to the whole characters that fit when it was sent, and one with a control
character went on the wire as it was; `ironbgpd check` only warned about
the length. It is now the same `ShutdownMessage` type as `[daemon]
shutdown_message`, so a start and `ironbgpd check` refuse, with the line,
a value over 128 UTF-8 octets (RFC 9003 §3: "SHOULD NOT be longer than 128
octets" toward a peer not known to support it; §2 counts octets) or with a
control character (RFC 9003 §6: a crafted message could appear as additional
syslog lines). Tests: `a_peers_shutdown_message_is_at_most_128_octets`,
`a_peers_shutdown_message_is_measured_in_utf8_octets`,
`a_peers_shutdown_message_cannot_carry_a_control_character`,
`a_peers_shutdown_message_that_rfc_9003_allows_is_kept_as_written`
(`config.rs`) and `a_peers_shutdown_message_that_rfc_9003_rules_out_is_refused_by_both`
(`tests/check_command.rs`).

---

## 2026-12-04 (ironbgpd: WatchRoutes keeps a learned best route through origination and withdrawal; originated IPv6 tests — issue #120)

`OriginateRoutes` sent a ROUTE_EVENT_ANNOUNCED for each originated route, and
`WithdrawOriginatedRoutes` sent a ROUTE_EVENT_WITHDRAWN for each prefix, without
checking the Loc-RIB. `WatchRoutes` streams Loc-RIB best routes (its proto
documentation), so a subscriber was told about the originated route even when
a learned route won best-path. Withdrawing it then told the subscriber the
prefix was gone, though the learned route was still best. The same happened in
both address families. A prefix that had never been originated, which
`WithdrawOriginatedRoute` documents as a no-op, also produced a WITHDRAWN
event.

Both calls now report each prefix as the Loc-RIB holds it after the change,
using the event builder that session-learned changes already use. A withdrawal
reports only prefixes that were originated.

New tests in `grpc_origination_tests.rs`:

- `an_originated_ipv6_route_that_loses_best_path_does_not_hide_the_winner`
- `an_originated_ipv4_route_that_loses_best_path_does_not_hide_the_winner`
- `withdrawing_what_was_not_originated_tells_a_watch_nothing`

They also add the coverage #120 asked for:

- `watch_routes_reports_an_originated_ipv6_route_as_local`: the snapshot, with and without the `"local"` filter, and the live announcement.
- `an_empty_originated_listing_has_no_routes_and_no_next_page`
- `ipv6_replacement_and_withdrawal_in_a_mixed_batch`

---

## 2026-12-04 (ironbgp-session: no unused-constant warning off Linux)

`NOTSENT_LOWAT` is only applied on Linux and Android, where the daemon sets
`TCP_NOTSENT_LOWAT` (ADR-022 amendment). On other platforms, such as macOS,
the constant was unused and every build warned about dead code. It is now
allowed there; behaviour is unchanged on every platform.

---

## 2026-12-04 (ironbgpd: Graceful Restart expiry and route listings no longer hold the state lock for the whole table — issue #107)

**GR Restart Time expiry.** When a peer's Restart Time ran out, `on_gr_deadline_expired` held the write lock while it collected every Loc-RIB prefix, re-propagated each one to every other peer and sent a `RouteEvent` per prefix. The 3M-route survey measured 4.25 s and 3,000,000 events, even though the expired peer had announced nothing. RFC 4724 §4.2 only requires the Receiving Speaker to "delete all the stale routes from the peer that it is retaining", and RFC 4271 §9.2 asks for an advertisement only of "newly installed routes and all newly unfeasible routes". The expiry now propagates, programs the FIB for, and emits events for only the prefixes whose best path changed (`changed_nlris`), as teardown has done since #412. At 3M it holds the lock for 70–77 ms in-process; The expired peer's Adj-RIB-Out is now freed off the lock, as at teardown (#411). In the capacity harness, the expiry's hold fell from 3.2–3.4 s to 0.06 s, and the slowest change around it from 2.9–3.3 s to 49–100 ms.

Tests in `daemon/session_loss_tests.rs`:
- the expiry emits exactly the withdrawals of the stale IPv4 and IPv6 routes, and nothing for another peer's prefixes;
- it withdraws the stale routes and nothing else;
- it replaces a v4 route with the alternative;
- negative control: the event check fails when the whole table is re-propagated.

**Route listings.** `ListRoutes`, `WatchRoutes`'s initial snapshot and `ListOriginatedRoutes` (`page_size = 0`) held a clone of the RIB snapshot while they walked it. The next write then copied both Loc-RIBs under the write lock: 0.47–0.54 s at 3M, typically paid by a block. They now read 2,048 prefixes per read-lock hold and keep no clone. So do the pages of a paginated `ListRoutes` or `ListOriginatedRoutes`, whatever `page_size` asks for: before, a page was read in one hold. They also grow their result outside the lock. ADR-033 records that a listing is no longer one atomic view.

Tests in `grpc_listing_tests.rs`, multi-threaded at 50k routes:
- writes during each listing never copy the RIB;
- negative control: the check fails when a listing holds the snapshot.
- with `page_size` u32::MAX over 50,000 routes, each RPC takes at least one hold per 2,048 routes it returns (before: 27 holds for `ListRoutes`, 1 for `ListOriginatedRoutes`); negative control: `PageInOneHold`;
- pages of both RPCs skip and repeat nothing, and keep their order, while another thread adds and removes interleaved prefixes.

**Survey.** `daemon/lock_hold_survey_tests.rs` (ignored, `IRONBGP_SURVEY_N`) times every whole-table operation under the lock. The capacity harness gains `gr-expiry` and `watch-during-changes` phases, timed at the wire.

Still over budget:
- outside the origination profile, at 3M received routes:
  - RPKI re-evaluation takes 9.2 s;
  - GR stale marking takes 6.4 s;
  - the End-of-RIB stale sweep takes 6.9 s;
  - expiry with 3M stale routes takes 5.4 s;
- a kernel routing-table change takes 1.7 s (#421).

---

## 2026-12-04 (ironbgp-types/policy/rib/session: no duplicate large communities — issue #79)

RFC 8092 §3: "Duplicate BGP Large Community values MUST NOT be transmitted. A
receiving speaker MUST silently remove redundant BGP Large Community values
from a BGP Large Community attribute." Neither half was met: duplicates from a
peer, from `OriginateRoute` or from a repeated `AddLargeCommunity` action were
stored and advertised.

A new `ironbgp_types::LargeCommunities` set, which keeps each value's first
position, is now the type of `PathAttribute::LargeCommunities` and of
`RareAttrs::large_communities`. The decoder therefore removes repeats from a
received attribute, a stored route holds none, and the encoder cannot be given
one. `AddLargeCommunity` leaves a route that already has the value untouched,
which also keeps attributes shared between routes. Route listings return the
set, so a controller that compares requested with listed large communities must
drop repeats from its own list first.

**Breaking for library users:** build the attribute or field from a `Vec` with
`.into()`. It reads as a slice.

Standard and extended communities are unchanged.

Tests: `ironbgp-session/tests/large_community_duplicates.rs` (hand-built
wire bytes in, hand-walked wire bytes out), IPv4 and IPv6 export and
origination tests in `ironbgpd`, and a property test of the set against a
first-occurrence model.

---

## 2026-12-04 (ironbgpd: no IPv4 routes or IPv4 End-of-RIB to a peer that did not negotiate IPv4 unicast — issue #426)

A peer whose OPEN listed Multiprotocol capabilities without `<AFI=1, SAFI=1>`,
for example a receiver with an IPv6 channel only, was still walked the IPv4
table, sent IPv4 changes, and sent the IPv4 End-of-RIB (a 23-octet UPDATE,
seen on the wire). RFC 4760 §8 requires each speaker to advertise an
`<AFI, SAFI>` before routes of it are exchanged, RFC 5492 §3 says a capability
not advertised by both peers "cannot be used", and RFC 4724 §3 makes routes in
the base UPDATE fields `<1, 1>` routes.

IPv4 unicast is now tracked per session the way IPv6 unicast is, and every
IPv4 send path checks it: the initial table walk and its End-of-RIB, the
selection-deferral catch-up, ROUTE-REFRESH and export-policy re-walks,
incremental propagation (origination, policy changes, MRAI, next-hop
re-resolution), a session loss's re-propagation, and the Graceful Restart
stale prune. A peer whose OPEN lists no Multiprotocol capability at all is a
base BGP-4 speaker and still gets IPv4 (ADR-055). The IPv4 selection-deferral
wait-set (RFC 4724 §4.1) no longer waits for an IPv4 End-of-RIB from a peer
that did not negotiate IPv4 unicast.

Tests: `ipv4_afi_gate_tests` (an IPv6-only peer gets no IPv4 on the dump, on
incremental announce and withdraw, on a session loss, on a Graceful Restart
prune or on ROUTE-REFRESH; a peer without Multiprotocol and a dual-family peer
get IPv4 and its End-of-RIB; a reconnect renegotiates in both directions),
`negotiates_ipv4_unicast_tests`, and
`deferral::tests::v4_gate_excludes_peer_without_ipv4_unicast`. Each fails with
its check removed.

---

## 2026-12-04 (ironbgpd: opt-in Forwarding State bit after a planned restart — issue #282, ADR-027)

After a restart the first OPEN had the Graceful Restart Forwarding State (F) bit clear, so a
router following RFC 4724 §4.2 removed the blocks it had kept for us as the session returned: at
3M routes and one BIRD receiver it was short of the table for 6.84 s even with
`shutdown_mode = "retain"`.

New `[daemon] forwarding_state_after_restart`, off by default. When on, the first OPEN to each
peer after a **planned** restart (a SIGTERM/SIGINT stop with `shutdown_mode = "retain"`) sets F
for IPv4 and IPv6 unicast. RFC 4724 §4.1 allows this "via configuration", and names the split:
"set the Forwarding State bit to 1 after a planned restart, and to 0 in all other cases". The
stop records the restart in `[daemon] planned_restart_record` (by default
`<config file>.planned-restart`); every start removes that file before any session, so a crash, a
kill or any other stop leaves F clear. If the record's directory is not writable, startup warns
and `/readyz` reports `planned_restart_record_unwritable` as degraded; the daemon still runs, as
with the setting off. A record that exists and cannot be removed does not stop the daemon: that
start clears F, reports `planned_restart_record_stuck` as degraded for its lifetime, and taints
the record in place so that a later start does not reuse it. If neither removal nor taint works
(a read-only filesystem), the reason says "NOT tainted" and an operator must delete the record:
ADR-027 records this as an accepted limitation. Nothing at the record's path is followed. A
symlink or other non-file is not a record: it is left untouched and reported
(`planned_restart_record_not_a_file`), and `ironbgpd check` warns on it. A removal is flushed
to disk before the record is believed (`planned_restart_record_not_durable` if that fails). A record older than the Restart Time is
not believed. The record's path and its temporary file may not be the configuration file, the
sidecar or the FIB journal, whatever the setting, compared on resolved paths.

The replay hold makes End-of-RIB follow the controller's replay, so the router's End-of-RIB sweep
(§4.2) removes exactly the blocks not replayed. The cost: a block withdrawn while the daemon was
down lingers until End-of-RIB.

Validation refuses the setting unless `graceful_restart_time > 0`, `replay_timeout > 0` and below
the advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`, one error
each. `ironbgp-stress` `capacity` gains `--daemon-setting` for extra `[daemon]` lines.

Tests: `ironbgpd/tests/forwarding_state_after_restart.rs` (the bit on the wire after a planned
stop, a crash, a crash after a planned restart and with the setting off; End-of-RIB after exactly
the replayed set); `ironbgp-e2e/tests/forwarding_state_bird.rs` (BIRD 3.4.1 keeps the blocks
throughout with the setting, flushes them without it or after a crash, and drops the block
withdrawn while down by End-of-RIB); unit tests for the capability bytes and each refusal.

---

## 2026-12-04 (tests: kernel route writer and netlink decoding error paths)

No behaviour changes; these tests check the FIB failure handling the
earlier suite never reached, without privileges. Each expectation comes from
the documented writer contract (`adopt_record`, `process_batch`,
`WriterTask::freeze`, `FibManager::finish`), RFC 4271 §9.1.2 and RFC 2545
§3, or netlink(7). A deliberate break of the code under test makes each one
fail.

**ironbgpd.** Startup refuses to install routes it has no journal for. A
write that cannot be recorded holds back the rest of its batch, and the held
writes are applied once the journal recovers. A journal failure during
re-resolution or cleanup freezes the writer. At shutdown, `retain` counts
what waited while frozen, and `withdraw` with an unwritable journal removes
nothing and counts the failures. An unreachable next hop is not resolvable,
a link-local next hop resolves without a route, and an unspecified global
address installs through its link-local.

**ironbgp-sys.** An IPv6 install with an IPv4 gateway is `InvalidInput`
and sends nothing. ACK and `NLMSG_NOOP` messages inside a dump are skipped,
and non-route multicast messages are ignored. A BGP default route reads as
the zero prefix. IPv6 routes that cannot be represented, routes of another
family, and deletes in another table leave the tracked routes unchanged.

Paths that need `CAP_NET_ADMIN` are still covered only by the
network-namespace kernel tests, which run outside the coverage job.

---

## 2026-12-04 (ironbgpd, ironbgp-rib, ironbgp-sys: a kernel routing-table change re-runs selection only where a next hop resolves differently, in bounded holds — issue #421)

Any change to the kernel table next hops resolve against re-ran best-path
selection for every Loc-RIB prefix in one hold of the state write lock: 1.7 to
2.2 s at 3M originated routes, on every Linux daemon, with `fib_install` on or
off, and even for a route no next hop resolves through. A block made meanwhile
waited for all of it.

RFC 4271 §9.1.2 asks for selection to run again when a next hop's immediate
next hop or IGP cost changes, and for unresolvable routes to be excluded. The
Loc-RIB now keeps an index from next hop to the prefixes with a candidate
through it. On a kernel change it compares, per next hop, a token covering
everything the oracle's answers depend on, and re-runs only the dependents of
next hops whose token changed. It runs them 4,096 prefixes or 2 ms per hold,
with the event loop taking the next step between other events. The kernel
snapshot now carries a generation, raised under its lock with every change it
signals, so a route selected while a change was pending is re-run even if the
change is undone before it is seen (ADR-034).

Measured at 3M originated routes, with ironbgpd in an unprivileged network
namespace and the kernel table changed with `ip route`: a change no next hop
resolves through, or one that re-resolves the next hop without changing any
selection, held the lock for at most 2 ms, against 2.9 to 4.1 s; a block made
during it returned within 2 ms (p99), against 2.7 to 7.7 s. A blackhole that
made every route unresolvable, and its removal, held the lock for at most
31 ms, against one hold of 24.7 s; blocks returned within 34 ms, against 24.7
s. The index costs about 45 MiB at 3M. Tests in
`ironbgp-rib/src/reresolve_tests.rs` and
`ironbgpd/src/daemon/fib_change_tests.rs` check, against a model routing
table, that only dependents are re-run, that an unrelated change re-runs
nothing, and that a more specific route, a reject route, or the loss and return
of the covering route withdraw and re-advertise exactly the routes they should.
Each has a negative control. The counting tests fail on `main`. An end-to-end test
changes a real kernel table under a running daemon and checks what its peer
receives; run against an image whose next-hop token never changes, it fails.

The end-to-end harnesses that start ironbgpd with `docker run` now honour
`IRONBGP_E2E_DAEMON_IMAGE`, as the testcontainers ones already did; they
ran the shared `latest` image whatever it named.

---

## 2026-12-04 (tests: error paths in the session, management API, UPDATE handling, BMP decoder and CLI)

No behaviour changes; these tests check failure handling the earlier suite
never reached. Each states the RFC clause or contract its expectation comes
from, and a deliberate break of the code under test makes it fail.

**ironbgp-session.** A collision candidate that sends a NOTIFICATION or
closes before its OPEN, sends something other than an OPEN (FSM Error, RFC
6608 §4), or sends a bad marker (RFC 4271 §6.1) is closed while the existing
connection stays up. A further connection while one is staged is closed
silently. A failed ROUTE-REFRESH or UPDATE write ends the session uncleanly.
Teardown closes a staged Graceful Restart candidate without a NOTIFICATION.
Two MP_UNREACH_NLRI attributes in one UPDATE, sent over TCP to an
Established session, get a Malformed Attribute List NOTIFICATION and end the
session (RFC 7606 §3(g)).
For the TCP MD5 listener: refusal messages, a best-effort deferred key the
host cannot enforce, and a queued connection from an unchanged peer kept
across a socket replacement.

**ironbgpd.** For the management API: AddPeer refuses a port above 65535
and passes an explicit REJECT default through. AddPeer, RemovePeer and
CompleteReplay fail instead of answering OK when the daemon's command channel
has closed or the reply is dropped. SoftReset is refused when there is no
session task, and fails when the session is not taking commands. StartPeer is
refused for a peer being removed, and a busy session leaves a hold-down in
place. A policy change that cannot be saved fails and is not applied. An
EXACT IPv6 origination whose next hop is the peer's own address, with no
local IPv6 address to send instead, is refused (RFC 4271 §5.1.3, ADR-018).

For UPDATE handling: an MP_UNREACH_NLRI for IPv4 multicast leaves the IPv4
unicast route (RFC 4760 §4). An AS_CONFED segment from an external peer
withdraws its IPv6 route (RFC 5065 §5, RFC 7606 §3(e)).

**ironbgp-bmp.** A Peer Up whose OPENs are not OPENs, cannot be read, or
have a BGP length under 19 is refused, and so is a Route Monitoring message
with no UPDATE. A Peer Down with unreadable reason-6 TLVs or an unassigned
reason is still a Peer Down. A gauge of the wrong width is not read.
Undefined mirroring codes are kept as sent.

**ironbgp-client and the CLI.** `DaemonClient::originated_routes` reads
every page of one daemon process. `ironbgp route originate --exact-next-hop` asks
for `NEXT_HOP_REQUIREMENT_EXACT`.

---

## 2026-12-04 (docs: the ironbgp handbook, an mdBook in docs/, published to GitHub Pages)

A handbook for two kinds of reader, at https://dbrucknr.github.io/ironbgp/.
For newcomers: a plain-language Start here (routers, routes, longest match,
why blocking by route works, citing RFC 1812 §5.2.4.3 and RFC 5635 §3.1),
a glossary with RFC citations, a BGP chapter (sessions and UPDATEs in full,
five topics outlined), and How ironbgp works (crate and daemon diagrams, a
route's lifecycle from the API to the router's FIB, three topics outlined).
For practitioners: a developer guide (starting the daemon, topologies from a
loopback GoBGP to the e2e suite, testing, the management API with a worked
CLI and grpcurl example, BMP and its open issues #331–#335), a deployment
guide (requirements, configuration, health and metrics, troubleshooting), and
a reference (every command and Justfile recipe, the gRPC API, RFC compliance,
performance). Every chapter opens with what to read first; pages that are
outlines say so.

Facts stay single-source. `scripts/gen-docs.py` renders, at build time and
without committing the output, the RFC compliance tables
(`RFC_REQUIREMENTS.md`, each crate's `RFC.md`, `RFC_AUDIT.md`), the recorded
performance reports and `capacity.csv`, and an API reference parsed from
`proto/`. The performance page includes the 2026-12-04 headline table and the
head-to-head results from their files, states 3M-route origination and
End-of-RIB times as bulk rates, not sustained change rates, and lists what has
not been measured. The root README is now a short landing page; its long
sections moved into the book (BGP in 90 seconds is replaced by the BGP
chapter).

CI's Book job runs `gen-docs.py`, builds with pinned `mdbook` 0.5.4 and
`mdbook-linkcheck2` 0.13.0, and runs `scripts/check-docs.py`, which fails on:
a repository link or heading that does not exist; an anchor between pages that
does not exist; an unknown `just` recipe; a `ci.yml` cargo command the book
does not quote; a page missing from `SUMMARY.md`; a crate `RFC.md` without its
page; an API reference missing an `rpc`, message or enum; a capacity page
whose rows differ from the CSV; a figure on the performance page that no
result file contains; and a link or `#fragment` in the built HTML that does
not resolve. Each was shown to fail on a deliberate break.
`.github/workflows/docs-pages.yml` deploys the book on pushes to `main` that
touch it or a file it renders, and by hand.

Found on the way: two links in `RFC_REQUIREMENTS.md` named headings that had
been renamed (RFC 1930, RFC 7313), now fixed; mdBook 0.5 renders a chapter's
`README.md` as `index.html` but links to it as `README.html`, so the first
version's chapter links 404'd on a built site; chapter pages are now
`index.md`. `just docs-build` and `just docs-serve` render the generated pages
first. TESTING.md's fuzzing section named `fuzz/` paths from before the crate
moved to `ironbgp-fuzz/`, said to commit the corpus (it is ignored), and
gave a crash-reproduction command that fails; all three are corrected.

---

## 2026-12-04 (ironbgp-session: messages that do not decode get their NOTIFICATION — issue #101)

Only a bad header and an unrecognized OPEN optional parameter drew a
NOTIFICATION. An OPEN with another version, a malformed capability, or an
UPDATE with an impossible length or prefix closed the connection silently, and
the session reported it as a TCP failure.

- The NOTIFICATION now follows RFC 4271 §6: Unsupported Version Number with
  Data `00 04`; OPEN Message Error subcode 0 for a malformed capability or
  parameter; Bad Message Length for an OPEN, UPDATE or ROUTE-REFRESH below its
  minimum; Malformed Attribute List or Invalid Network Field for a broken
  UPDATE. A malformed NOTIFICATION is never answered (§6.4).
- The failure is its own FSM event (`FsmInput::DecodeFailed`). §8.2.2 chooses
  by state: an undecodable UPDATE before Established, or OPEN in Established,
  is a Finite State Machine Error. The session goes to Idle and restarts after
  the IdleHoldTimer; before, `OpenSent` went to Active as for a lost
  connection.
- A malformed NOTIFICATION now ends the session as `TerminationReason::Notification`,
  so a Graceful Restart peer without the "N" bit is flushed (RFC 4724 §4).
- API: `FramingError::Codec` carries a `DecodeFailure`; a message below its
  type's minimum length decodes to `CodecError::InvalidLength`.

Tests: real-socket cases in `tests/error_recovery.rs`, per-state FSM cases in
`fsm/decode_failure_tests.rs`, and daemon route retention in
`daemon/gr_notification_tests.rs`.

---

## 2026-12-04 (ironbgp: the dashboard stops showing Live when a watch stream ends — issue #409)

When the `WatchPeers` or `WatchRoutes` stream ended without an error, the
dashboard's event loop ignored the end and the status bar kept showing
"● Live", although that pane no longer updated. The loop now records each
stream's end and stops polling it. The status bar shows which stream ended
("○ peer stream ended", "○ route stream ended", or both), and an error still
takes precedence over the end. The keyboard keeps working, so `q` still quits.

The event loop's step is now a function generic over its streams, so tests
drive it without a daemon. Five tests end the streams cleanly, after events or
after an error, and check the status and the quit key. A snapshot covers the
new status bar. Negative controls: ignoring a stream's end (the behaviour before
the fix) fails all five loop tests, and rendering the status bar without the
ended streams fails the snapshot.

---

## 2026-12-04 (ironbgp: the dashboard exits on `q` and redraws at most 30 times a second — issue #418)

After `q` the dashboard restored the terminal but the process ran on until a
key and Enter were typed. The keyboard was read on a `spawn_blocking` thread
that stopped only when it failed to pass on a key, and the Tokio runtime's
shutdown waits for blocking threads. The keyboard is now crossterm's
`EventStream`, dropped before the terminal is restored, so nothing is left for
shutdown to wait on. Keys, peers and routes are all streams awaited in one
`select!`.

The dashboard also redrew after every event and found each route by scanning
a list, so a full table load cost a redraw and a scan per route. Events are
now applied as they arrive and the screen is redrawn at most once every 33 ms,
only after a change: an idle dashboard does not wake, and the first change
after an idle spell is drawn at once. Routes are kept in a map keyed by
prefix, listed IPv4 before IPv6, each by numeric address and then length, and
only the rows that fit are built.

`ironbgp-client`'s `test-util` feature gains `test_server`, a management
server whose watch streams stay open and empty.

Tests: an integration test runs the dashboard in a pseudo-terminal against
that server, presses `q` and requires the process to exit within 5 s; with
the keyboard thread from before the fix it is still running after 5 s. Unit
tests cover the keys (`q`, Ctrl-C, other keys, resize, the keyboard ending
or failing), route order, and the redraw schedule under paused time: a burst
of 1000 routes, an idle dashboard, and a change after idle. Negative controls:
drawing on every change fails the burst test; awaiting the frame timer with
nothing to draw fails the idle tests; ordering routes by text fails the order
test.

---

## 2026-12-04 (ci: Codecov components and patch coverage)

Codecov reported one number for the whole workspace, so adding the soak and head-to-head
benchmark tooling lowered it from about 98% to about 92% although daemon coverage did not
change. A new `codecov.yml` reports two components, the product crates (daemon, CLI,
libraries) and the test tooling crates, and the headline `codecov/project` status now
tracks the product crates only. Tooling coverage is still uploaded, under
an informational `codecov/project/tooling` status. The coverage job now also runs on pull
requests, and `codecov/patch` reports coverage of each PR's changed lines; it is
informational and never fails. Rationale in DECISIONS.md ADR-031.

---

## The client rejects responses that break the schema (#117)

`ironbgp-client` used to accept watch events with a missing or extra
payload, any string as a prefix, an `UNSPECIFIED` ROA state as `NotFound` and
an unknown peer type as no peer type. Each is now a `ClientError::Convert`, as
is a `RouteResponse` whose `found` disagrees with its `route`, and a watch
stream ends after its first error.

Breaking changes to `ironbgp-client`:

- `RouteEvent` and `PeerEvent` are enums whose variants carry their payloads.
  `RouteEventType` and `PeerEventType` are gone.
- `Route::prefix`, `OriginatedPrefix::prefix` and the withdrawn prefix are the
  checked `Prefix` type, which reads as a `str`.
- `ConvertError` has new variants and is now `#[non_exhaustive]`.

The daemon already sent what the schema describes. The `.proto` comments now
also say that `PeerEvent.peer` is present for `REMOVED`, when
`Route.peer_type` and `PeerState.session_state` are `UNSPECIFIED`, and that
`UNSPECIFIED` is never a ROA validation result.

---

## 2026-12-04 (ironbgp-stress: the capacity harness measures IPv6 origination — issue #286)

The `capacity` harness originated IPv4 routes only, so nothing measured
IPv6 at deployment scale. `--family ipv6` (ironbgpd only) originates
IPv6 routes instead: 24 /128s, 7 /64s and one /48 in every 32, carried in
`MP_REACH_NLRI` (RFC 4760) over the same IPv4 sessions. Every phase,
probe and metric label follows the family. The report's context and
settings line, its metrics, raw and CSV rows, each run directory's
`run.txt`, and a new `family` column in `results/capacity.csv` name the
family, so saved results from the two families can't be confused. The routes take the daemon as
next hop, so the host needs no IPv6 route.

At 3M routes and one receiver, on main at 0627459, IPv6 meets the latency
targets: a block during a table dump reached the wire at a p99 of
117–246 ms, and in steady state at 0.6–1.1 ms. It used 3,315 bytes of RSS
per route, against 505 for IPv4 (9.3 GiB against 1.43 GiB).

Tests: `the_ipv6_base_set_is_distinct_and_mixes_three_lengths` checks the
prefix mix, that the prefixes are distinct and have no host bits, and that
they stay out of the burst and change ranges.
`a_report_and_its_csv_rows_name_the_address_family` renders a report for
each family and checks the settings line, the failure, metrics and raw
rows, and the CSV `family` column; it fails when the CSV row or the
settings line drops the family.

---

## 2026-12-04 (ironbgp-e2e: the BIRD Forwarding State tests assert the bit BIRD received — #253)

`without_the_setting_a_planned_restart_flushes_at_bird` and
`with_the_setting_a_crash_still_flushes_at_bird` failed intermittently in CI. Each required BIRD to
log the removal of a kept block, and sometimes BIRD logged none.

With F clear, BIRD ends the restart as soon as the session is established, and a table prune then
removes the stale routes. If the daemon's updates for the kept blocks reach BIRD before the prune
runs, they replace the stale copies and nothing is removed. Which comes first depends on
scheduling, not on the daemon. Under load, the old tests failed 11 times in 60 runs. The daemon was
not at fault: BIRD received F clear in every run.

The tests now assert what decides the case (RFC 4724 §4.2), from two of BIRD's own records:

- **The bit itself.** `birdc show protocols all` lists it under "AF preserved:".
- **When BIRD ended the restart.** It ends at establishment, before "Got END-OF-RIB", if F is
  clear, and at End-of-RIB if F is set.

Instead of a fixed 3 s sleep, each test waits, up to 30 s, until BIRD has logged the end of the
prune that removes stale routes. A log missing any step fails the test. Whether a kept block is
removed is still printed as a measurement.

Results with a daemon image built from `main`, under load average 32–42:

- 0 failures in 150 runs of the three tests.
- In 5 of the 40 F-clear runs, no removal was logged, which is the case that failed before.
- Negative controls fail as expected. If the daemon sends F set to an F-clear test, the bit check
  fails, and so does the order check on its own. If End-of-RIB is not logged, the test fails at the
  deadline rather than passing on part of the log.

---

## 2026-12-04 (contributor docs: tests that come with a change)

**AGENTS.md.** A new section, "Tests that come with a change", makes the
project's testing practice a rule for every contributor and coding agent. A
bug fix must include a regression test shown to fail without the fix. A new
check must have a negative control: a deliberate break of the code it
protects that makes it fail, named in the PR description. Changes to how the
daemon handles an error must test that path. Expected results come from the
RFC, the design record or a model, not from the implementation. Coverage is
treated as a pointer to untested code rather than as evidence.

---

## 2026-12-03 (tests and tooling: netlink request wire tests, client conversion fuzz target, per-checkout lint-linux volume — issues #64, #254, #193)

**ironbgp-sys (#64).** The netlink requests the FIB writer and the
snapshot send are now made by named builders (`new_route_request`,
`delete_request`, `dump_request`, `get_dump`). The delete goes out through
the same request path as the add instead of `rtnetlink`'s `del()`; its flags
(`NLM_F_REQUEST | NLM_F_ACK`) and its `ESRCH`-means-absent handling are
unchanged. New unit tests serialize each request and read the bytes using the
`struct nlmsghdr`, `struct rtmsg`, `struct rtattr` and `struct rtvia` layouts
and the constants from the kernel UAPI headers (`<linux/netlink.h>`,
`<linux/rtnetlink.h>`). They do not parse with `netlink-packet-route`. The
tests cover the add and append flags; an IPv4 and an IPv6 route, each named
in full (the table, including one above 255 that only `RTA_TABLE` can carry,
the metric, gateway, interface and on-link flag); `RTA_VIA` for an IPv4 route
through an IPv6 gateway; null routes; a delete that names exactly what its
add named; and the full and filtered dump requests. These replace a test that
checked only some attributes of the route message. The filter for stale BGP
routes in a dump is now a function, and its test calls it instead of
re-creating the filter's checks. Breaking each builder in 15 ways makes at
least one of these tests fail.

**ironbgp-client (#254).** New fuzz target `client_convert`, part of
`just fuzz-smoke`. It decodes arbitrary bytes as every daemon response the
client converts (peers, routes, route and peer events, stored policies,
replay outcome, origination results, RPKI status, ROA validity) and runs each conversion through
`ironbgp_client::fuzzing::convert_responses`. A conversion must not
panic. A message that holds converted messages (an event's
route or peer, a route's segments, aggregator and advertised next hops, an
origination result's next hops) is checked through the nested values it
returned, field by field against their wire messages; each must also be
accepted by its own conversion, and an event is rejected only when its type
or nested value is. When it succeeds, it must have accepted only enum values the `.proto`
schema declares and mapped each to the variant of the same name. Each
extended community must be 8 octets (RFC 4360 §2) and arrive unchanged, and
each address must equal what `str::parse` reads from the wire string. Proptests
run the same checks on every `cargo test`, and a unit test shows that
corrupting a value inside each wrapper fails them. A two-minute run
(about 7M inputs) found no failure.

**Tooling (#193).** `just lint-linux` keeps build output in a Docker volume
named after a SHA-256 of the checkout path
(`ironbgp-linux-target-<hash>`), so parallel worktrees no longer share
one target directory. `ironbgp-fuzz/Cargo.lock` was out of date and is
refreshed: no locked versions changed. The new Lint job step
`cargo metadata --locked` on the fuzz manifest fails when the lockfile goes
stale again. Two lints that Linux clippy 1.88 (the `lint-linux` toolchain)
rejects are fixed. `float_cmp` in `ironbgp-loadtest`'s promtext test
now uses a tolerance. `single_match_else` in an `ironbgp-bmp` test now uses
`let … else`. `just lint-linux` passes again.

---

## 2026-12-03 (ironbgpd: a `retain` stop keeps a Graceful Restart peer's routes without the "N" bit — issue #340)

`shutdown_mode = "retain"` sent every peer a Cease / Administrative Shutdown. A peer that
negotiated Graceful Restart **without** the RFC 8538 "N" bit flushes our routes on any
NOTIFICATION (RFC 4724 §4), so for it `retain` was no gentler than `withdraw`.

Now `retain` closes that peer's connection **without a NOTIFICATION**, and the peer keeps our
routes as stale, as RFC 4724 §4.2 has it do when the TCP session terminates. A peer that
exchanged "N" still gets the plain Cease (RFC 8538 §4), and a peer without Graceful Restart
still gets the Cease and flushes. `withdraw` is unchanged. Such a peer receives no
`shutdown_message`; the log says `closing without a NOTIFICATION` for it. See the matrix under
"Stopping ironbgpd" in the README and ADR-026.

`ironbgp-session`: new `SessionCommand::StopForRestart(NotificationMessage)` (the session
decides from the last established session's OPENs whether to send the NOTIFICATION),
and `FsmInput::CloseWithoutNotification` (a stop that sends no NOTIFICATION).

`ironbgp-e2e`: the harnesses run the ironbgpd image named by
`IRONBGP_E2E_DAEMON_IMAGE` when it is set.

---

## 2026-12-03 (ironbgp-session, ironbgpd: automatic restarts wait on a damped IdleHoldTimer, bounded per RFC 4486 §4, and `StartPeer` — issues #108, #225)

A session that ended without being stopped waited the ConnectRetry interval
(120 s by default) in Idle before dialling again, refusing the peer's own
connections meanwhile. With one peer carrying blocking routes, that was two
minutes without them after any reset, longer than a Graceful Restart peer's
Restart Time unless that was raised. A stale ConnectRetryTimer expiring in Idle
also restarted the session, although RFC 4271 §8.2.2 says Event 9 in Idle "does
not cause change in the state of the local system".

Every automatic restart now waits on the RFC 4271 §8.1.1 IdleHoldTimer ("the
length of time the BGP peer is held in the Idle state prior to allowing the
next automatic restart"), 1 s by default; its expiry (§8.1.3 Event 13) starts
the session in Connect. The ConnectRetryTimer only paces dials in Connect and
Active and is stopped on the way to Idle. Restarts are damped
(`DampPeerOscillations`): each one after a session that lasted under a minute,
or never established, doubles the hold, up to 60 s; a minute Established, or a
`ManualStart`, resets it.

RFC 4486 §4 recommends damping after a Cease "Administrative Shutdown", "Peer
De-configured", "Connection Rejected" or "Out of Resources", and says "An
implementation SHOULD impose an upper bound on the number of consecutive
automatic retries". After 10 such refusals in a row (a Hard Reset judged by the
subcode it wraps, RFC 8538 §3.1) the session stays in Idle until started. The
daemon applies the same bound to `max_prefixes_restart` restarts: after 10 in a
row, the next time over the limit latches the peer.

New per-peer settings: `idle_hold_time` (1), `max_idle_hold_time` (60) and
`automatic_retry_limit` (10; `0` for no bound). `ironbgpd check` refuses a
zero, an inverted pair, and an `idle_hold_time` that is not under
`graceful_restart_time` (RFC 4724 §4.2). New write RPC `StartPeer`: the
"administrative intervention" that starts a held-down session and releases a
maximum-prefix hold-down, keeping the peer's settings. Its `Start` is
queued after any hold-down stop the daemon has already decided for the
session; until that stop is queued it answers `UNAVAILABLE`.

Tests: `tests/reconnect_timing.rs` (real TCP, default 120 s ConnectRetry)
checks the 1 s redial, the prompt refusal of a redial during the hold, the
doubling, and the bound for a Cease and a Hard Reset; all five fail on the
previous code. `fsm::idle_hold_tests` covers every Idle-bound teardown and
`rfc4271_8_2_2_idle_ignores_connect_retry_expiry`.
`daemon::prefix_restart_tests` covers the maximum-prefix bound (fails with the
bound removed) and `StartPeer`.

`PILOT_RUNBOOK.md` recommends, for the pilot, `automatic_retry_limit = 0`
(a stated departure from RFC 4486 §4's SHOULD, paired with a session-down
alert) and a `connect_retry_time` of 5 to 10 s.

---

## 2026-12-03 (docs: route-origination profile brought up to date with the code — issues #280, #307, #281)

`ROUTE_ORIGINATION_PROFILE.md` still described several things as they were before recent
merges. Corrected, each with its source; no operator value changed (all stay `unknown`):

- `families`, `recognition`, `reconciliation` and the decisions table: the per-peer
  `originated_next_hop_v4/_v6 = "preserve"` setting, the `EXACT` next-hop requirement and
  the advertised next hops returned by origination calls exist (PR #352, ADR-018 status).
  The profile had said only community signalling reaches an eBGP receiver intact and that
  ADR-018 was not implemented. The per-peer export status of ADR-018 item 6 (#359) and a
  run against a receiving router (#280) are still missing, and the profile says so.
- `management_exposure`: `/metrics` binds `metrics_address`, loopback by default (#307,
  closed; ADR-013; `ironbgpd/tests/metrics_bind.rs`), not every interface.
- Decisions table, `receivers` and the speaker-internal-fault row: PR #375 has merged, and
  the outbound fix is PR #379, open; the overflow reset is still current behaviour on `main`.
- `router_software`: the e2e peers are FRR 10.7.1 (pinned by digest), BIRD 3.4.1 and
  GoBGP 4.12.0 (PR #328), not the 2026-11-30 local versions.

Docs only.

---

## 2026-12-03 (docs: pilot runbook for route origination, with a rollback to the incumbent speaker — part of issue #288)

New `PILOT_RUNBOOK.md`: the go/no-go conditions for a route-origination pilot (linked to
their gates in `PRODUCTION_READINESS.md`, not restated), a review of each setting that
decides what the receiving router sees across a failure (`fib_install`, export and next-hop
policy, Graceful Restart and the router's stale timer, `replay_timeout`, management
exposure, hold, ConnectRetry and SendHoldTimer, shutdown mode), the rollout phases from
shadow to wide with checks and alerts, rollback sequences beside and in place of the
incumbent daemon, planned restart and upgrade, and the questions only the operator's
network team can answer. Each statement cites code, a test, an ADR or an RFC clause, or is
marked unverified; every rollback step that no test covers is marked "NOT yet rehearsed".
Docs only. The lab rehearsal under load that #288 requires has not been run, so #288 stays
open. Linked from `PRODUCTION_READINESS.md` and the README's reading guide.

---

## 2026-12-03 (ironbgpd, ironbgp-rib: paced table walks with bounded state-lock holds — issue #281, part 3)

**What was wrong.** A session's initial update, an export-policy change and a
ROUTE-REFRESH each evaluated export policy for the whole table in one pass
under the daemon's write lock. At 3M routes that pass took seconds, and every
other peer's events and every management request waited behind it. A block
or unblock made at that moment waited for the whole pass.

**What it does now.**

- **Walks.** Each of these starts a walk per session and family. A walk is a
  cursor over the Loc-RIB in prefix order (address, then length), resumed in
  O(log n) from a new sorted index of the Loc-RIB's prefixes. It holds no copy
  of the table. The pump steps it a few UPDATEs ahead of what it sends, and
  evaluates export policy and updates the Adj-RIB-Out as each prefix is
  visited.
- **Bounded holds.** Every pump and walk step under the lock stops after
  4,096 prefixes or 2 ms, whichever comes first. It then asks the event loop
  for another turn through the existing room wake-up. Tokio's `RwLock` is
  first-in, first-out, so anyone already queued for the lock goes in between.
- **Changes during a walk.** Every change is sent as a later change, whether
  or not the walk has reached the prefix. A block made during a dump does not
  wait for the walk. During the initial walk, a changed prefix the walk had
  yet to reach is remembered, so the walk does not send it again. If its
  UPDATE is still pending when the walk arrives, it goes before End-of-RIB.
- **Sending is never starved by walking.** With anything pending to send, a
  walk step gets at most half of what is left of a hold, and an owed
  later-change turn goes before any step. A walk over routes the export
  rejects, or a re-evaluation that finds them unchanged, sends nothing, but
  later changes of both families still go out within a few holds.
- **End-of-RIB.** It goes once the initial walk has visited the last prefix
  the table had when the walk began, and every UPDATE it marked has been
  accepted (RFC 4724 §2, §4). Prefixes added beyond that point are later
  changes, so they cannot hold it back.
- **Follow-up passes.** A ROUTE-REFRESH or policy change during a pass is a
  follow-up pass from the start, never a resumption of the current one
  (RFC 2918 §4).
- **Sharing.** The 3:1 share between walked prefixes and later changes, and
  the per-kind rotation between families, are unchanged.

**New metrics:**

- `ironbgpd_bgp_outbound_walk_prefixes_walked{peer,afi}`
- `ironbgpd_bgp_outbound_walk_prefixes_remaining{peer,afi}`

Also:

- gRPC reads are now in the state-lock hold and wait histograms, as
  `kind="grpc_read"`, as are the remaining writers (`peer_add`,
  `peer_remove`, `replay_*`, `policy_forget`).
- The histogram buckets are finer around a few milliseconds.

**Tests.**

- **Model test.** The outbound model test adds:
  - bounded walk steps;
  - changes ahead of and behind the cursor;
  - a refresh oracle (everything held is re-advertised after the refresh).

  Two mutants fail it: one that leaves a change behind the cursor unmarked,
  and one where a refresh joins the current walk at its cursor. End-of-RIB
  is checked on the daemon's side: no other UPDATE goes once it is ready.
- **200,000-route dump against a loopback peer.** No hold exceeds the bound
  plus a stated tolerance, and a writer on another thread never waits longer
  than that. A block of a prefix the walk had yet to reach, and its unblock,
  reach the peer before End-of-RIB, behind what the connection had buffered.
  Two mutants fail these checks: one where a walk step visits the whole
  table in one hold, as before, and one where a change ahead of the cursor
  is left to the walk.
- **Both families.** A test checks that both families' later changes are
  served during a walk, at room sizes that are multiples of the share cycle.

**Capacity.** Against #379 on the same host (3 interleaved runs per build;
see `ironbgp-stress/results/2026-12-03-outbound-walk.md`), at 3M routes:

- the longest state-lock hold during a dump fell from up to 5 s to 4 ms or
  less;
- a block made mid-dump returned from the API in 3 ms (p50) and reached the
  receiver in 1.7 s, against 2.9 s;
- the dump took 4.0 s, against 5.2 s;
- RSS after the dump was 143 MiB lower.

Part of #281; the PR-1 gate stays open.

---

## 2026-12-03 (ironbgpd: split the UPDATE packer from the sender — issue #281, part 1)

Internal refactor with no change in behaviour. `flush_updates` and
`flush_updates_v6` now drain a lazy packer (`UpdatePackerV4` /
`UpdatePackerV6`, an iterator of UPDATEs) through `send_updates`, with the same
`try_send`, metrics and `PeerStalled` handling as before. Each UPDATE is built
only when it is about to be sent, so a full channel stops the building as it
did before, and memory stays at one UPDATE plus the grouped prefixes. Each
packed UPDATE carries the prefixes it covers. `pack_updates` /
`pack_updates_v6` take an optional message limit and return what they left
out as decisions; nothing calls them outside tests yet. The End-of-RIB markers
have builders of their own (`eor_ipv4`, `eor_ipv6`). This prepares paced
delivery for #281.

New tests apply the packed UPDATEs, encoded and decoded, to a model peer
(RFC 4271 §3.1). They check three things: the peer ends with the table the
decisions imply; every message fits 4,096 octets or, with RFC 8654, 65,535;
and packing with a limit, then its remainder, gives exactly the unlimited
packing. Another test checks that a flush builds no UPDATE after the channel
refuses one.

---

## 2026-12-03 (ironbgpd, ironbgp-session: paced outbound delivery; a full queue no longer resets a session — issues #281, #373)

**What was wrong.** Each UPDATE for a peer was built when the change happened
and put on a 256-message channel with `try_send`. If it did not fit, the
daemon reset the session with Cease / Out of Resources. A table dump that
needed more UPDATEs than the channel holds always overflowed: about 220,000
single-attribute routes at 4,096-octet messages, or 257 distinct attribute
sets. The dump started again on every reconnect, so the peer never kept any
route. Separately (#373), the channel was the peer's, not the session's.
UPDATEs queued while the event loop had not yet seen the old session end
were sent on the session that replaced it.

**What it does now.**

- **Queue per session.** Each Established session has its own UPDATE queue,
  created at Established and closed when the session ends. A producer is told
  `Closed`, not `Full`, and nothing queued for one session reaches the next
  (#373).
- **Pending prefixes, not queued messages.** The daemon keeps, per session
  and family, an ordered set of prefixes whose state at the peer may differ
  from the Adj-RIB-Out. Every producer marks prefixes in it: route changes,
  origination and withdrawal, policy changes, the initial dump, deferral
  release, and ROUTE-REFRESH (as a follow-up full pass, RFC 2918 §4).
- **Pump.** The event loop's pump builds UPDATEs from the Adj-RIB-Out at send
  time (RFC 4271 §3.1), so the peer is never sent an older version of a
  route. It sends only as many as the queue has room for. A prefix stays
  pending until its UPDATE is accepted.
- **A full queue waits.** When the queue is full, the event loop waits for
  room. The wait is a future it owns, not a spawned task, so a shutdown
  discards it (ADR-017), and the heartbeat pumps again as a fallback. A full
  queue never ends a session. The RFC 9687 SendHoldTimer remains what closes
  a session to a peer that reads nothing. The Out of Resources path is gone.
- **End-of-RIB.** It is sent once per session and family, the moment every
  prefix of the initial dump has gone, ahead of anything else (RFC 4724 §2,
  §4).
- **Changes during the dump.** A change made while the initial update is
  still going out does not wait for it. While both are pending, every three
  initial-update UPDATEs are followed by one of later changes. A new block or
  unblock after a restart or reset reaches the peer within a few UPDATEs of
  what is already queued, and the dump keeps at least three quarters of the
  room, so a stream of changes cannot hold back End-of-RIB either. A prefix
  that is in the initial update and changes before it is sent goes out once,
  as it is then.
  Each kind of turn rotates between IPv4 and IPv6 on its own, starting with
  the family not served last. So while both families have later changes
  pending they take every other later slot, whichever family is dumping.

The dump still marks the whole table in one pass under the write lock. A
paced walk is later work.

**New metrics:**

- `ironbgpd_bgp_outbound_pending_prefixes{peer,afi}`
- `ironbgpd_bgp_outbound_oldest_pending_seconds{peer,afi}`
- `ironbgpd_bgp_outbound_queue_full_total{peer}`
- `ironbgpd_bgp_initial_export_seconds{peer,afi}` (Established to
  End-of-RIB)

**Tests.**

- **Model peer.** A proptest applies random interleavings to a model peer:
  announce, replace, withdraw, room of 0–3 messages, ROUTE-REFRESH, export
  flips and reconnects. At quiescence the peer must hold export(Loc-RIB), with
  End-of-RIB once, the session never closed, and pending work no larger than
  the table. It also checks that End-of-RIB comes after every prefix of the
  initial update and is the next message once they are out, and that no
  prefix is sent more often than it changed. A mutant that sends the route
  as it was when marked fails this test, and so do the earlier orderings: one
  that let later changes starve End-of-RIB, and one that held them back until
  it had gone.
- **Two families.** A second proptest, over random queue sizes and room
  (multiples of the share cycle included), dumps either or both families
  with later changes pending in both. While the dump goes out, neither
  family's later changes may get two later slots in a row while the other's
  wait. A single rotation shared by both kinds of turn fails it.
- **Daemon and loopback peers.** These run the real daemon against
  hand-driven peers over loopback:
  - 300 distinct attribute sets reach a reading peer (this fails on the
    previous code with Cease / Out of Resources);
  - a slow reader;
  - churn during the dump, including a withdrawal of a prefix not yet sent;
  - a change made during a long dump, which reaches the peer before the dump
    ends;
  - ROUTE-REFRESH during the dump;
  - a stuck peer closed by the SendHoldTimer while a healthy peer is
    unaffected;
  - no gap reaching the hold time during a long dump;
  - a reconnect during the dump;
  - stopping the event loop with work owed.
- **Changed tests.** #374's isolation tests are no longer ignored. The
  stalled-peer tests now check that the change arrives on the same session
  once there is room, not that the session is reset.

---

## 2026-12-03 (ironbgp-e2e: receiving-router checks of an originated route's next hop — issue #280)

#280's acceptance gate asks for the next hop of a route given to `OriginateRoute` to be read
from the receiving router's own BGP table, for IPv4 and IPv6. New tests in
`originated_next_hop_receivers.rs` do that against FRR 10.7.1 and BIRD 3.4.1, with a new
harness, `ironbgp_e2e::receiving_next_hop`: ironbgpd with a preserving router, a
rewriting router and one peered only later, on one subnet. They cover the default eBGP
rewrite (ironbgpd's session address, or `local_ipv6` for IPv6), `originated_next_hop_v4/_v6
= "preserve"`, an EXACT request refused with `FAILED_PRECONDITION` and committing nothing,
an EXACT request accepted and received exactly, RFC 4271 §5.1.3's "SHALL NOT" for a next hop
that is the peer's own address, and an EXACT route never reaching a peer admitted later by an
export change or by a new session. Each expected value comes from the checklist and RFC 4271
§5.1.3, RFC 4760 §3 and RFC 2545 §3. All 12 pass. Three temporary daemon changes, which were
not committed, each make the tests fail (one of them only the eight tests that use the case it
breaks). The results are recorded in `PRODUCTION_READINESS.md`.

Each IPv6 router is now given time to get its link-local address first: FRR resets an IPv6
session that arrives before then, and ironbgpd redials only after ConnectRetry. The
harness runs ironbgpd from `IRONBGP_E2E_DAEMON_IMAGE` when it is set.

---

## 2026-12-03 (ironbgpd, ironbgp-rib: originated routes share equal attribute sets — ADR-025, related to #281)

Every originated route had its own copy of its communities and other rare
attributes, about 208 bytes per route, even when all of them were equal: about
595 MiB at 3M routes. `DaemonState` now interns them through a new
`RareAttrsInterner` (`ironbgp-rib`), so originated routes with equal
attributes share one allocation. `RareAttrs` derives `Eq` and `Hash`
(`UnknownAttribute` gains `Hash`), so only routes equal in every field share
one. Unused sets are swept after origination and withdrawal batches, so the
interner stays bounded under churn. Received routes are unchanged.

Nothing a peer is sent changes. A golden of the UPDATE bytes for a fixed set
of originations, toward a four-octet eBGP, a two-octet eBGP and an iBGP peer,
was recorded before the change and still matches. New tests show that equal
sets share one allocation and that sets differing in any field (each one,
including list order and the unsent `next_hop_required`) are never merged.
They also show that replaced and withdrawn sets are freed, and that churn
through many distinct sets stays bounded and ends empty.
Disabling the sweep, merging on communities alone, or not interning each
fails them.

---

## 2026-12-03 (tests: deterministic test harnesses — issues #327, #361, #253)

Test-only changes; no daemon behaviour changes.

- **#327:** `RoutePeer::take_over` no longer closes the peer's listener during
  the handshake and binds the port again afterwards, a window in which another
  process could take the port. The listener stays open and closes the daemon's
  dials as they arrive. `tests/harness.rs` binds the port inside that window;
  the old harness then panicked with `Address already in use` on every run.
- **#361:** end-to-end Docker networks get their subnets from one allocator
  (`ironbgp-e2e/src/subnet.rs`, DECISIONS.md ADR-021). Creating the network
  reserves the subnet, and Docker's overlap refusal is the lock between
  processes: only that refusal moves on to another subnet, at most 32 times.
  Any other error fails at once with Docker's message, which was discarded
  before. A failed `docker network rm` is reported. `tests/subnets.rs` starts
  six processes on the same subnet and checks that each gets its own.
- **#253:** `event_loop_drain_coalesces_rapid_burst` waits for the ten
  prefixes instead of sleeping. The manual-stop collision test waits for a
  test-only signal that the candidate's OPEN was validated. The large-UPDATE
  proptest generates only oversized cases, so it no longer aborts with "Too
  many global rejects". The loadtest soak-startup stand-in keeps the reserved
  sockets instead of releasing and rebinding them; the old version failed 9
  of 2,000 runs while other processes were binding free ports.
- Test ports chosen together are now distinct and free on both address
  families (`tests/common/ports.rs`). This applies to `Site::start`,
  `startup_failure.rs`, `check_command.rs`, `cross_feature.rs`,
  `gr_restart_gobgp.rs` and the supervision tests. The tests that need the
  daemon to come up retry on a collision the daemon reports.

---

## 2026-12-03 (ironbgpd, ironbgp-session: Peer De-configured on removal and the RFC 6286 BGP Identifier rules — issues #226, #99, #367)

`RemovePeer` sent Cease / Administrative Shutdown (6/2), plain or inside a Hard
Reset. RFC 4486 §4 says a speaker that de-configures a peer "SHOULD send ...
"Peer De-configured"". It now sends Cease / Peer De-configured (6/3), inside a
Hard Reset when the RFC 8538 "N" bit was exchanged, as before. A configured
`shutdown_message` is no longer sent on removal: RFC 9003 §2 allows one only
with subcode 2 or 4 (ADR-024). It is still sent when the daemon stops. The
other Cease send sites were audited against RFC 4486 §4 and are unchanged
(`RFC_AUDIT.md`).

The session refused BGP Identifiers that read as multicast or broadcast
addresses, the RFC 4271 §6.2 rule that RFC 6286 §2.2 replaced: only zero, or our
own identifier from an internal peer, is Bad BGP Identifier. They are accepted
now. A confederation Member-AS peer with our identifier is refused, since RFC
6286 §3 treats the whole confederation as one AS.

A connection collision between equal identifiers, which RFC 6286 allows between
external peers, kept the existing connection on both sides, so two speakers
could each close the connection the other kept. RFC 6286 §2.3: "the connection
initiated by the BGP speaker with the larger AS number is preserved". The
tie-break compares four-octet ASes when both OPENs carry the capability (RFC
6793 §4.1), otherwise the `my_as` fields.

Tests: `removal_is_a_hard_reset_exactly_when_the_n_bit_was_exchanged`,
`remove_peer_with_shutdown_message_sends_peer_deconfigured_without_it`,
`test_multicast_and_broadcast_shaped_bgp_ids_are_accepted`,
`test_confederation_member_with_same_bgp_id_is_rejected`,
`equal_identifiers_keep_the_connection_initiated_by_the_larger_as`, and four
two-speaker `equal_identifiers_*` tests in both arrival orders with two- and
four-octet ASes. Tests that asserted subcode 2 on removal, or the RFC 4271-only
rejection of multicast and broadcast identifiers, were corrected.

---

## 2026-12-03 (ironbgp-rib, ironbgpd: share the exported AS_PATH and pre-size the Adj-RIB-Out — issue #281)

**Shared `AS_PATH`.** `AdjRibOut::insert` stored a separate copy of the
exported `AS_PATH` for every route. That came to about 184 B per route per
peer, although a table exported with one attribute set carries a single path.
The copy came from `strip_confed_segments`, which allocated a new path on
every insert even when there was nothing to strip.

The function now strips only when the path has a confederation segment. It
still always strips one toward a peer outside the confederation (RFC 5065
§4.1 (c)(1), §5). A stored route whose path equals the previous one's now
shares that `Arc<AsPath>`.

**Pre-sized table.** The new `AdjRibOut::reserve` and `AdjRibOut::capacity`
let a table be sized up front. When a session is established, its new
Adj-RIB-Outs reserve room for the Loc-RIB. This happens after the previous
session's tables are freed, so the initial dump does not grow the hash table
step by step.

**Results.** At 3M routes with 4,096-octet messages
(`ironbgp-stress/results/2026-12-03-adj-rib-out-aspath.md`):

- with 1 receiver, steady RSS falls from 2,745 to 2,190 MiB, and the run's
  peak, including a session reset, from 3,302 to 2,246 MiB;
- with 2 receivers, steady RSS falls from 3,784 to 2,705 MiB, and the peak
  from 4,110 to 2,761 MiB.

**Tests.**

- A wire test checks that the UPDATEs built from the stored routes of a
  fixed export are byte-identical to those recorded on `main`. The export
  includes a route learned with an `AS_CONFED_SEQUENCE`.
- Unit tests cover:
  - sharing equal paths (`Arc::ptr_eq`);
  - unequal paths;
  - a stripped path not shared with its input;
  - no stripping toward internal peers;
  - copy-on-write independence;
  - `reserve`.
- A daemon test checks the reservation at Established and again after a
  reset.

The RFC 5065 citation for confederation stripping now names §4.1 (c)(1) and
§5. §5.1 covers NEXT_HOP.

---

## 2026-12-02 (ironbgpd: a route-reflection loop withdraws the route it replaces — issue #308)

When a reflector received an UPDATE from an iBGP peer whose ORIGINATOR_ID was
its own BGP Identifier, or whose CLUSTER_LIST held its CLUSTER_ID, it dropped
the whole UPDATE. The route the UPDATE replaced stayed in Adj-RIB-In and
Loc-RIB and kept being advertised, and withdrawals carried in the same UPDATE
were ignored.

RFC 4456 §8 says such a route "SHOULD be ignored", but a replacement still takes
the older route out of service (RFC 4271 §3.1 (b)), and withdrawn routes "SHALL
be removed from the Adj-RIB-In" (§9). The daemon now treats the announcements of
a looped UPDATE as withdrawn (reusing the RFC 7606 §2 withdrawal mechanism;
the UPDATE is well formed, so this is not an RFC 7606 error case) for IPv4 NLRI and
MP_REACH IPv4 and IPv6, and applies its withdrawals. The older route leaves
Adj-RIB-In, Loc-RIB and the FIB; another peer's route takes over or peers are
sent a withdrawal. An UPDATE that announces nothing is processed as sent, so RFC
7606 §5.2 still applies. Only the first ORIGINATOR_ID / CLUSTER_LIST counts (RFC
7606 §3(g)).

Unlike an AS_PATH-looped route (#138), which is kept in Adj-RIB-In as
ineligible, a reflection-looped route is not stored: it does not count toward
max-prefix and does not appear among retained rejected routes (DECISIONS.md
ADR-014).

Tests: `daemon::rr_loop_tests` (sole best withdrawn, another peer takes over, no
earlier route, withdrawals in a looped UPDATE, §5.2 reset, re-announcement, a
looped refresh of a Graceful Restart stale route followed by End-of-RIB) and
`ingress::tests` for the verdict and the rewrite.

---

## 2026-12-02 (ironbgp-session, ironbgpd: answer a peer's ROUTE-REFRESH — issue #301)

Issue [#301](https://github.com/dbrucknr/ironbgp/issues/301). `ironbgpd` advertised the Route
Refresh capability but sent nothing when a peer asked for its routes again. RFC 2918 §4: "the BGP
speaker shall re-advertise to that peer the Adj-RIB-Out of the <AFI, SAFI> carried in the message,
based on its outbound route filtering policy", and a request for a family "that the speaker didn't
advertise ... shall ignore such a message".

The FSM now emits `FsmOutput::RouteRefreshRequested` for a request for a family our OPEN
advertised, and the transport forwards it as the new `SessionEvent::RouteRefresh`.
The daemon re-evaluates the peer's IPv4 or IPv6 unicast table under its current export policy and
sends it through the same buffer and UPDATE channel as the table dump, so the overflow behaviour of
#281 applies unchanged; no End-of-RIB is sent after it (none is required). A refresh during RFC 4724
§4.1 selection deferral or from a session being reset is ignored by local choice. The Reserved octet
is "ignored by the receiver" (RFC 2918 §3): Enhanced Route Refresh (RFC 7313) is not supported, so a
peer's code 70 is ignored (RFC 5492 §3) and a nonzero octet does not stop a request. A ROUTE-REFRESH is now accepted whenever
our OPEN advertised the capability, as RFC 2918 §4 conditions sending on "received the Route Refresh
Capability from its peer"; it used to require the peer's capability too and answered with an FSM
Error otherwise.

Tests: `ironbgp-session` `fsm/route_refresh_tests.rs` and `tests/route_refresh.rs` (raw frames
over TCP); `ironbgpd` `daemon/route_refresh_tests.rs`, which checks the UPDATEs the peer is sent,
export-policy filtering, unnegotiated and unadvertised families, deferral and closing sessions, and
that an oversized refresh stalls and resets the peer like a dump. Not verified against a live peer.

---

## 2026-12-02 (docs: route-origination deployment profile template — issue #278)

The route-origination readiness epic (#275) had no description of the deployment it tests, so
its deadlines and failure expectations were provisional guesses. `ROUTE_ORIGINATION_PROFILE.md` is
a public, organization-agnostic template: each parameter (families, enforcement direction, how a
router recognises a block, session settings, scale, expiry and reconciliation, failure policy per
failure, latency targets, management exposure, router software) records a lab default, what this
repository's tests, issues and RFC clauses already show, or `unknown` with the question an
operator must answer. It lists every provisional deadline in the workflow issues and which
parameter replaces it. It states what the recorded decisions on #280, #282 and #281 (ADR-018 to ADR-020) settle and that none of the changes they require is implemented. Linked from
`PRODUCTION_READINESS.md` and the README. Documentation only; no code or test changes.

---

## 2026-12-02 (docs: README performance section — #324 figures, method and scope)

The README still reported the pre-#324 single-peer figures (2.45 s, 1,241 MiB).
It also had a blanket "Apple M2 Max" line above Intel/Linux measurements. The
section now has a before/after table against `main` (`1873641`) for one peer
(median of 5) and a separate one for 1–8 concurrent peers (one run each). It
names the hardware, the exact RIS dump (date and SHA-256), the timer boundaries
(first UPDATE written → End-of-RIB applied), the correctness gate that fails a
run that loses routes, and the equivalence check. It also states what the
figures do not cover: outbound (#281), kernel FIB programming, real networks,
other hardware, other daemons. Each section now names its own hardware.

---

## 2026-12-02 (ironbgpd, ironbgp-rib, ironbgp-client, ironbgp: the next hop given to OriginateRoute — issue #280, ADR-018 in DECISIONS.md)

`OriginateRoute` took a `next_hop` and the daemon replaced it with its own address toward every
eBGP peer, as RFC 4271 §5.1.3 says to by default, while the call returned success and nothing said
so. Under IPv6 it ignored the next hop altogether, and BIRD rejects `::` from an iBGP peer.

The default is unchanged. Now:

- **A per-peer, per-family setting**, `originated_next_hop_v4` / `originated_next_hop_v6` =
  `"rewrite"` (default) or `"preserve"`, in the config file, on `AddPeer` and in `GetPeer`. A
  preserving peer is sent a route the daemon originated with the next hop it was given, whatever
  the peer's type and `next_hop_self`, and an eBGP peer so set needs no `local_ipv6`. Preserve is a
  configured deviation, not something the RFC authorises: §5.1.3 allows a third-party next hop
  toward an eBGP peer only when the peer shares a subnet with it, which the daemon does not know and
  does not check. "A route originated by a BGP speaker SHALL NOT be advertised to a peer using an
  address of that peer as NEXT_HOP" still holds under it. Routes learned from peers are untouched.
- **`next_hop_requirement`** on `OriginateRoute`: `EXPORT_POLICY` (default) or `EXACT`. An exact
  request that any established peer, among those export policy lets receive the route, would not be
  sent exactly that next hop is refused with `FAILED_PRECONDITION` naming the peers, before anything
  is committed; `OriginateRoutes` refuses the whole batch. A session that comes up later, or an
  export policy changed later, is never sent this originated route with a different next hop: it is
  withheld, with a warning. A successful call therefore never means this route was advertised with a
  different next hop. EXACT constrains exports of this locally originated route only: it does not
  constrain a competing learned route for the same prefix, and it does not require this route to
  win best-path selection (where a learned route is selected, peers are sent that route, with its
  own next hop).
- **The next hop actually advertised** is returned by `OriginateRoute` and `OriginateRoutes` (per
  prefix) and listed by `ListOriginatedRoutes` (`Route.advertised_next_hops`, `next_hop_required`),
  read back from each peer's Adj-RIB-Out.
- **`OriginateRoutes` refuses conflicting duplicates**: two entries for the same prefix (host bits
  ignored, both families) with different routes fail the batch with `INVALID_ARGUMENT` before
  anything is committed, so a later entry can no longer replace an earlier, already-validated
  `EXACT` one. Identical repeats are accepted as one route.
- **Feature negotiation**: a new read-only `DaemonService.GetFeatures` RPC lists the request
  behaviours the daemon implements. proto3 has an older daemon ignore fields it does not know and
  report success, so `ironbgp-client` asks first and does not send an `EXACT` origination
  (single or batch) or an `AddPeer` with a `preserve` setting to a daemon that does not list the
  feature (or answers `UNIMPLEMENTED`): it returns the new `ClientError::Unsupported` instead.
  Default requests go to older daemons as before.
- **What success and `advertised_next_hops` mean**: a successful origination
  acknowledges local acceptance only, not that any peer received or installed the route, and
  `advertised_next_hops` is a per-prefix observation of the Adj-RIB-Out, not a delivery receipt (an
  entry can be a better learned path, or an earlier advertisement while MRAI holds a newer one
  back). Documented in the proto, the client and the READMEs; the per-peer eligible / queued / sent
  / suppressed status that ADR-018 item 6 asks for is **not implemented**; it is tracked in
  [#359](https://github.com/dbrucknr/ironbgp/issues/359), and ADR-018 is partially implemented
  until then.
- IPv6: the requested next hop is honoured toward iBGP and confederation peers and toward eBGP
  peers set to preserve; an IPv6 exact request must name an address.
- `ironbgp-client`: `OriginatedNextHop`, `NextHopRequirement`, `AdvertisedNextHop`;
  `originate_route` returns the advertised next hops and `originate_routes` an
  `OriginateRoutesOutcome` (**breaking**; see the migration note below). CLI: `peer add
  --originated-next-hop-v4/-v6`, `route originate --exact-next-hop`, and the next hops printed by
  `route originate`, `route list-originated` and the detail views.
- Black holes: prefer the RFC 7999 community; signalling by next hop stays supported (documented).

**Migration (`ironbgp-client`, source-breaking).** The new error variant, the changed
origination return types and the new request fields are one coordinated breaking change to the
client API; the client's 0.1.0 is published on crates.io, so this ships as **0.2.0**, not a
0.1.x patch.

- `ClientError` gains `Unsupported(&'static str)`. An exhaustive `match` on `ClientError` needs a
  new arm. It means the request was refused locally, before anything was sent, because the daemon
  does not implement the feature; it is not a remote RPC failure.
- `IronbgpClient::originate_route` and `DaemonClient::originate_route` return
  `Vec<AdvertisedNextHop>` instead of `()`; `originate_routes` returns `OriginateRoutesOutcome`
  instead of `u32` (the count is `outcome.count`). Custom `DaemonClient` implementations must change
  both method signatures, and callers that bound or discard the old result may need updating.
- New public fields on structs that are not `#[non_exhaustive]`, so struct literals must set them:
  `OriginateRouteParams::next_hop_requirement` (`NextHopRequirement::ExportPolicy` keeps the old
  behaviour), `AddPeerParams::originated_next_hop_v4` / `_v6` (`OriginatedNextHop::Rewrite` keeps
  the old behaviour), and, for code that builds them (test doubles, say),
  `PeerState::originated_next_hop_v4` / `_v6` and `Route::advertised_next_hops` /
  `next_hop_required`.
- `IronbgpClient` gains an inherent `add_peer`, which the `DaemonClient` implementation calls,
  so both run the same feature check. Code calling `add_peer` through the trait is unaffected.

Tests: RFC-derived unit tests for both families in `ironbgp-rib` and
`daemon/originated_next_hop_setting_tests.rs` (25 tests: default, preserve, SHALL NOT, learned routes, exact
refusal and its all-or-nothing batch, conflicting duplicates, withholding for a later session and
policy, and, for IPv4 and IPv6, that EXACT does not bind an iBGP-learned route that wins on
LOCAL_PREF: it is exported as usual, the readback shows its next hop, and only once it is withdrawn
is the originated route sent, exactly, to compatible peers and withheld from a rewriting one), and
`ironbgpd/tests/originated_next_hop.rs`, which asserts the NEXT_HOP a mock peer receives from the
real daemon for eBGP (preserve; the SHALL NOT case; an exact request) and iBGP. `RFC_AUDIT.md`'s
row recording the unconditional rewrite as a deliberate default is updated. Not done: the shared-
subnet condition is not enforced (the daemon does not know its peers' subnets, [#351](https://github.com/dbrucknr/ironbgp/issues/351));
the per-peer readback of ADR-018 item 6 ([#359](https://github.com/dbrucknr/ironbgp/issues/359));
and IPv4 and IPv6 runs against an established receiving router (FRR, BIRD), recorded in
`PRODUCTION_READINESS.md`. #280 stays open until those are recorded.

---

## 2026-12-02 (ironbgp-mrt: the exact check compares destinations, not raw prefix bytes)

Follow-up review of #324: the prefix-by-prefix check keyed each dump entry by
its raw prefix bytes, while the daemon reports the network address. RFC 6396
§4.3.2 stores the prefix as an UPDATE does, and RFC 4271 §4.3 makes the bits
after the prefix length irrelevant, so a valid record for `/25` can hold
`203.0.113.255` and name `203.0.113.128/25`. Such a route was installed but
reported as "left out", and the run exited 1 — a false failure (the RIPE
RIS dump used for the measurements has none).

`RibEntry::destination` clears the padding bits (`RibEntry::network`), and
the check keys every entry by it. The bytes sent on the wire are unchanged,
so replays still exercise the daemon's own canonicalization. Tests:
`destination_ignores_padding_bits` (two encodings of one `/25` are one
destination; `/9`, `/32`, `/0`), `parse_keeps_raw_padding_and_destination_masks_it`.
Live control: a one-route dump holding `203.0.113.255/25` replays with
`Loc-RIB: 1`, no mismatch, exit 0.

---

## 2026-12-02 (ironbgp-session, ironbgpd: MP_REACH_NLRI / MP_UNREACH_NLRI encoded first — issue #310)

`send_mp_reach_v6` appended `MP_REACH_NLRI` after the other path
attributes, and the UPDATE encoder wrote attributes in the order it was
given, so a reflected IPv6 announcement put `MP_REACH_NLRI` sixth of six.
RFC 7606 §5.1: "The MP_REACH_NLRI or MP_UNREACH_NLRI attribute (if present)
SHALL be encoded as the very first path attribute in an UPDATE message."

The encoder (`encode_path_attributes` in ironbgp-session) now writes
`MP_REACH_NLRI` and `MP_UNREACH_NLRI` before every other attribute, whatever
their position in the list, and keeps the other attributes in order; an
`AS4_PATH` or `AS4_AGGREGATOR` it adds for a two-octet peer comes after
them. Every UPDATE the daemon sends goes through that encoder: IPv6
announcements (learned, reflected, originated and the full-table dump),
IPv6 withdrawals and the IPv6 End-of-RIB. `send_mp_reach_v6` also builds its
list with `MP_REACH_NLRI` first, so the message the daemon queues is already
in wire order.

Tests: `src/message/mp_nlri_order_tests.rs` in ironbgp-session compares
against hand-written bytes and checks that UPDATEs with `MP_REACH_NLRI` /
`MP_UNREACH_NLRI` after other attributes are still accepted on receipt
(§5.1: "MUST still be prepared to receive these fields in any position");
`prop_mp_reach_is_the_first_attribute_on_the_wire` covers arbitrary
attribute lists at either ASN width. In ironbgpd,
`daemon/tests/mp_nlri_first_on_wire.rs` encodes what the reflection, eBGP
(two-octet peer), full-table-dump and End-of-RIB paths queue and reads the
attribute order from the bytes.

The encoder puts the MP attributes first with two filtered passes over the
list rather than partitioning it into two temporary vectors, so an UPDATE
with no MP attributes allocates nothing extra.

`RFC_REQUIREMENTS.md` now marks RFC 7606 as partial (⚠️): the receive-side
gaps found while working on this, tracked in #353 (malformed
`MP_REACH_NLRI` / `MP_UNREACH_NLRI`, §3(j), §5.3, §7.11) and #354
(attribute length overrun, §4), are listed as open in
`ironbgp-session/RFC.md`.

---

## 2026-12-02 (ironbgpd: `/metrics` binds loopback by default, new `metrics_address` — issue #307)

**Breaking change.** With `[daemon] metrics_port` set, `/metrics` was served on `0.0.0.0`
with no authentication or TLS and no way to choose the address, while the management API
and the health endpoints already defaulted to loopback. Its series are labelled by peer
address, so anything that could reach the port could read them.

New `[daemon] metrics_address` (an IP address; default `127.0.0.1`) says where the
endpoint listens, as `health_address` does for `/livez` and `/readyz`. `metrics_port` is
unchanged and still the only thing that enables the endpoint: `metrics_address` alone
serves nothing, and an address that is not an IP address stops the daemon at startup with
the parser's message. No deprecated spelling is kept, since nothing was renamed.

**What to change when upgrading.** A deployment scraped from another host, or through a
published container port, must set `metrics_address`, or its scrapes are refused:

```toml
[daemon]
metrics_port    = 9179
metrics_address = "192.0.2.10"   # the address Prometheus scrapes; "0.0.0.0" for every IPv4 address
```

A container that is scraped from outside needs `"0.0.0.0"` (or its own address), because
Docker forwards a published port to the container's address and not to its loopback.
Scrapers on the same host are unaffected. Any address that is not loopback, a wildcard
included, makes the daemon log a warning at startup; restrict the port with a firewall
(`ironbgpd/README.md`, "Where `/metrics` listens").

The listener's address now lives in `ironbgpd/src/metrics_endpoint.rs`.

Tests: `ironbgpd/tests/metrics_bind.rs` runs the real daemon and dials it at loopback
and at another address of the host: the default and `127.0.0.1` refuse the other address
(checked to fail when the default is made `0.0.0.0`), `0.0.0.0` and the other address
answer there, and an address logs the warning exactly when it is not loopback (so the
`127.0.0.2` fallback on a host with no route out, also checked on its own, logs none).
The reasons for the default are ADR-013 in `DECISIONS.md`. The e2e metrics harness sets
`metrics_address = "0.0.0.0"` for its published port.

---

## 2026-12-02 (ironbgp-session: a late outbound dial no longer replaces an adopted inbound connection, and collision candidates get our OPEN — issues #364, #366)

In Connect the session dials the peer. If the peer's own connection arrived
first, the session adopted it, sent its OPEN on it and moved to OpenSent, but
left the dial running. When the dial completed, the session silently replaced
the adopted connection with it: the peer saw our OPEN and then a close with no
NOTIFICATION, and the session waited on a connection on which no OPEN had been
sent. If the dial failed instead, the failure was taken as a TCP failure of the
adopted connection and the session moved to Active without closing it. This
caused the `replay_gate` flake (14 failures in 40 runs under load).

RFC 4271 §8.2.2 makes the adopted connection the session's connection (Connect
and Active, Event 17), and in OpenSent says a later Tcp_CR_Acked (Event 16)
means "a second TCP connection may be in progress. This second TCP connection
is tracked per Connection Collision processing (Section 6.8) until an OPEN
message is received." The session now does that. In OpenSent or OpenConfirm a
late dial is staged as a §6.8 collision candidate, like a second inbound
connection. In Established it is closed (§6.8: "a connection collision with an
existing BGP connection that is in the Established state causes closing of the
newly created connection"). A late dial failure is ignored. A ConnectRetry in
Connect aborts the previous dial before starting a new one (§8.2.2 Connect,
Event 9).

§6.8 retains "the connection initiated by the BGP speaker with the
higher-valued BGP Identifier". The resolution now applies that to which side
initiated the candidate. A late dial (ours) wins when the local identifier is
higher, and an inbound candidate wins when the peer's is higher, as before.

Every §6.8 collision candidate, inbound or our own late dial, is now sent our
OPEN as soon as it is staged (issue #366). Candidates used to stay silent until
adopted. Two ironbgp speakers that each held the other's connection as a
candidate then waited on each other until the 240 s OpenSent hold timer
expired. That happened when both adopted the inbound connection first, or both
adopted their own dial first. RFC 4271 §8.2.1 instantiates a state machine "for
each incoming connection", which sends an OPEN on Event 16 or 17 (§8.2.2), and
§6.8 resolves the collision "Upon receipt of an OPEN message". An adopted
candidate is not sent a second OPEN. A candidate that is not kept now has our
OPEN, so it gets a NOTIFICATION before it is closed:

- Cease / Connection Collision Resolution when it loses §6.8, including against
  an Established connection;
- Cease / Connection Rejected (RFC 4486 §4) when it is not a collision;
- Hold Timer Expired when its OPEN never arrives;
- the stop's own NOTIFICATION when the session is stopped.

A candidate whose connection fails before its OPEN arrives is adopted, not
rejected. GR-reconnect candidates (RFC 4724 §4.2) are unchanged.

Tests: `transport::late_dial_tests` covers a late dial succeeding (with no OPEN
from the peer, against a higher-ID peer, and against a lower-ID peer) and
failing in Connect, both outcomes after Established, the ConnectRetry abort, and
the identifier rule. `two_sessions_that_adopt_inbound_first_both_establish` and
`two_sessions_whose_dials_complete_first_both_establish` run two real sessions
against each other over crossed loopback connections, and both fail without
the fix. Every behavioural test fails without the fix.

---

## 2026-12-02 (ironbgp-loadtest: head-to-head against BIRD, FRR and GoBGP on a real table)

New binary `headtohead` and recipes `just headtohead-images` / `just headtohead
<dump>`: the same full-table workload — 1, 4 or 8 eBGP peers, each replaying
one real collector peer's table from an MRT dump, chosen by its Peer Index (RFC
6396 §4.3.4) — against ironbgpd and the current releases of BIRD (3.4.1,
built from source by `ironbgp-loadtest/headtohead/Dockerfile.bird`), FRR
(10.7.1, FRR's image) and GoBGP (4.12.0). Completion is the moment every peer's
sentinel route appears in the daemon's own table, polled by exact lookups;
memory and CPU are read from the BGP process the run started (the spawned
ironbgpd, or the process inside the run's container). Every run is bounded
by one deadline, waits for the CPU to cool first, and a failed run is listed in
the report and makes the command exit 1. Configurations are matched (passive,
multihop, import all, export none, no kernel installation) and the departures
each daemon needed are documented.

Results, method and caveats are in `ironbgp-loadtest/HEADTOHEAD.md`, and a
summary in the README's Performance section, which also gets current `just mrt`
figures. In short, on one i9-13900K with the CPU at its `performance` setting:
ironbgpd converges fastest from one peer, is level with GoBGP at four, and
uses the least CPU at every size; GoBGP is fastest at eight peers using about
15 cores; BIRD 3 uses the least memory at every size. Under a balanced power
profile ironbgpd took 2.4 times as long at one peer while BIRD did not
change (issue #357); the harness reports the CPU governor and EPP with every
result. FRR at defaults stalls reading for about 28 s per run once its input
queue fills; with `bgp input-queue-limit` raised it is reported separately.
Inbound only: outbound is not compared (issue #281).

`ironbgp-mrt` gains `read_mrt_peer_views` (with `mrt::parse_peer_views`,
`peer_entry_counts`, `fullest_peers` and a prefix `Window`), which reads each
collector peer's routes by Peer Index. It replaces `read_mrt_views`, which took
the `i`-th RIB entry of every prefix and so mixed collector peers within one
"view". The `equivalence` harness uses it too: each loader now replays one real
collector peer's table, and `--skip`/`--limit` still select a window of the
dump's prefixes.

---

## 2026-12-02 (ironbgp-session, ironbgpd: a failed handshake keeps routes retained for Graceful Restart — issue #218)

While a Graceful Restart peer's routes were retained, a new connection that
reached OpenConfirm and then got a NOTIFICATION or lost TCP flushed them. The
session reported `SessionTerminated` for a connection that never reached
Established, and the daemon, finding no Graceful Restart capability for it,
took the flush path.

RFC 4724 §4.2 bounds retained routes by "If the session does not get
re-established within the "Restart Time" that the peer advertised previously",
and RFC 8538 §2 applies a new OPEN's parameters "once the session has
transitioned into ESTABLISHED state". A failed handshake re-establishes nothing,
so it now leaves the retained routes and the original Restart Time deadline
alone, in every state before Established and whatever NOTIFICATION ended it,
Hard Reset included. RFC 8538 §3.2 ("Whenever a BGP speaker receives a Hard
Reset") does not say whether a Hard Reset on a connection that never reached
Established also ends routing state kept from an earlier session; keeping it is
this implementation's interpretation (ADR-016), and the Restart Time and stale
timer still bound the routes.

* `ironbgp-session`: OpenConfirm no longer emits `SessionTerminated` on a
  NOTIFICATION or TCP failure, matching its other failures, OpenSent, Connect
  and Active, and the event's documented meaning ("after being Established").
* `ironbgpd`: a `Terminated` that arrives while a restart window is open and
  no session has been Established since is ignored.

Tests: `daemon::gr_handshake_failure_tests` runs a real session and the event
loop over loopback for a TCP failure and a NOTIFICATION in OpenSent, and a TCP
failure, a Cease and a Hard Reset in OpenConfirm; it also checks the daemon's
decision for every termination reason. The deadline is compared with the next
`Established` held back from the event loop and after the loop has handled
everything queued before it, so a failure event that re-arms the deadline fails
the test however late it is processed. `fsm::tests::no_failure_before_established_reports_a_terminated_session`
covers Connect, Active, OpenSent and OpenConfirm.

---

## 2026-12-02 (ironbgp-e2e: peers updated to GoBGP 4.12.0, BIRD 3.4.1, FRR 10.7.1)

- The e2e suite now runs against GoBGP 4.12.0 (was 4.6.0), BIRD 3.4.1 (was
  Debian bookworm's BIRD 2.0.12) and FRR 10.7.1 (was Debian bookworm's
  FRR 8.4.4). BIRD is built from the release tarball and FRR comes from FRR's
  official image, so both versions are pinned (`BIRD_VERSION`, `FRR_VERSION`
  build arguments) instead of following Debian's package.
- `get_bird_next_hop` reads BIRD 3's `bgp_next_hop:` attribute line as well as
  BIRD 2's `BGP.next_hop:`, and no longer depends on the attribute lines being
  indented.
- Corrected: FRR does not send a NOTIFICATION when its container is stopped.
  A capture against FRR 10.7.1 shows only a TCP FIN. The FRR stop test, now
  `gr_phase2_frr_stop_without_notification_opens_gr_window`, checks the
  RFC 4724 TCP-loss path with the N bit exchanged; RFC 8538 §4's
  non-Hard-Reset NOTIFICATION path is covered by unit tests only. The FRR
  config drops `neighbor X graceful-restart-notification`, which FRR 10.7.1
  rejects as an unknown command (it advertises the N bit without it).
- `PRODUCTION_READINESS.md` records this upgrade as interoperability evidence,
  not a closed gate: revision, peer versions and image digests, CI run and
  results, and how they differ from the by-hand captures. Two gaps are named:
  RFC 8538 §4's non-Hard-Reset NOTIFICATION path has no e2e test (#360), and
  per-test Docker subnets can collide, so a pass after a retry is qualified
  (#361).

---

## 2026-12-02 (docs: reconcile READMEs, rustdoc and RFC.md files with the code — issues #74, #78, #83, #94, #113, #121, #259)

Documentation only; no library or daemon behaviour changed. Each claim was
checked against the current code, and coverage claims against the RFC text.

- `ironbgp-client`: the README's Rust examples are now compiled as
  doctests (three did not compile). The service list, method table,
  `DaemonClient` bounds, `peer_gr_restart_time` (RFC 4724 §3, §4.2), the
  attributes `Route` carries, and watch-stream semantics are corrected.
- `ironbgp-policy`: evaluation stops at the first Accept or Reject; a
  matching Next term keeps its changes. Prefix lists test the whole range
  against the union of entries. New doctests prove both. RFC.md no longer
  cites a nonexistent `BlackholeCondition` or test names.
- `ironbgp-rib`: RFC.md cites real files and tests; step 9 (route age)
  and step 6 (MED neighbour AS, #70) are marked partial. The README states
  what callers must validate before selection, and that steps 1 and 8 are
  implemented through the `NextHopOracle`.
- `ironbgp-rpki`: RFC.md marks timer and reconnect handling partial
  (#93), records the duplicate-announcement and Error Report gaps (#92,
  #229), and corrects the ASPA citation (RFC 9582 is the ROA profile).
- `ironbgp-types`: documents raw versus validated representations,
  NO_EXPORT / NO_EXPORT_SUBCONFED per RFC 1997, `Asn::PUBLIC_MAX` as a
  threshold (RFC 5398), and the extended-community layout (RFC 4360, 7153).
- `ironbgpd`: the README no longer says malformed attributes reset the
  session, lists the real gRPC services (no WatchService; RpkiService
  added), and documents `local_ipv6`, `cluster_id` and `is_rr_client`.
  RFC.md's collision rows and session RFC.md's RFC 9234 rows no longer list
  fixed gaps.
- `README.md`: the Docker example named peers by host name, which the
  daemon rejects ("invalid IP address syntax"); it now uses fixed addresses.

---

## 2026-12-02 (ironbgpd: coordinated shutdown on SIGINT and SIGTERM, and no session before every listener is bound — issue #233)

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

`ironbgp-session`: `SessionEvent::Retired` now carries a `NotificationDelivery`
(`NotOwed`, `Written` or `NotWritten`) for the NOTIFICATION last asked of the session, and is
emitted only after the closing connection has written it or given up.

Startup now starts no session until the management server, the health listener and a BGP
listener are bound, so a failed start dials nobody.

Documented in `ironbgpd/README.md` ("Stopping ironbgpd"), `ARCHITECTURE.md`
("Shutdown") and `PRODUCTION_READINESS.md` (PR-3). Tests: `shutdown::*`,
`daemon::supervision_tests` (the sequence over mock sessions and a recording kernel,
including a session that never closes and a second signal), `fib::tests::finishing`,
and the real-process `ironbgpd/tests/shutdown.rs` (idle, mid-convergence, a Graceful
Restart stale-route window, the replay hold, SIGINT, and the N-bit shapes) and
`tests/startup_failure.rs` (nothing dialled when a port is taken). Kernel route removal on
a real kernel is not covered by a real-process test: it needs `CAP_NET_ADMIN`, which
those tests refuse to run with.

`ironbgp-e2e`: `wait_for_gobgp_rib_withdrawn` (and `_v6`) no longer take a failed
`docker exec`, a failed `gobgp` run or unreadable output for a withdrawn route. They read
`gobgp global rib -j` and count the prefix absent only from a successful observation
(`gobgp_rib_holds`), and fail at once otherwise. `wait_for_gobgp_rib_withdrawn_by` takes a
deadline fixed by the caller. The SIGTERM test checks that Graceful Restart was negotiated
for IPv4 unicast (`gobgp_gr_negotiated_for_ipv4_unicast`), that `docker stop` succeeded,
and that GoBGP dropped the route within 15 s of the signal.

---

## 2026-12-02 (ironbgpd: the whole configuration is validated before anything starts, and `ironbgpd check` — issue #234)

A configuration got no comprehensive check before the daemon bound sockets and spawned
sessions. Two peers with one address started two sessions over shared per-peer state;
the file accepted values that `AddPeer` refused (AS 23456); settings that could not
work (a BGP Role on an iBGP peer, TCP MD5 toward an IPv6 peer that must be enforced) were
logged or noticed only when a session failed to come up.

`Config::validate()` now runs, with the filesystem checks, before any socket is bound,
task spawned, kernel route touched or file written, and, once the file has decoded,
returns every problem together. The sidecar's peers are merged in first, so the daemon is checked as it will
run, and an error on a saved peer names the sidecar. `AddPeer` runs the same per-peer
rules, so a peer cannot be added that the file would be refused for.

`ironbgpd check <config>` runs exactly that, changes nothing (the sidecar's
permissions included), and exits 0 or 1. `ironbgpd <config>` runs it as its first
step and prints the same message.

Refused (RFC clauses in `ironbgpd/README.md`, "Checking a configuration"): AS 0
(RFC 7607) and AS_TRANS (RFC 6793) as any identity; BGP Identifier 0.0.0.0 (RFC 6286
§2.1); hold time 1 or 2 (RFC 4271 §4.2); `connect_retry_time = 0`; a repeated peer
address; an address no peer can have; peer `port = 0`; `role` on an iBGP peer
(RFC 9234 §4), `is_rr_client` on an eBGP peer (RFC 4456 §4), `confederation_member`
without or against the confederation (RFC 5065 §4); TCP MD5 toward an IPv6 peer under
`tcp_md5_enforcement = "required"` (RFC 5925 §8); two listeners on overlapping addresses
and one port (each at the address it binds: `metrics_address`, `health_address`, the
management address, and every address for BGP); a `fib_journal`, sidecar or management file that cannot be used.
Warnings, not errors: Last ASNs as `local_as` (RFC 7300 §5 says "SHOULD NOT" treat them
as errors), a Restart Time over 4095 (clamped as before), a listener port of 0, limits
that do nothing.

Syntax, type and credential-construction errors stop decoding at the first error: a file
that is not TOML, a value of the wrong type, or an `md5_password` that is empty or over 80
bytes (ADR-015: `Md5Password` stays a validated type that never holds an unchecked
secret; diagnostics never print the password). Once decoding succeeds, the remaining
errors are collected together; AS 0 and a zero BGP Identifier are no longer refused by
the parser but reported with everything else. The journal and sidecar checks follow how they are written (a new
file renamed over the old one): their directory must be writable and a leftover temporary
file usable, while the file itself need not be writable.

**Behaviour changes to know about.** A configuration that only logged a warning before
(role on an iBGP peer, `is_rr_client` on an eBGP peer, `confederation_member` with no
`confederation_id`) is now refused; `check` names each. The README no longer says a
loopback BGP Identifier is refused by the RFC: RFC 6286 §2.1 requires only non-zero.
A peer named in both the file and the sidecar is still one peer, the file's, now with a
warning at `check`; the saved entry and its stored policy restrictions are kept (ADR-015,
accepted; issue #234 asked for an error).

Proof: `src/validation/tests.rs` (each rule from its clause, accepted and refused
cases, and that errors found after decoding come together), `src/preflight.rs` (sidecar and file
together, nothing created, the sidecar's mode untouched), `grpc.rs`
(`add_peer_applies_the_same_rules_as_the_config_file`), and `tests/check_command.rs`,
which runs the real binary: `check`'s exit status and messages, a refused start
printing the same message, binding no port and writing no file, and a valid
configuration still starting.

---

## 2026-12-02 (ironbgp CLI: `peer add` and `peer remove` reach the daemon — issue #316)

`ironbgp peer add --address <IP> --remote-as <ASN>`, the form the README documented,
failed with `gRPC error Unknown error: transport error` and sent nothing to the daemon.
`--address` is a global option naming the daemon's endpoint, and `peer add`'s own `--address`
(the peer) and `peer remove`'s positional `address` had the same clap argument id, so the peer's
IP replaced the endpoint and was dialled as the daemon. Reproduced against a real `ironbgpd`:
`peer add` and `peer remove` both failed, with the endpoint in `IRONBGP_ADDRESS` or passed as
`--address <URL>`. The CLI's tests did not see it: they parsed the command line, or ran against a
mock that ignores where it is told to connect.

The peer is now a positional argument, as in `peer get`, `peer remove` and `policy set-import`:
`ironbgp peer add 10.0.0.3 --remote-as 65003`. `peer remove 10.0.0.3` is unchanged on the
command line. Because `--address` is accepted on every subcommand, the old spelling
`peer add --address 10.0.0.3 …` would still parse, as a daemon endpoint, and fail again with
`transport error`. `--address` therefore now refuses a value without a scheme (which could never
connect), and for a bare IP address says what to write instead: `--address is the daemon's
endpoint URL, e.g. http://127.0.0.1:50051; to name a peer, give its address as an argument, e.g.
`ironbgp peer add 10.0.0.3 --remote-as <ASN>``. Exit status 2, nothing sent. A `host:port`
without `http://` never worked either; it now fails at once and says why instead of with
`transport error`.

Tests: `ironbgp` parse tests for `peer add` and `peer remove` with no `--address`, with it
before the subcommand and after it; `no_subcommand_argument_shadows_a_global_argument` walks the
whole command tree (it fails if any subcommand argument reuses a global argument's id, which
`Command::debug_assert` does not check); a `run_with` test that the connect closure receives the
daemon URL, not the peer; and `ironbgpd/tests/cli_peer_commands.rs`, which drives the real
`ironbgp` binary against the real `ironbgpd` for add and remove for IPv4 and IPv6 peers with
the endpoint in the environment, before and after the subcommand, checks the daemon's own peer list,
and checks that the old spelling is refused with the message. That test fails on the previous CLI
(the old spelling gives `transport error`, exit status 1). `ironbgp/README.md` is updated.

---

## 2026-12-02 (ironbgpd tests, CI: IPv6 port race in supervision tests; e2e job time limit)

Three supervision tests held a port on IPv6 by taking one the system had
chosen free on IPv4 and binding `[::]` to the same number. Another test can
hold that number on IPv6, and the bind then failed with `Address already in
use` (`a_port_taken_before_the_daemon_binds_it_is_replaced`, MSRV job on
#326). An IPv6-only port is now chosen by the system on IPv6
(`taken_v6_port`), and a port held on both families is chosen again when its
IPv6 bind fails (`taken_dual_port`).

The End-to-end (Docker) job's limit goes from 20 to 30 minutes. A change to
`Cargo.lock` invalidates the cached dependency layer of the `ironbgpd`
image, which then builds in about 11.5 minutes instead of 6; on #326 every
e2e test passed, but the job was cancelled 31 seconds past the limit.

---

## 2026-12-02 (ironbgp-stress: `capacity` harness for large origination with receiving peers)

New `capacity` binary (`just capacity`): ironbgpd and GoBGP 4.12 originate
1–4M IPv4 prefixes with identical attributes through their APIs and advertise
them over eBGP to one or two BIRD receivers. Phases: origination, advertisement
to the receivers, bursts on the full table, a session reset with the other
peer checked for disturbance, and (ironbgpd) restart and replay through
`CompleteReplay`. Every verdict is read from the receivers' own tables; a
count that does not reach its target, an unexpected session drop or low host
memory fails the run. First results: an ironbgpd table dump that needs more
than 256 UPDATEs resets the session (issue #281), which with 4,096-byte
messages is any table above about 208,000 such routes.

Each report opens with the run's context (commit, CPU, RAM, kernel, OS,
Docker version, image tags). Recorded runs are kept in
`ironbgp-stress/results/`: one report per run, with its context, commands
and limits, and `capacity.csv` with one row per scenario so later runs can be
compared; the first is the 2026-12-02 run at 100k–4M routes.

The receiver verdicts are judged from the recorded time of each reading: a
first full reading after the deadline fails, a receiver that is full must
keep its count and session until every receiver is full, and the reset
phase's isolation check fails on failed or missing readings of the other
receiver instead of passing. Each reading is stamped with when it was
launched and when it returned: deadlines use the return time, a coverage
gap runs from one reading's launch to the next one's return, and reported
times stay on the launch time. The origination wait bounds each query of the
daemon's table by the time left and fails on a matching answer that arrives
after the deadline; setup and counter queries are bounded too. Fixed-time unit tests cover each case and run in `cargo test`, including
one through the real polling path with an observer that answers after the
deadline. The daemon under test is owned by a guard from the moment it is
started, so a failed setup step kills and reaps ironbgpd, or removes the
GoBGP container, instead of leaving it running for the next run. After a
reset or restart, BIRD's update counter is read before the action, so the
resend check no longer depends on polling catching the old session. A
memory-guard trip or daemon exit after the last wait now fails the run.

---

## 2026-12-02 (ironbgp-bmp: BMP monitoring station — issue #251)

`ironbgp-bmp` was a stub. It is now a BMP monitoring station (RFC 7854, with
the RFC 8671, 9069 and 9736 amendments): it accepts router connections, decodes
all seven message types, and keeps a RIB view per monitored peer, built from
Route Monitoring. There are separate views for pre- and post-policy Adj-RIB-In,
Adj-RIB-Out (O flag) and Loc-RIB (peer type 3). Peer Down withdraws all of a
peer's routes (§4.9). Termination closes the session (§4.5). The A flag selects
two-octet `AS_PATH` decoding (§4.2). Reserved flag bits, unknown message types
and unknown stat types are ignored, as the RFC requires. Views show what the
router reported, with no import policy and no rule meant for the router itself
(an eBGP `LOCAL_PREF` is kept); the UPDATE still goes through the session
codec's RFC 7606 handling and `AS4_PATH` merge.

A view that may no longer match the router is marked (`RibView::out_of_sync`,
`Event::ViewOutOfSync`): after an UPDATE that does not decode, or one with an
error RFC 7606 answers with a session reset (§3(g), §3(j)), which leaves the
station unsure which prefixes it carried. A malformed Peer Up, Peer Down or
Route Monitoring message marks the whole router. The mark lasts until a new
Peer Up or a new session replaces the view; the station does not close the
session itself (DECISIONS.md ADR-010). A prefix both withdrawn and announced
in one UPDATE is announced (RFC 4271 §4.3), and conflicting sysName/sysDescr
values in an Initiation are reported.

Route Monitoring in a direction where the Peer Up OPENs show ADD-PATH in use is
refused, not decoded, because the session codec cannot read Path Identifiers. A
replay of a GoBGP 4.12.0 capture (`tests/interop_gobgp.rs`) confirms that
GoBGP's Loc-RIB carries them.

`ironbgp-bmp/RFC.md` was written for a BMP sender and is rewritten for the
receiver: every row is checked against the RFC text and names its test. Tests
build their wire bytes by hand from the RFC figures (`tests/messages.rs`,
`tests/monitor.rs`) and run the station over TCP (`tests/station.rs`). A new
fuzz target, `bmp_stream`, covers framing, decoding and the monitor; it is part
of `just fuzz-smoke`. Not implemented: the station as the active TCP party, and
sending BMP from `ironbgpd`.

---

## 2026-12-01 (ironbgpd tests: a port taken between being chosen and being bound no longer fails a test)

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

- `Site::start` (`ironbgpd/tests/common/mod.rs`) picks the management port itself,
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

Proof: `ironbgpd/tests/port_retry.rs` and `a_port_taken_before_the_daemon_binds_it_
is_replaced` offer ports that are held, one collision of each kind and then three in a
row, and check the daemon that comes back is on others. `TESTING.md` says how to pick a
port in a test that starts the daemon.

- `RoutePeer` takes the BGP port the daemon was started on: `RoutePeer::listen_for` sets
  `choose_bgp_port`, and `accept` and `take_over` are given the `Daemon` and dial its
  `bgp_port`.

Not changed here: `startup_failure.rs`, `certificate_rotation.rs`, `gr_restart_gobgp.rs`
(`GoBGP`'s config needs the port before the daemon starts) and `ironbgp-e2e` still
choose a port and release it.

---

## 2026-12-01 (ironbgp-rib, ironbgpd: routes share their rare attributes)

A heap profile of a one-peer full-table load (1.13M routes) found about
half the heap in each route's `RareAttrs` (communities, large and extended
communities, CLUSTER_LIST, ORIGINATOR_ID, AGGREGATOR, OTC, unknown
attributes) and the lists inside it. Every prefix of an UPDATE built its own
copy, community by community, and the copy inserted into the Loc-RIB was
cloned again from the Adj-RIB-In's.

`Route::rare` is now `Option<Arc<RareAttrs>>`, shared like `as_path`. The
daemon builds one block per UPDATE (`RareAttrs::into_shared`) and gives it to
every IPv4 and IPv6 route of that UPDATE (`RouteBuilder::shared_rare`);
cloning a route into the Loc-RIB shares it too. Mutation is copy-on-write:
`Route::rare_mut` and the policy setters copy a shared block before changing
it, and clearing an already-empty list does not copy. `into_shared` returns
`None` when nothing is set, as the builder always has, so route equality is
unchanged.

Tests: `changing_shared_rare_attributes_copies_them` (a policy change or
`rare_mut` on one route leaves the routes sharing with it unchanged),
`clearing_an_empty_attribute_keeps_the_block_shared`,
`shared_rare_equals_built_rare`, `into_shared_is_none_exactly_when_nothing_is_set`,
and `routes_of_one_update_share_their_rare_attributes` (one UPDATE's routes,
in the Adj-RIB-In and the Loc-RIB, point at one block holding what it
carried).

`just mrt` (one peer): 604 MB RSS, was 1.24 GB; processing 2.06 → 1.42 s.
`loadtest --scenarios converge`: 2 loaders 4.16 → 3.21 s and 1.8 → 0.99 GB;
4 loaders 8.10 → 7.35 s and 3.3 → 1.7 GB; 8 loaders 21.8 → 19.8 s and
6.5 → 3.25 GB.

---

## 2026-12-01 (ironbgp-rib, ironbgpd: one stored route for both the Adj-RIB-In and the Loc-RIB)

Every accepted route was stored twice: the Adj-RIB-In kept the route as
received and the Loc-RIB a copy made for import policy, equal to it whenever
policy changed nothing, which is most routes. Both tables now hold
`Arc<Route>`. After policy runs, `ImportDecision::share_if_unchanged`
replaces an accepted route that equals the received one in every field with
the Adj-RIB-In's own `Arc`, on arrival and on re-evaluation (soft
reconfiguration, RPKI and BLACKHOLE-agreement changes, Graceful Restart). A
route policy changed is stored separately, so the Adj-RIB-In still holds
exactly what was received (RFC 4271 §3.2, "unprocessed routing
information"). Stored routes are never changed in place while shared:
`AdjRibIn::mark_all_stale` copies before marking (RFC 4724 §4.2), and the
canonical-NLRI rewrite in both `insert`s copies only when it changes
something.

`AdjRibIn::insert` and `LocRib::insert` take `impl Into<Arc<Route>>`, so
callers passing a `Route` are unchanged. **Source-breaking:**
`AdjRibIn::insert` / `withdraw` now return `Option<Arc<Route>>` (use
`.as_deref()`), and with the earlier `RareAttrs` change, `Route::rare` is
`Option<Arc<RareAttrs>>` — write through `rare_mut()` or
`RouteBuilder::shared_rare` (which replaces any rare attributes built
before). Branches touching these should be compiled and tested against the
combined merge result, not only on their own. New: `AdjRibIn::get_shared`,
`AdjRibIn::shared_routes`.

Tests: `unchanged_route_is_stored_once_for_both_tables`,
`policy_change_is_not_shared_with_the_adj_rib_in` (Loc-RIB has the policy's
LOCAL_PREF, the Adj-RIB-In none), `reapplied_unchanged_route_is_stored_once`,
`mark_all_stale_does_not_change_a_shared_route`. `just equivalence` against
`main`: identical in every phase on a full RIPE RIS table and, with
`--observer`, in what a peer is sent.

`just mrt`: 604 → 475 MB RSS. `loadtest --scenarios converge`: 4 loaders
1.7 → 1.22 GB; 8 loaders 3.25 → 2.21 GB and 19.8 → 16.9 s.

---

## 2026-12-01 (ironbgpd: build route events only when someone is watching)

Every Loc-RIB change converted the new best route to its protobuf form and
sent it on the `watch_routes` broadcast channel, under the state write lock,
whether or not any client was subscribed. With no subscriber each conversion
was discarded. On a full-table replay (`just mrt`, 1.13M prefixes, one peer)
that was about 16% of the daemon's CPU: processing time fell from 2.45 s to
2.06 s, daemon CPU from 2.52 s to 2.13 s (3 runs each, i9-13900K).

`emit_route_events` now returns early when the channel has no receivers.
`watch_routes` subscribes under the state lock, and events are emitted under
the write lock, so a subscriber cannot appear between the check and the send.

---

## 2026-12-01 (ironbgpd: an UPDATE propagates only the prefixes whose best route changed)

`on_route_update` handed every prefix named in the UPDATE to
`propagate_to_all_peers`, which made an Adj-RIB-Out decision for each
established peer, cloning the best route for `prepare_outbound` before the
export policy was consulted. A prefix whose best route had not changed
always came out `NoChange`, yet with k peers each loading a full table this
cost k decisions per received route, O(k²) per prefix.

RFC 4271 §9.2: "All newly installed routes and all newly unfeasible routes
for which there is no replacement route SHALL be advertised", and a speaker
"SHOULD NOT advertise a given feasible BGP route from its Adj-RIB-Out if it
would produce an UPDATE message containing the same BGP route as was
previously advertised". What a peer is sent depends only on the prefix's
best route, so only the prefixes whose `BestPathChange` is `Announced` or
`Withdrawn` are propagated now. `LocRib::insert` reports `Announced` when
the winner's own route is replaced, so new attributes from the same winner
are still sent.

Converge time on `loadtest` (i9-13900K; with the in-place best-path change):
2 loaders 4.99 → 4.70 s, 4 loaders 13.6 → 10.7 s, 8 loaders 41.2 → 31.6 s.

Test: `update_propagates_exactly_the_best_path_changes` drives three eBGP
peers through `on_route_update` with every MRAI window expired, and checks
what the third is sent: a new route, nothing for a losing candidate arriving
or leaving, the winner's changed ORIGIN, the replacement when the winner
leaves, and a withdrawal when the last candidate goes. It fails if
propagation is skipped.

---

## 2026-12-01 (build: heap and CPU profiling support)

`cargo build --release -p ironbgpd --features dhat-heap` swaps jemalloc for
dhat's tracking allocator and writes `dhat-heap.json` on SIGINT or SIGTERM
(the daemon otherwise has no signal handling, so the profile would never be
written). It is many times slower and never for production.

`cargo build --profile profiling` is the release profile with line tables, so
samply or perf can name inlined functions.

First heap profile, one full-table peer (1.13M routes): 1.23 GB at peak, about
1,090 bytes per route. Half is three hash tables sized at 2^21 slots (Loc-RIB
candidates 112 B per slot, Adj-RIB-In 96 B, peer index 88 B); most of the rest
is each route's `RareAttrs` box and community lists, allocated once for the
Adj-RIB-In and again, by clone, for the Loc-RIB.

---

## 2026-12-01 (just mrt: repeated runs with median, minimum and maximum)

`just mrt <dump> <runs>` replays the dump `runs` times, each against a
freshly started daemon, prints every run's report, then the median, minimum
and maximum processing time and the median daemon RSS. One run is still the
default. A single run varied by up to 0.4 s on the same build earlier in
this work, so comparisons between changes should use the median.

---

## 2026-12-01 (ironbgp-mrt: exact completion time via End-of-RIB, RFC-checked drop counts)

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
Loc-RIB, each rule from an RFC clause (`ironbgp-mrt/src/expect.rs`: RFC 7606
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

---

## 2026-12-01 (ironbgp-mrt: the RFC check is exact, fails the run, and timing excludes building)

Three findings from review of #324, in the tool added earlier on this branch:

- **ORIGIN was only checked for presence.** RFC 7606 §7.1: ORIGIN "is
  considered malformed if its length is not 1 or if it has an undefined
  value", and the UPDATE is treat-as-withdraw. `expect::classify` now checks
  the first ORIGIN's length and value (RFC 7606 §3(g): later repeats are
  discarded). Tests: `malformed_origin_is_dropped` (values 3 and 255,
  lengths 0 and 2; 0–2 accepted), `first_of_repeated_origins_decides`.
- **A mismatch printed and exited 0.** The comparison is now prefix by
  prefix — which sent prefixes are missing from the Loc-RIB (read from the
  `watch_routes` snapshot after timing ends) against which the checker
  expects to be missing — so equal counts can no longer hide one wrongly
  dropped and one wrongly installed route. Any difference is listed and the
  process exits non-zero, failing `just mrt`. Negative control: with
  `--daemon-as 3356` the checker expects 58,947 AS-loop drops the daemon
  (AS 65002) rightly does not make; the run lists them and exits 1.
- **"Processed" included building the UPDATEs.** They are now built before
  the clock starts (0.16 s for a full table, reported separately;
  `BgpSpeaker::send_batch`), and the 10 ms `GetPeer` poll is described as
  an interval, not a bound on how late completion is seen.

---

## 2026-12-01 (ironbgp-rib: Loc-RIB keeps one table entry per prefix)

The Loc-RIB kept two hash tables: every candidate route keyed by
`(prefix, peer)` (112 bytes a slot), and a peer index from prefix to the
peers with a candidate (88 bytes a slot). With k full-table peers the first
held about k × 1.1M entries; when it doubled under the event loop's write
lock it rehashed over a gigabyte at eight peers, the cause of the lock holds
of up to 1 s that remained after the event-batch bound (PR-1). Best-path
selection also paid a hash lookup per candidate.

The two are now one table, prefix → that prefix's candidates as an exactly
sized list. Its size follows the prefix count, not prefixes × peers, at
32 bytes a slot, and a prefix's candidates are contiguous. Behaviour is
unchanged; the Loc-RIB tests and the property tests (including
`prop_loc_rib_best_matches_select_best`) pass as before.

`loadtest --scenarios converge` (i9-13900K):

| Loaders | Converge | Peak RSS | Longest write-lock hold |
|---|---|---|---|
| 1 | 2.08 → 1.76 s | 1.24 → 0.92 GB | ≤ 100 ms |
| 2 | 4.70 → 4.16 s | 2.1 → 1.8 GB | ≤ 250 → ≤ 100 ms |
| 4 | 10.9 → 8.10 s | 3.9 → 3.3 GB | ≤ 500 → ≤ 100 ms |
| 8 | 29.7 → 21.8 s | 7.6 → 6.5 GB | ≤ 1 s → ≤ 100 ms |

---

## 2026-12-01 (ironbgp-loadtest: the export scenario dumps to a peer that needs the table)

`export` flipped loader 1's export policy to accept and expected its
Adj-RIB-Out to fill with the Loc-RIB. A peer is never sent the prefixes it
is itself best for, and after `teardown` and `reconverge` loader 1 holds the
older routes, which the daemon prefers between otherwise-tied eBGP routes,
so it was best for every prefix and nothing was sent. The scenario reported
a size mismatch on every run and never exercised a full dump.

It now exports to the loader that is best for the fewest prefixes and
expects the Loc-RIB minus that loader's own best routes. Doing so is what
showed the 61.7 s lock hold and the outbound channel overflow above.

---

## 2026-12-01 (ironbgp-loadtest: End-of-RIB completion, daemon CPU, kernel install off)

`converge` waited for the Loc-RIB gauge to stop changing for 1.5 s, and
`reconverge` for the write-lock counters to go quiet. Both now send the IPv4
End-of-RIB marker after the table (RFC 4724 §2) and poll `get_peer` until the
daemon reports it processed, which, because one peer's UPDATEs are applied in
order, is when that loader's table has been applied. Each report gives every
loader's completion time and the aggregate prefixes per second.

Every window now reports the daemon's CPU time and average cores used (Linux,
from `/proc/<pid>/stat`). The generated config sets `fib_install = false`
unless `--fib-install` is given: unprivileged, every kernel install fails with
EPERM, is journaled, and is retried as a removal on the next start.

---

## 2026-12-01 (ironbgpd: ListRoutes resumes correctly after a withdrawn cursor, and converts only the page)

`ListRoutes` pages are ordered by prefix and continue after
`page_token`, the last prefix of the previous page. The server found that
prefix by searching for it, and if the route had left the table in the
meantime the search failed and the page started again from the first
route: a client paging through a changing table (`list_all_routes`, the CLI)
got routes twice. The start is now the first prefix after the token in the
same order (`partition_point`), which is correct whether or not the token's
route is still there.

Each page request also converted every best route to its proto form,
sorted those, and returned one page of them, so listing a full table cost one
full conversion per page: about six minutes for 1.13M routes in 227 pages of
5,000. Routes are now sorted by their prefix string, the same key and order
as before, and only the returned page is converted.

Test: `test_list_routes_pagination_survives_a_withdrawn_cursor` withdraws
the cursor's route between pages and expects the next remaining prefix; with
the old lookup it gets the first prefix again.

---

## 2026-12-01 (ironbgp-rib: best-path selection asks for each IGP metric once)

`prefer`, the pairwise comparison behind best-path selection, asked the
next-hop oracle for both routes' IGP metric (RFC 4271 §9.1.2.2 step (e))
every time two candidates reached that step, and the daemon's oracle answers
by taking a lock and scanning its kernel-route snapshot. `select_best_among`
now looks each reachable candidate's metric up once and compares with
`prefer_metrics`, and returns at once when only one candidate is reachable,
skipping the per-AS grouping. The order is unchanged; `prefer` remains for
the tests that compare pairs directly. 8-loader converge: 31.6 s → 29.7 s.

---

## 2026-12-01 (ironbgpd: building UPDATEs for a full-table dump is linear, not quadratic)

`flush_updates` (and `flush_updates_v6`) group the routes of a batch by
encoded path attributes so that routes sharing them share an UPDATE. Each
route searched the groups built so far one by one, on the assumption of
"1-3 distinct attribute groups per batch". A full-table dump to one peer has
one group per distinct attribute set, about 170k for an Internet table, so
1.13M routes made on the order of 10^11 comparisons: `set_export_default`
to accept on a peer held the write lock for 61.7 s.

Groups are now found through a hash map from encoded attributes (and, for
IPv6, the MP_REACH_NLRI next hop) to their position; what is sent, and in
what order, is unchanged. The same dump now holds the lock for 1.9 s.

The dump still does not reach the peer: about 170k UPDATEs do not fit the
256-message outbound channel, so the peer is reset with Cease / Out of
Resources after the first few (issue #281). The same applies to the initial
dump when a peer with an accepting export policy establishes.

Test: `test_flush_interleaved_attrs_grouped_in_first_seen_order`.

---

## 2026-12-01 (ironbgpd: bound how long one event batch holds the write lock — PR-1)

The event loop takes the state write lock for one session event, then keeps
draining queued events into the same batch until the channel is empty. With
one busy peer the channel empties often. With two or more sending full tables
it never does: the first multi-peer `loadtest --scenarios converge` runs held
the lock in one batch for the whole load, 5.6 s with two loaders and more than
30 s with eight, and every gRPC read waited behind it. The control peer's
keepalives survived only because session tasks run their own timers (#102).

A batch now stops coalescing once it has held the lock for 10 ms
(`MAX_BATCH_HOLD`), flushes, and releases it. Events left over stay queued in
order, so each peer's UPDATEs are still applied in sequence; nothing about
RFC 4271 §9 processing changes. Measured on the same harness (i9-13900K):

| Loaders | Converge time | Peak RSS | Longest hold |
|---|---|---|---|
| 2 | 5.59 s → 4.99 s | 2.6 → 2.1 GB | 5.6 s → ≤ 250 ms |
| 4 | 15.7 s → 13.6 s | 5.7 → 3.9 GB | > 10 s → ≤ 500 ms |
| 8 | 46.1 s → 41.2 s | 14.5 → 7.7 GB | > 30 s → ≤ 1 s |

Memory fell because outbound decisions no longer pile up for the length of
one giant batch. Holds of up to 1 s remain at eight loaders, from something
inside a single batch; that is still open under PR-1.

Test: `batch_stops_coalescing_at_its_hold_bound` runs one real batch with a
spent bound (nothing coalesced, all three queued UPDATEs left) and a generous
one (all coalesced).

---

## 2026-12-01 (ironbgp-loadtest: the equivalence observer expects only exportable routes)

Review of #324: `equivalence --observer` required the observer, an external
peer with an accepting export policy, to hold every Loc-RIB prefix. RFC 1997
forbids advertising a route carrying NO_EXPORT ("MUST NOT be advertised
outside a BGP confederation boundary"), NO_ADVERTISE or NO_EXPORT_SUBCONFED
to such a peer, and the daemon correctly withholds them, so any input with
one made even a build compared against itself report INCONSISTENT and fail.

The expected set is now derived from the Loc-RIB snapshot with those routes
removed (`observed::exportable_to_external`), and differences are reported
as missing and unexpected prefixes (`ExportCheck`). The baseline/candidate
byte comparison of the observer's view is unchanged and separate. Tests: a
NO_EXPORT route in the Loc-RIB is not expected at the peer, a leaked one is
reported (negative control), a missing one is reported. On real data,
`--skip 91900 --limit 300` covers the dump's first NO_EXPORT route: 305
Loc-RIB routes, 304 at the observer, consistent for both builds.

New `--skip N` picks a window of the dump. The module documentation now
states the comparison's scope: final per-prefix attribute bytes at the
observer, not the UPDATE sequence; and only the attributes the management
API reports for the Loc-RIB.

---

## 2026-12-01 (ironbgp-loadtest: `equivalence`, evidence that a change does not alter behaviour)

New binary and `just equivalence <dump> [ref]`. It builds ironbgpd at a
git ref (default `main`) and from the working tree, replays the same
workload into each, and requires identical state after every phase: loaders
send different collector peers' views of an MRT dump one after another; one
drops and returns; one withdraws half its prefixes; one replaces its routes
with another view's attributes. Compared each time: every Loc-RIB best route
with its attributes and every peer's counters; with `--observer`, the
byte-exact routes a peer with an accepting export policy was sent, which
must also be exactly the Loc-RIB's prefixes. Phases end on daemon-reported
completion (a sentinel route from 198.18.0.0/15 reaching the Loc-RIB), and
the order of sending makes the outcome independent of the daemon's
arrival-time tie-breaker, so a build run against itself agrees.

Checked both ways before use: `main` against itself is identical; a build
with ORIGIN preference reversed is reported `DIFFERENT`. On a RIPE RIS dump
(4 loaders, 1.13M prefixes each, about 1.1M Loc-RIB routes per phase) this
branch's daemon is identical to `main`'s in every phase.

Supporting changes: `ironbgp_mrt::mrt::parse_views` / `read_mrt_views`
return each prefix's first N RIB entries (one per collector peer);
`PeerHandle::connect_capturing` keeps every UPDATE a simulated peer receives;
`observed::ObservedRib` rebuilds a peer's routes from them.

---

## 2026-12-01 (ironbgp-rib: an unknown IGP cost skips step (e) for every contender, not pairwise — issue #72)

Behaviour change, RFC 4271 §9.1.2.2 (e): "If the NEXT_HOP hop for a route is
reachable, but no cost can be determined, then this step should be skipped
(equivalently, consider all routes to have equal costs)." The comparison
skipped the cost step only for the pairs that involved a route of unknown
cost and compared the rest by cost, so the order could be cyclic: A (cost
100, BGP ID 1) lost to B (cost 10, ID 3) on cost, B to C (unknown cost, ID 2)
on identifier, and C to A on identifier. Which route won then depended on the
order candidates were visited — a hash map's order before this branch, the
Loc-RIB's candidate list on it. Found in review of #324; present on `main`.

`select_best_among` now finds the routes still under consideration when
(e) is reached, by elimination over the whole set as §9.1.2.2 describes
(`LOCAL_PREF`, (a), (b), (c) within each neighboring AS, (d)), and skips the
cost step for every comparison if any of them has an unknown cost. A route
eliminated earlier does not count. Unchanged when every cost is known, or
when none is (`AlwaysReachable`, non-Linux), which covers the full-table
equivalence runs.

Tests: `issue_72_acceptance_selects_c_in_every_order_and_grouping` (#72's
three routes select C in every order, within one neighboring AS and across
groups), `unknown_cost_among_contenders_skips_the_cost_step_for_all` (A wins in
all six orders; with the pairwise rule three different routes win),
`unknown_cost_of_an_eliminated_route_does_not_skip_the_cost_step`,
`known_costs_still_decide_at_step_8`, and
`prop_selection_is_order_independent_with_mixed_costs` (every permutation of
two to four candidates; fails within a few hundred cases with the pairwise
rule, and its shrunk counterexample is kept in `proptest-regressions`).

---

## 2026-12-01 (ironbgp-rib: best-path selection compares candidates in place)

`LocRib::recompute_best` runs on every insert and withdrawal. It copied each
of the prefix's k candidate routes, `RareAttrs` box and community lists
included, into a fresh `AHashMap` before choosing among them, so a prefix
learned from k peers cost k deep copies per update and O(k²) over a
full-table load. A CPU profile of a four-peer load put `recompute_best` at
28% of the event loop.

`best_path::select_best_among` takes borrowed `(peer, route)` pairs;
`select_best_with_oracle` now delegates to it, and `recompute_best` passes
references into the candidate table. Selection is unchanged: `prefer` is a
total order, and the input order was already arbitrary (hash-map order).
New property tests: `prop_select_best_among_is_order_independent` (same
winner for ascending and descending input, equal to `select_best`) and
`prop_loc_rib_best_matches_select_best` (the Loc-RIB's winner after
inserting the candidates in either order equals `select_best` on them).

---

## 2026-12-01 (ironbgp-rib: best-path documentation cites the clauses it implements)

Documentation only; selection is unchanged.

`best_path`'s decision table and step comments cited "RFC 4271 §9.1 steps
3/7, 8, 9" and "§9.1.2.2 step 6/8". RFC 4271 has no numbered steps there:
§9.1.2.2 letters its tie-breakers (a)–(g), and the numbers were the crate's
own. The table now lists the steps in the order applied (it had the source
type second, ahead of AS path length) with a source column, and each comment
cites the lettered clause.

Two steps have no RFC 4271 basis and now say so: preferring locally
originated routes (local policy, which §9.1.1 leaves to the implementation)
and step 9, "oldest eBGP route", inserted between (e) and (f) although
§9.1.2.2 says "The criteria MUST be applied in the order specified". RFC 5004
§3 is the nearest standard and keeps the existing best path instead, with
exceptions. Whether to keep, replace or drop step 9 is recorded in `TODO.md`
as a decision to make; seven test comments that called the peer-address
tie-breaker "step 10" now say step 11. The stale note that steps 1 and 8
need FIB data the RIB lacks is replaced: `select_best_with_oracle` implements
both. `TODO.md` also gains the 2026-12-01 profiling results and the open
items they found.

---

## 2026-12-01 (ironbgpd: MAX_BATCH_HOLD documented as a coalescing budget; batch boundaries tested)

Review of #324. `MAX_BATCH_HOLD` limits how long a batch keeps taking
further queued events, not how long the write lock is held: the batch's
first event, an event in progress when the budget runs out, and the final
flush all run to completion, so a single large event (a full-table peer
teardown, about 2.3 s; a session's initial dump) still holds the lock that
long. The documentation said otherwise and now does not. The "≤ 50 ms"
holds reported for `loadtest --scenarios converge` are measurements of that
scenario, not a guarantee. The constant stays internal until a deployment
shows a need for another value.

New test `batch_boundaries_do_not_change_the_outcome`: the same twenty
announcements and five withdrawals, run as one coalesced batch and with a
spent budget (a boundary after every event), leave the same Loc-RIB and the
same routes at a peer whose export policy accepts. It fails if a boundary
drops the event it was about to take.

---

## 2026-11-30 (ironbgpd: supervise background tasks, expose liveness and readiness — issue #235)

Most long-lived tasks were spawned and forgotten, so the daemon could run on without
them and still pass its container health check, which only opened the gRPC port. With
both BGP ports already taken it ran dial-only and "healthy"; with the gRPC port taken it
ran with no management API, or, with no peers configured, exited with status 0.

Failures now fall in three classes. A **startup failure** exits with status 1 and is
never ready. A **long-lived task that ends** while running, by panic, return or
cancellation, ends the process if it is required and otherwise leaves it degraded. A
**failing backend** (netlink, RPKI cache) never exits: it holds back readiness if
required and is degraded otherwise. Nothing is restarted; recovering a dead session task
is issue #223.

**Behaviour changes:**

- A gRPC port that cannot be bound is a startup failure.
- So is being unable to bind any BGP listener; the daemon no longer runs dial-only with
  neither. The default port 179 needs `CAP_NET_BIND_SERVICE` on Linux.
- With `[daemon.rpki] reject_invalid = true` (the default), the daemon is not ready until
  it has validation data.

New `[daemon]` settings: `fib_required` (default `false`) for deployments that forward
through the installed routes, and `health_port` with `health_address` (loopback by
default), which serve `/livez` and `/readyz` with a JSON body. Readiness does not require
Established peers. New metrics: `ironbgpd_health_ready`,
`ironbgpd_health_degraded{reason}`, `ironbgpd_health_unmet_requirement{reason}` and
`ironbgpd_task_failures_total{task}`. The metrics exporter is built with
`PrometheusBuilder::build()` so that its task can be watched.

The container `HEALTHCHECK` asks `/readyz` when a health listener is on port 9180
(`IRONBGP_HEALTH_PORT`), at the address it is bound to, and otherwise asks whether something listens on gRPC port
51200. The latter no longer connects to 127.0.0.1, so a container whose
`[daemon.management] address` does not include it is not reported unhealthy.

Tests: `daemon/supervision_tests.rs` (the real composition root, including ending each
watched task of a running daemon), `supervision/` unit tests (a return and a panic of
every watched task), `tests/startup_failure.rs` (exit status of the real binary) and
`ironbgp-e2e/tests/health.rs`.

---

## 2026-11-30 (ironbgpd: a peer whose outbound channel overflows is reset at once — related to issue #281)

An UPDATE that does not fit a peer's outbound channel is dropped and the peer is
marked stalled, to be reset so that it is sent the table again. Only the event
loop's batch handler and some of its timers acted on the mark. A stall caused by
anything else, such as originating or withdrawing a route or changing an export
policy through the management API, left the session Established with routes
missing or stale until some unrelated session event or timer came along. With
peers that send no UPDATEs, none might. The same applied to RPKI revalidation
and to a session teardown's withdrawals to other peers.

Recording a stall now wakes the event loop, which resets the peer with Cease /
Out of Resources (RFC 4486 §4). Events already queued are handled first, as
before. Until the reset, RFC 4271 §3.1 leaves the peer no other way to learn
that a route was withdrawn.

One consequence to know about: a single batch that needs more UPDATEs than the
channel holds now resets the peer straight away instead of leaving it with part
of the table. Issue #281 covers that overflow, including a table too large to be
dumped again; this change does not fix it.

The recovery deadline and what to watch are in `ironbgpd/README.md`,
"Outbound queue overflow and recovery".

Tests: `daemon::stalled_peer_tests` drives the gRPC API with two real sessions,
one with its queue full: both origination calls, both withdrawal calls, import
and export policy changes and `RemovePeer`, comparing prefixes and attributes
after the reconnect; plus a lost session. All fail without the fix.
`daemon::event_loop::timers::tests::a_reset_waits_for_queued_events` covers the
ordering.

---

## 2026-11-30 (ironbgp-loadtest: seeded churn and soak harness — issue #236, first stage)

Gate PR-6 had no workload that runs over time or checks what peers actually receive. The new `soak`
binary needs no MRT file and runs a seeded, synthetic workload against a real `ironbgpd`: source
and controller churn, session resets, malformed peers, RPKI changes from a mock RTR cache, a slow
outbound peer and a daemon restart with a full replay of originated routes. A step succeeds only
when every healthy observer's table, built from UPDATEs on the wire, matches the expected prefixes
and attributes. It also bounds latency, healthy-peer silence, RSS, descriptors and threads, exits
non-zero when a check fails or never ran, and saves the parameters, seed, commit, hardware,
resource use and logs as evidence.

- Its generic external controller is level-triggered (inventory, compare every settable attribute,
  correct, read again), following the workflow of #237, and is tested against missed events and
  ambiguous RPC outcomes with no restart.
- `just soak` (smoke) and `just soak --mode long`. No CI workflow is active; one with a bounded
  pull-request smoke run, manual runs and no schedule is proposed in `ironbgp-loadtest/ci/`. The
  uninterrupted 24-hour soak is a separate release gate, run by hand on a dedicated machine.
- Each failing workload is preserved in `ironbgp-loadtest/fixtures/` and re-runs alone with
  `soak --reproduce`. `soak --require <issue>` turns expected failures into required checks.
- The assertions are tested against injected missing, stale, wrong and late routes, and against
  malformed message lengths (RFC 4271 §4 and §6.1, RFC 7606 §7). The RSS cap is judged over the
  whole run, including the probes and the restart.
- The daemon's ports are held until it is started. A port collision it reports at the first start is
  retried on new ports, at most three attempts; no other failure is retried.
- Behaviour that waits on #231, #232, #235, #237, #240 and #281 is reported as expected-fail,
  skipped or unexpectedly passing. Recovery after a rejected OPEN or FSM error (#164), a persisted
  import restriction (#237) and the reset of a stalled peer after management-only changes (#297) are
  required checks. The #235 hooks show only that a readiness endpoint and a task metric exist.
- It reproduces #281 against live peers (one batch, or one table dump, needing more than 256
  UPDATEs is not delivered). Against earlier `main` it also showed that an overflow caused by
  management-API changes was not acted on (fixed by #297) and that an acknowledged import
  restriction did not survive a restart (#237). It showed that with a non-default `fib_table`
  holding no route to the next hops nothing was advertised (fixed by #304, whose behaviour its
  fixture now requires).
- No daemon changes. This is the harness only: the issue and the gate stay open until the release
  soak completes against the combined candidate with its results retained.

---

## 2026-11-30 (ironbgp-session: shutdown message truncation keeps valid UTF-8)

`encode_shutdown_message` cut a long `shutdown_message` at exactly 128 octets,
even in the middle of a multi-byte character, so the Shutdown Communication
could go out as invalid UTF-8. RFC 9003 §2 says the field "MUST be encoded
using UTF-8", and a receiver "MUST NOT interpret invalid UTF-8 sequences";
`decode_shutdown_message` returned `None` for such a message. It now keeps the
whole characters that fit in 128 octets, so the result can be up to three
octets shorter. The limit is unchanged: RFC 9003 §3 allows 255 octets only
toward a peer known to support RFC 9003. Tests:
`test_rfc9003_truncation_does_not_split_a_character`,
`test_rfc9003_truncation_at_every_offset_into_a_character` and the property
test `prop_rfc9003_encode_keeps_longest_whole_character_prefix`.

---

## 2026-11-30 (session: retry after rejected OPENs and FSM errors — issue #164)

A rejected OPEN or a Finite State Machine Error left the session in Idle with no
`ConnectRetryTimer`, so a peer that was misconfigured once stayed down after it
was fixed, until it was removed and added again. Reproduced for a wrong peer AS,
an unacceptable hold time, a bad BGP identifier, and unexpected messages in
OpenSent, OpenConfirm and Established.

Every teardown the caller did not ask for now starts the timer (RFC 4271 §8.1.1
leaves this to local policy). The NOTIFICATIONs are unchanged (§6.2, RFC 6608
§4). `ManualStop` and `SessionCommand::Notification` still keep the session down
and cancel a pending retry. One rejection is still not retried: a peer lacking a
required capability (RFC 5492 §3, "SHOULD NOT be re-established
automatically"). `ironbgpd` requires none.

The interval now has a floor of one second (`MIN_CONNECT_RETRY_TIME`). With
`connect_retry_time = 0`, a peer answering every OPEN with a bad header or a
NOTIFICATION was dialled several thousand times a second. There is still no
backoff or retry limit (issue #225).

Tests: `ironbgp-session/tests/error_recovery.rs`,
`ironbgp-session/src/fsm/restart_tests.rs`.

---

## 2026-11-30 (ironbgpd: optionally hold BGP sessions until a controller has replayed — issue #237)

Originated routes are not saved, so after a restart a Graceful Restart peer
that follows RFC 4724 §4.2 removes them when the session returns and learns them
again only once a controller has replayed them.

New, **off by default**: `[daemon] replay_timeout` (seconds). The daemon then
dials and accepts no BGP session until the new `PeerService/CompleteReplay` RPC
is called with this process's `daemon_instance_id`, or the timeout passes. The
removal still happens, followed at once by an update holding what was replayed.

No forwarding state is preserved or claimed; the Graceful Restart capability is
unchanged. The peer's Restart Time (RFC 4724 §4.2) runs while sessions are
held, so downtime plus the hold must stay within `graceful_restart_time`.
[`ironbgpd/PERSISTENCE.md`](ironbgpd/PERSISTENCE.md) gives the rules and
costs.

Also: `selection_deferral_time` counts from the release when sessions are held;
`ironbgp-client`'s `DaemonClient` has a new required method,
`complete_replay`; new metrics `ironbgpd_sessions_held` and
`ironbgpd_replay_timeouts_total`. Removing a peer the config file names stays
ephemeral, by decision.

Tests: `daemon::startup_gate::tests`, `daemon::replay_tests`,
`ironbgpd/tests/replay_gate.rs`, `tests/gr_restart_gobgp.rs` (needs
`gobgpd`, ignored by default), and `ironbgp-e2e/tests/replay_fib.rs` (the
hold with kernel installs and a resolving table of its own).

---

## 2026-11-30 (ironbgpd, ironbgp-session: removing a peer sends a Hard Reset when the "N" bit was exchanged — issue #217)

`RemovePeer` deleted the peer's routes but sent a plain Cease. With the RFC 8538
"N" bit exchanged, the peer then kept **our** routes for our restart time, which
§4 also forbids the sender to disregard.

* The Cease "Administrative Shutdown", with any `shutdown_message`, is now sent
  inside a Cease / Hard Reset (§3.1, §5.2) when both speakers set the bit on the
  last established session. Without the bit the bytes on the wire are unchanged.
* New `SessionCommand::HardStop(NotificationMessage)` in `ironbgp-session`
  (a new enum variant, so an exhaustive `match` on `SessionCommand` needs an arm).
  `SessionCommand::Stop` and `Notification` behave as before.

Tests: `daemon::remove_peer_hard_reset_tests` (real sessions), `fsm::hard_reset_tests`,
and e2e `gr_phase2_rfc8538_remove_peer_makes_gobgp_drop_our_route`.

---

## 2026-11-30 (ironbgpd: define what survives a restart, and keep policy restrictions — issue #237)

Only `AddPeer` and `RemovePeer` were saved, to an unversioned
`dynamic_peers.toml` that was not flushed to disk. A policy restriction made at
runtime was silently undone by a restart, and a sidecar that was damaged, empty,
newer or misspelled started the daemon without some or all of its dynamic peers.

`SetImportDefault` and `SetExportDefault` are now saved before they succeed and
are in force from the start after a restart; a write that fails fails the call
and changes nothing. A client that gives up part way cannot leave the file and
the running policy different, and `ListStoredPolicies` waits for a write in
progress rather than answer from the middle of it. A stored change overrides the config file; if the file's
value has changed since, reject wins, per address family. The sidecar has
`version = 1`, is flushed around the atomic rename and is read all or nothing.
[`ironbgpd/PERSISTENCE.md`](ironbgpd/PERSISTENCE.md) gives the matrix, the
rules, the controller reconcile loop and backup and restore. No RFC governs the
file.

**Behaviour changes:**

- Policy changes made over the API now **outlive the process**. `policy list`
  and `policy clear` show and remove them. With a read-only config directory they
  now fail.
- Startup **fails** on a sidecar it cannot honour in full, including one with an
  invalid entry, which was previously skipped.
- Rolling back to an earlier release drops stored policy.
- `ListOriginatedRoutes` includes IPv6, returns each route as originated rather
  than the best path, and can be paged (issue #120). A page also ends by encoded
  size, so it can hold fewer routes than asked for; `ironbgp-client` accepts
  origination replies up to 8 MiB. IPv6 local routes report `peer_address`
  "local".
- New RPCs `ListStoredPolicies` and `ClearStoredPolicy`; every mutating response
  has a `persistence` field; `ListOriginatedRoutesResponse` has
  `daemon_instance_id`.
- `ironbgp-client`: `DaemonClient` has new required methods
  (`originated_routes`, `list_stored_policies`, `clear_stored_policy`).
- New commands `ironbgpd sidecar check|export|restore`; new counter
  `ironbgpd_sidecar_write_failures_total`.

A sidecar write takes about 10 ms instead of 0.2 ms on an Apple M2 Max (APFS), on
a blocking thread, and now also precedes the reply to a policy change. It delays
later peer and policy changes, not the BGP event loop. Linux was not measured.

**Not changed:** originated routes are not preserved across a restart. The first
OPEN has the F bit clear, so a peer following RFC 4724 §4.2 removes them as the
session returns (seen with BIRD 2.0.12); GoBGP 4.5.0 keeps them until
End-of-RIB. A design is proposed in `PERSISTENCE.md`.

Tests: `ironbgpd/tests/restart.rs`, `reconcile.rs`, `gr_restart_gobgp.rs`
(needs `gobgpd`, ignored by default), `persistence::*::tests`,
`daemon::policy_store::tests` and `cancel_tests`, `grpc::persistence_tests`.

---

## 2026-11-30 (ironbgpd: a peer is no longer sent its own address as the next hop of an originated route)

RFC 4271 §5.1.3: "A route originated by a BGP speaker SHALL NOT be advertised to
a peer using an address of that peer as NEXT_HOP." There was no such check, for
either address family. Originating a route whose next hop was an internal or
confederation peer's address sent that peer its own address, which it must
ignore (§6.3).

That peer is now sent the daemon's own address, as §5.1.3 says to for an
internal peer: the session's local address for IPv4 (the router ID on an IPv6
session), `local_ipv6` for IPv6. With no `local_ipv6` the route is not sent to
that peer, and one already advertised to it is withdrawn. Other peers are still
sent the requested next hop. Routes learned from peers are unchanged.

**Behaviour change for same-host setups.** The route is also not sent when the
daemon's own address is the peer's, as when both ends of a session are
`127.0.0.1`: toward an external peer the daemon's next hop is its own end of the
session, so such a peer now receives no originated IPv4 route. Give the two ends
different addresses. There is no loopback exception; none has a basis in the RFC.

The local GoBGP walkthrough (`config.toml`, `gobgp.toml`, `just exchange`) and
the daemon tests that exchange originated routes now put the peer at `127.0.0.2`,
which dials the daemon. macOS needs `sudo ifconfig lo0 alias 127.0.0.2 up`
(`TESTING.md`).

Only the address the session is with is known to be the peer's. A next hop that
is the peer's address in the other family (for example IPv6 NLRI over an IPv4
session) or on another of its interfaces is still sent as given.

Proved by `daemon/originated_peer_next_hop_tests.rs` (both families, internal
and confederation peers, later sessions, both RPCs, withdrawal, one address at
both ends), unit tests in
`egress.rs`, and a test that learned routes are untouched.

---

## 2026-11-30 (daemon: `next_hop_table`, apart from `fib_table` — issue #300)

**Upgrade action needed if `fib_table` is neither 254 nor 0:** add
`[daemon] next_hop_table`, or the daemon does not start.

`fib_table` was both the table BGP routes are installed into and the only table next
hops were resolved against. With an empty table of its own, nothing IPv4 was advertised.
`next_hop_table` now names the resolving table.

| `fib_table` | `next_hop_table` unset |
|---|---|
| 254 | 254, as before |
| 0 | 0, as before |
| other | startup error naming the choices |

To upgrade such a configuration, before or after installing the new version:
`next_hop_table = <same as fib_table>` keeps resolving as before;
`next_hop_table = 254` installs into your table and resolves with `main`, which
advertises routes that were held back and stops advertising any only your table can
reach. Older versions ignore the setting.

A route covering its own next hop is excluded only where it would be installed into the
resolving table; with separate tables it is selected and installed.

Unreachable, blackholed and BGP-only next hops are not resolvable. A default route in the
resolving table does resolve next hops.

---

## 2026-11-30 (ironbgpd: securing the management API — issue #232)

**Breaking change to the default exposure.** The gRPC management API listened on
`0.0.0.0` in plaintext with reflection on and no authentication, so any host
that could reach `grpc_port` could add and remove peers, change policy and
originate or withdraw routes.

* It now listens on `127.0.0.1`, where plaintext keeps working.
* New `[daemon.management]`: `address`, `reflection` (default `false`),
  `allow_insecure`, and `tls`. A non-loopback address without mutual TLS or
  `allow_insecure = true` stops startup, before any socket or kernel change.
* Mutual TLS identifies a client by a DNS or URI Subject Alternative Name.
  `write_clients` may change state, `read_clients` may only inspect, and any
  other certificate is denied every call. Every RPC is classified as read or
  write, a test fails when one is not, and an unclassified one needs write
  access.
* `ironbgp-client` gains `ClientTls` and `IronbgpClient::connect_tls`
  (`connect` is unchanged), `ConnectError::Tls`, and a `test-util` feature that
  generates test certificates. The CLI and dashboard gain `--tls-ca`,
  `--tls-cert`, `--tls-key` and `--tls-server-name`.

**Upgrading.** Remote clients and published container ports stop working until
you set `[daemon.management] address` and configure mutual TLS, or
`allow_insecure = true` to keep the old unauthenticated exposure. Tools that
used reflection need `reflection = true` or the `.proto` file. Clients on the
same host need no change. Certificates and client lists are read only at
startup, so rotating them takes a restart, which drops every BGP session (a
client certificate renewed under the same name and CA needs none). See "Securing the management API" in
`ironbgpd/README.md`.

Tests: `ironbgpd/src/management/` runs the server over real sockets and
checks that read-only, unlisted, wrong-CA, certificate-less and plaintext
callers leave routing state unchanged; `ironbgp-e2e/tests/management_security.rs`
does the same against a container, observing the BGP peer;
`ironbgpd/tests/certificate_rotation.rs` follows the documented rotation
procedures against the daemon binary. The Prometheus
endpoint is unchanged and still listens on `0.0.0.0`.

---

## 2026-11-30 (ironbgpd: `OriginateRoute` honours `next_hop` for IPv6 prefixes — related to issue #280)

`OriginateRoute` and `OriginateRoutes` never read `next_hop` for an IPv6 prefix.
Any string was accepted, the route had no next hop so next-hop resolution was
skipped, and iBGP peers were sent `::`, which BIRD rejects as an invalid
NEXT_HOP.

**Behaviour changes for IPv6 origination:**

- `""` and `::` mean this speaker. iBGP and confederation peers, like eBGP peers,
  are now sent `local_ipv6` (RFC 4271 §5.1.3, applied to `MP_REACH_NLRI` by
  RFC 4760 §3). Without `local_ipv6` the route is sent to no peer instead of
  carrying `::`.
- Any other value is stored and sent to iBGP and confederation peers. It must
  resolve, or the route is not advertised (RFC 4271 §9.1.2). A caller that has
  been passing a placeholder should send `::`.
- A value that is not an IPv6 address, or is link-local, loopback, multicast or
  IPv4-mapped, fails with `INVALID_ARGUMENT` (RFC 4271 §6.3, RFC 2545 §3). One
  such entry rejects the whole batch.
- `ListOriginatedRoutes` returns the next hop of an IPv6 route that was given
  one, and none for `""` or `::`. A reconciling controller should compare it as
  it does for IPv4.

Originated IPv6 routes are still not installed in the kernel: a locally
originated route is now excluded from IPv6 FIB programming explicitly, since
having a next hop would otherwise have started installing it. When an originated
route becomes best, the kernel route the daemon installed for a learned one is
now removed (RFC 4271 §9.1.2), so the host no longer forwards through the
displaced peer. This applies to IPv6 only.

eBGP peers are still sent `local_ipv6` whatever next hop was requested (#280).

Proved by `daemon/originate_next_hop_v6_tests.rs` (both RPCs, each peer type,
resolution, withdrawal, late-establishing sessions, kernel FIB),
`originated_next_hop.rs` and `prepare_outbound_v6` unit tests.

---

## 2026-11-30 (fib: install BGP routes with the immediate next hop — issue #299)

A route whose `NEXT_HOP` is behind a gateway was advertised but never installed: the
daemon gave `NEXT_HOP` itself to the kernel. It now installs the gateway and interface of
the route that resolves `NEXT_HOP` (RFC 4271 §5.1.3), for IPv4 and IPv6, and rewrites the
route when that one changes (§9.1.2).

Behaviour changes on Linux:

- Routes that failed to install now appear in the kernel table and carry traffic.
- Installed routes name an output interface.
- A route covering its own `NEXT_HOP` more specifically than the gateway route resolving
  it is no longer selected, nor is one for the same prefix as the route resolving it, at
  that route's metric or a preferred one (§9.1.2).
- An IPv4 originated route with a next hop behind a gateway is now installed when a
  routing change makes it best.
- A route that cannot be installed leaves no BGP route for its prefix. It stays
  advertised ([#317](https://github.com/dbrucknr/ironbgp/issues/317), open), is counted in the new
  `ironbgpd_bgp_fib_routes_uninstalled` gauge, and is retried when the resolving table
  changes.

Not covered: next hops behind routes that use nexthop objects ([#186](https://github.com/dbrucknr/ironbgp/issues/186)), link-local next
hops (no interface is known for them, [#62](https://github.com/dbrucknr/ironbgp/issues/62)), more than one leg of a multipath route
([#247](https://github.com/dbrucknr/ironbgp/issues/247)), a next hop that is another of the host's own addresses ([#318](https://github.com/dbrucknr/ironbgp/issues/318)), and
what an originated route's next hop means ([#280](https://github.com/dbrucknr/ironbgp/issues/280)).

### The daemon no longer touches routes it did not add

**Upgrade action needed:** routes left by an earlier version are not on record, so they stay
and block installation of their prefixes. Remove them before starting this version (see
`ironbgpd/README.md`, "Routes the daemon did not add").

It used to replace a static, IGP or other speaker's route with the same prefix, table and
metric, delete it on withdrawal, and remove every `proto bgp` route at startup. It now does
none of these. A blocked route is not installed, stays advertised ([#317](https://github.com/dbrucknr/ironbgp/issues/317)), is counted in
`ironbgpd_bgp_fib_routes_blocked` and installs once the other route has gone. What is the
daemon's own is recorded in `[daemon] fib_journal` (default `<config file>.fib-journal`),
which should be writable (issue #61). A route of its own that it cannot delete stays on
record and is retried, including both routes of a replacement that failed halfway.

### The route journal is required to install routes

**Upgrade action may be needed:** on Linux the daemon now exits at startup, before dialling
any peer, if it cannot use `[daemon] fib_journal` — for example when the configuration
file's directory is read-only. Set `fib_journal` to a writable path, or the new
`fib_install = false` to run without installing routes.

No kernel route is changed unless the change is first synced to the journal. If it stops
being writable while running, the kernel table is left as it is (withdrawals included),
`/readyz` fails with `kernel_fib_journal_unwritable`,
`ironbgpd_bgp_fib_journal_failing` is 1, and the daemon rewrites the journal on a backoff
and then applies what waited.

A route covering its own next hop that only a default route resolves is not selected; the
end-to-end tests that announced one now use a next hop outside the prefix.

API: `RouteLedger` records changes before they are made and can fail; `FibWrite` gains
`prepare`, `recover`, `unfinished` and `cleanup`.

API: `KernelFib::stale_bgp_routes` is replaced by `FibWriter::bgp_routes` (listing only) and
`FibWriter::remove_left_behind`; `FibWriter::with_ledger` takes a `RouteLedger`.

API: `FibWrite::install_v4` / `install_v6` take an `ImmediateNextHop`, `NextHopPath` has an
`onlink` field, and `NextHopOracle` has `is_resolvable_for`.

---

## 2026-11-30 (ironbgpd: the RFC 8538 stale timer — issue #216)

**Behaviour change.** A route kept by Graceful Restart is now removed once it
has been stale for 180 seconds, by default. Before, only the peer's Restart Time
bounded it, and only until the session came back: a peer that returned and never
sent End-of-RIB kept its stale routes for good, and with the "N" bit repeated
restarts could keep them indefinitely.

* New per-peer `stale_route_time` (seconds, default 180, `0` disables), as RFC
  8538 §4.1 requires: "MUST support a (configurable) timer, called the "stale
  timer"", which may be disabled but "MUST NOT do so by default".
* The time runs from the session loss that made the route stale. Neither
  re-establishment nor a further loss restarts it for a route still stale; a
  route re-announced in between is timed from the later loss.
* It runs while the session is down too, so a Restart Time longer than the
  stale time no longer decides alone how long routes are kept. Raise
  `stale_route_time` for such peers.
* `AddPeer` (gRPC) does not carry the setting; dynamic peers use the default.

Also fixed: when End-of-RIB removed a returned peer's stale route and another
peer's route became best, the returned peer was not advertised it.

Tests: `daemon::gr_stale_timer_tests` drives the event loop with a paused clock
and a real session over loopback with repeated restarts;
`daemon::stale_timer::tests` checks the timing against a per-route model.

---

## 2026-11-30 (tests: next-hop resolution with a non-default `fib_table` — issue #186)

Added `ironbgpd/tests/fib_table_next_hop/`, which runs the daemon between BIRD
peers in separate network namespaces and records what is selected, advertised and
installed with `fib_table` at its default, an empty table, a table holding covering
routes, and 0. No daemon behaviour changes.

It records that with a non-default table, next hops are resolved against that table
alone, so an empty one holds back IPv4 routes whose next hops the host reaches through
`main`. It also records two separate gaps: a route whose next hop is behind a gateway
is advertised but not installed (RFC 4271 §5.1.3), and IPv6 origination ignores the
supplied next hop.

---

## 2026-11-30 (ironbgp-sys, ironbgpd: a coalesced FIB withdrawal could leave a route in the kernel — issue #266)

The FIB writer keeps one pending operation per prefix, and a withdrawal named
the route type to delete. For IPv4 the kernel matches that type, so when the
superseded operation was the one that would have changed the type, the delete
missed:

* a unicast route, then an RFC 7999 null route released before the writer ran,
  left the **unicast route** installed;
* a null route, replaced by a unicast route withdrawn before the writer ran,
  left the **null route**, silently discarding traffic;
* a null route left by a previous run survived the startup cleanup.

`FibWriter` withdrawals now delete the `RTPROT_BGP` route whatever its type
(`RTN_UNSPEC`), for both `withdraw_*` and `withdraw_blackhole_*`. Routes of
other protocols are untouched. IPv6 was not affected: its delete ignores the
type.

Reproduced and verified on a real kernel (Linux 7.0.14, aarch64):
`ironbgp-sys/tests/kernel_fib_netns.rs` (run by CI) and
`ironbgpd` `fib::kernel_tests` (run by hand). The writer's coalescing is
also property-tested on every platform (`fib::tests::coalescing`).

---

## 2026-11-28 (ironbgpd: make the dynamic-peer sidecar readable by its owner only)

`dynamic_peers.toml` holds TCP MD5 passwords in clear text, but it was written
with the process umask, typically `0644`, so any local user could read them. On
Unix every write now creates a new file with mode `0600`, whatever the umask. A
leftover `dynamic_peers.tmp` is deleted instead of reused: reusing it kept its
looser mode, and a symlink there had the passwords written through it.

**Behaviour change:** other accounts can no longer read the sidecar, including
through a umask such as `027` or a `chmod 640`. As before, a write replaces the
file, so a mode, owner or ACL set on it by hand is not kept; this is now
documented. Startup also removes group and other access from an existing sidecar
and logs a warning; if untrusted users could have read it, change the passwords.
The config file's mode is not touched.

The atomic write and the handling of rejected entries and of an unreadable file
are unchanged. The write logic is in a new module with an `OwnerOnlyFile`
newtype. No RFC governs the file. Tests: `owner_only_file::tests` and the file
permission tests in `config::sidecar_tests`, among them
`stale_tmp_with_looser_mode_does_not_loosen_sidecar`.

---

## 2026-11-28 (ironbgp-session: intermittent timer-scheduler test)

`every_overdue_timer_is_serviced_within_a_bounded_number_of_turns` failed now
and then, on any branch. It allowed `2 * Timer::ALL.len()` calls, one too few:
a timer re-armed with a zero interval can tie with a timer that falls due at
the same instant, and goes ahead of it once if declared earlier. The bound is
now `2 * Timer::ALL.len() + 1`, and
`a_zero_interval_rearm_can_delay_an_overdue_timer_by_one_turn` pins the input
that failed in CI and shows the bound is reached. The scheduler's behaviour is
unchanged.

---

## 2026-11-28 (session, daemon: outbound messages stay within what the peer accepts — issues #96, #97, #222)

A route with many attributes, valid from one peer, could be re-advertised to
another as an UPDATE longer than that peer accepts, which resets that session.
Nothing at the transport stopped it, and the Extended Message limit required
both sides to advertise the capability although RFC 8654 §3–4 makes it
directional.

- A route too large for one UPDATE is now withdrawn from that peer and left out
  of its Adj-RIB-Out, for IPv4 as for IPv6 (RFC 4271 §9.2, RFC 8654 §4).
  Attribute discard to make it fit is deliberately not done.
- What is accepted follows our own advertisement on that connection alone; what
  is sent follows the peer's.
- `BgpCodec` refuses to encode a message over the limit or an OPEN whose
  one-octet lengths would wrap. An over-long NOTIFICATION is cut to fit
  (RFC 8654 §5). OPEN and KEEPALIVE over 4096 octets are refused on receipt.

**Breaking, `ironbgp-session`:** `BgpCodec::set_extended_message` is replaced
by `set_receive_limit` and `set_send_limit`, and `BgpReader::set_extended_message`
by `set_receive_limit`; `BgpWriter` gains `set_send_limit`. New:
`MessageSizeLimit`, `EncodeError`, `BgpMessage::encode_within`.

Tests: `tests/extended_message.rs` (real TCP, all four capability
combinations), `message::outbound_bounds_tests`, `daemon::oversized_route_tests`,
`outbound::v4_size_tests`.

---

## 2026-11-28 (client: TCP MD5 password no longer printed by Debug, breaking API change — issue #118)

**Breaking (pre-1.0):** `ironbgp_client::types::AddPeerParams::md5_password`
is now `Option<Md5Password>`, not `Option<String>`. Build one with
`Md5Password::new("…")?` or `"…".parse()?`; read it back with
`expose_secret()`. Consequences:

- An empty or over-80-byte password is refused where it is constructed.
  `add_peer` no longer returns `INVALID_ARGUMENT` for `Some("")`, which can no
  longer be written.
- With the client's `serde` feature, deserializing parameters that hold `""`
  or an over-long password now fails. The serialized form of a valid password
  is unchanged: a plain string, **in clear text**.

`AddPeerParams` derived `Debug` over a `String`, so `{:?}` printed the TCP MD5
key. The generated `AddPeerRequest` did too, on both sides of the gRPC API.
Both now redact it. `ironbgp peer add --md5-password` parses into the same
type and no error it reports quotes the value.

`Md5Password` lives in a new leaf crate, `ironbgp-credentials`, with no
required dependencies. The daemon's own copy is gone: `ironbgpd`,
`ironbgp-client` and `ironbgp-sys` share one definition and one 80-byte
limit (Linux `TCP_MD5SIG_MAXKEYLEN`; RFC 2385 §4.5 asks for at least that).
Deserializing a password from JSON no longer lets the parser quote a
non-string value in its error.

The bytes sent to the daemon and used to sign TCP segments are unchanged, as
are the config file and dynamic-peer sidecar formats.

Proven by `debug_of_add_peer_params_never_contains_the_key` (failed before the
fix), `prop_debug_output_does_not_depend_on_the_key`,
`the_server_receives_the_password_unchanged`,
`prop_add_peer_request_debug_never_depends_on_the_password`,
`boundaries_are_0_1_80_and_81_bytes` and
`peer_add_over_long_md5_password_is_not_echoed`.

---

## 2026-11-28 (ironbgpd: the UPDATE that exceeds the prefix limit no longer leaves routes behind)

The daemon sent the maximum-prefix Cease before the FIB was programmed or anything was propagated,
and teardown withdraws only what is still in the Loc-RIB. A prefix that the exceeding UPDATE also
withdrew or replaced therefore stayed in the FIB and in other peers' Adj-RIB-Out, and a withdrawn
blackhole's null route stayed programmed.

RFC 4271 §8.2.2 names the prefix limit as a reason for `AutomaticStop`, which "deletes all routes
associated with this connection". The daemon now does that as it decides on the Cease (RFC 4271
§6.7, RFC 4486 §4), for both families whichever limit tripped:

- withdrawals and replacements in the exceeding UPDATE reach the FIB, the null routes and other
  peers, with another peer's route taking over where there is one;
- what that UPDATE announces is deleted with the rest, and is never installed or advertised;
- the other peers are told at once, as for any lost session;
- nothing is left for Graceful Restart to retain if the connection is lost before the Cease is sent.

The peer's received-prefix count and gauge read 0 from the Cease rather than from the end of the
session.

Because the routes are deleted, the Cease is now sent as an RFC 8538 Hard Reset (Cease subcode 9,
carrying 6/1) to a peer with which the "N" bit was exchanged. As a plain Cease it would have had
both speakers retain routes (RFC 8538 §4). The peer's bit now counts even when its Restart Time is
0. Without the bit the NOTIFICATION is unchanged, and either form keeps the session down in the same
way. Operator stop and peer removal still send a plain Cease (issue #217).

`ironbgp-session` adds `NotificationMessage::into_hard_reset`.

Tests: `max_prefix_hard_reset_tests`, the Hard Reset cases in `session_restart_tests`,
`max_prefix_teardown_tests` (IPv4, IPv6, blackholes, other peers, and
`prop_the_exceeding_update_leaves_nothing_behind`), and unit tests in `daemon/connection_routes.rs`.

---

## 2026-11-28 (ironbgp-e2e: Graceful Restart tests that really lose the session)

`gr_phase2_eor_prunes_stale_routes_not_refreshed_by_peer` never lost its session. It disconnected
GoBGP from the Docker network, which sends nothing on TCP, and finished before the Hold Timer:
the withdrawn route left by an ordinary UPDATE, and the test passed even with the End-of-RIB sweep
removed from the daemon. It now uses a real FRR with `preserve-fw-state` whose `bgpd` is killed and
restarted, and requires the loss, the second establishment and the sweep of exactly one route.

RFC 4724 §4.2 at re-establishment now has e2e coverage, in
`ironbgp-e2e/tests/graceful_restart_reconnect.rs`:

- A scripted peer: F bit clear, family not listed and capability not received each remove the
  stale routes at once; F bit set keeps them until End-of-RIB.
- GoBGP 4.6.0, behind a relay that records its OPEN: it reconnects with the F bit clear.
- FRR 8.4.4 restarted without `preserve-fw-state`: F bit clear.

`mock_bgp_gr_peer` gained the `reconnect-*` and `relay` scenarios. The F bit that GoBGP, FRR and
BIRD send is tabulated in `ironbgpd/RFC.md`.

---

## 2026-11-28 (ironbgpd: remove stale routes the new session does not preserve — issue #215)

Issue [#215](https://github.com/dbrucknr/ironbgp/issues/215). RFC 4724 §4.2: once the session is
re-established, if the Forwarding State bit for an address family is not set in the newly received
Graceful Restart Capability, the family is not included in it, or the capability is not received at
all, the stale routes for that family MUST be removed immediately. The daemon decided from the
*previous* session's capability and never read the F bit, so those routes stayed until End-of-RIB,
or indefinitely without one.

- In all three cases the affected family's stale routes now leave the Adj-RIB-In, Loc-RIB, FIB,
  blackhole book and the other peers, before the returning peer is sent its initial table. IPv4 and
  IPv6 are decided separately. A family included with the F bit set is kept until End-of-RIB.
- **Behaviour change:** a peer that reconnects without setting the F bit now has its retained
  routes withdrawn until it re-announces them.
- One `<AFI, SAFI>` listed twice in a capability counts as preserved only if every entry sets the
  F bit (RFC 4724 gives no rule).
- The peer's capability is parsed once into a type in the new `daemon/gr_rules.rs`, which also
  holds the keep-or-remove decision as a pure function.

Tests that re-established with the F bit clear and expected the routes to survive now set it.

---

## 2026-11-28 (ironbgpd: claim preserved forwarding only when it was — issue #221)

Issue [#221](https://github.com/dbrucknr/ironbgp/issues/221). RFC 4724 §4.1: unless configuration allows otherwise, the Forwarding State (F) bit "can be set only
if the forwarding state has indeed been preserved". With the default `restarting = false`, a freshly
started ironbgpd set it after removing its kernel routes at startup, so a peer kept forwarding
towards an empty table until End-of-RIB.

- The F bit is now clear until this process has had an Established session with the peer, whatever
  `restarting` says, and set in every OPEN after that, including `RemovePeer` then `AddPeer`.
  `restarting` governs only the R bit.
- **Behaviour change:** after ironbgpd restarts, peers remove its routes when the new session
  establishes and learn them again. With `selection_deferral_time` set, that gap lasts until the
  deferred advertisement. Keeping the kernel routes across a restart is still open (`TODO.md`).
- Also fixed: an attempt that failed in OpenConfirm switched the next OPEN to F=1; and with
  `restarting = true`, a connection replacing an Established session (§4.2) was answered with R=1,
  F=0, which makes the peer flush our routes.
- **Breaking (`ironbgp-session`):** `SessionHandle::set_capabilities` and
  `SessionCommand::SetCapabilities` are replaced by `set_reconnect_capabilities` and
  `SetReconnectCapabilities`: a set given before `Start` that the session itself switches to once it
  has been Established. This replaces the capability refresh the daemon sent after each teardown
  (issue #148), which could not arrive in time for a replacement connection.
  The session also negotiates Extended Message and AS width from the set its OPEN carried, not
  from `SessionConfig`.
- The R and F bits are types in the new `daemon/gr_local.rs`.

---

## 2026-11-28 (ironbgpd: nothing more is accepted from a session the daemon is ending — issue #171)

After an UPDATE exceeded a peer's prefix limit, the daemon sent the Cease but kept the peer
registered until its `Terminated` event. UPDATEs the session had already queued still changed the
Adj-RIB-In, Loc-RIB, FIB, null routes and other peers' Adj-RIB-Out, drew a second Cease and pushed
out the restart deadline. A queued withdrawal that brought the peer back under the limit was
propagated normally.

RFC 4271 §6.7 lets the speaker terminate the connection at the limit, and §8.2.2 takes the
connection out of Established with that decision ("deletes all routes associated with this
connection", "drops the TCP connection"). `daemon/closing.rs` now records each session the daemon
has committed to ending, and its UPDATEs, End-of-RIB markers included, are ignored until the
session is over. A new session from the same peer is unaffected.

The same applies to the daemon's other teardowns, which had the same gap:

- an UPDATE-error session reset;
- a peer reset because its outbound UPDATE channel overflowed, from when the reset is issued;
- a peer being removed.

With the Graceful Restart "N" bit exchanged, the first two therefore retain the routes as they were
when the daemon decided, without changes queued behind that decision.

Tests: `closing_session_tests` (IPv4 and IPv6, latched and timed restart, both event-loop paths,
and `prop_nothing_changes_after_the_cease` over interleavings of UPDATE, `Terminated` and
`Established`).

---

## 2026-11-27 (Graceful Restart: a sent NOTIFICATION no longer retains routes without the N bit)

Issue [#203](https://github.com/dbrucknr/ironbgp/issues/203). RFC 4724 §4 keeps the normal BGP
procedures for a session that ends "due to the sending or receiving of a BGP NOTIFICATION message";
RFC 8538 §4 changes that only for speakers that exchanged the "N" bit. Only the receiving half was
followed:

- Hold Timer expiry, message header errors and unexpected messages in Established retained the
  peer's routes for its whole restart time without the N bit.
- The converse was wrong too: with the N bit, an UPDATE-error session reset and the daemon's own
  automatic resets flushed the routes, although RFC 8538 §4 says the speaker generating the
  NOTIFICATION "MUST also follow the rules for the Receiving Speaker".

**Behaviour changes**

- Without the N bit, Hold Timer expiry and detected errors now flush the peer's routes. A silent
  peer is withdrawn when the Hold Timer expires.
- With the N bit, they retain them, and so do UPDATE-error resets and automatic resets (for
  example Cease / Out of Resources after an outbound or event backlog).
- A TCP failure with no NOTIFICATION retains routes as before.
- Operator stop, peer removal and the maximum-prefix Cease flush as before. They still send a plain
  Cease rather than a Hard Reset (`TODO.md`).
- `ironbgpd_bgp_sessions_terminated_total` has a new `reason="notification_sent"`. Losses
  previously counted as `unclean` (Hold Timer expiry, header and FSM errors) or `operator_stop`
  (UPDATE errors, automatic resets) are now counted there.

**Breaking API change (`ironbgp-session`)**

- New variant `TerminationReason::NotificationSent(NotificationMessage)`. `Unclean` now means no
  NOTIFICATION in either direction; `OperatorStop` now means `Stop`, `Notification` or `Retire`.

Not exercised against GoBGP, FRR or BIRD by a new test.

---

## 2026-11-27 (ironbgpd: delete still-stale routes on a consecutive restart without the N bit)

Issue [#181](https://github.com/dbrucknr/ironbgp/issues/181). RFC 4724 §4.2, as replaced by
RFC 8538 §4.1: "If the "N" bit has not been exchanged with the peer, then to deal with possible
consecutive restarts, a route (from the peer) previously marked as stale MUST be deleted." The
daemon re-marked every retained route instead, so a peer that kept dropping before End-of-RIB could
keep an old route indefinitely.

- Without the N bit, a second loss now deletes the routes the peer has not re-announced since the
  first, in both address families: from the Adj-RIB-In, Loc-RIB, FIB and blackhole book, with
  withdrawals to the other peers. Re-announced routes are retained and marked stale.
- With the N bit exchanged in the session being lost, they are all retained.
- A session loss now also drops the interrupted session's End-of-RIB bookkeeping.

A test that expected an un-refreshed route to survive a second loss without the N bit now refreshes
it first.

---

## 2026-11-27 (ironbgpd: removing a peer tears it down once)

Removing an Established peer ran the session teardown twice: on its `Terminated` and again on its
`Retired`. The routes were withdrawn correctly, but the second run walked every best route in the
Loc-RIB again under the state write lock, and `WatchRoutes` subscribers received route events for
untouched prefixes both times.

- `Retired` now skips the teardown if `Terminated` already ran it for this removal.
- It still runs the teardown if no `Terminated` was handled while the peer was being removed (not
  Established, between sessions with Graceful Restart routes retained, or a session task that
  died), and if the session became Established again after that `Terminated`.
- `Retired` is still the only event that completes a removal.

The time saved has not been measured.

---

## 2026-11-27 (peers added at runtime get the RPKI reject-Invalid policy, #194)

With `[daemon.rpki]` and `reject_invalid = true` (the default), a peer added with `AddPeer` had
no RFC 6811 reject-Invalid import term, so RPKI-Invalid routes from it were accepted into the
Loc-RIB. Nothing was logged, and a later ROA change did not repair it, because re-evaluation
reused the same policy. Removing and re-adding a configured peer dropped the term too.

The term was appended once, at startup, to the peers that existed then, while `AddPeer` built
import policy separately.

**The fix**

- Startup and `AddPeer` now build a peer's IPv4 and IPv6 import policy in one function.
- The daemon remembers that reject-Invalid is on, so a peer added later gets the same terms as
  one present at startup. With `reject_invalid = false` neither gets the term.

**Operator note:** after upgrading, Invalid routes from runtime-added peers are rejected. Peers
that were persisted and loaded again at a restart already had the term.

---

## 2026-11-27 (ironbgpd: an export-default change keeps the session's `NEXT_HOP` — issue #179)

`SetExportDefault` re-advertised IPv4 routes to eBGP and `next_hop_self` peers with the router ID
as `NEXT_HOP`, even when the default did not change. A peer that cannot reach the router ID on
that link could not use the routes. RFC 4271 §5.1.3: for an external peer, by default "the BGP
speaker SHOULD use the IP address of the interface that the speaker uses to establish the BGP
connection to peer X".

It now uses the session's local address, as the table dump and incremental propagation do, falling
back to the router ID only when the session has no local IPv4 address. A call that leaves the
default unchanged sends nothing for routes already advertised with that address. IPv6 was not
affected.

Tests: `daemon/policy.rs` (eBGP, and iBGP with `next_hop_self`).

---

## 2026-11-26 — README claims match what was measured

- Removed the BIRD and GoBGP figures next to the MRT replay results; no run of
  either daemon through that replay backs them.
- Relabelled the stress-test timings: each is the time to add that phase's routes
  over gRPC, not to converge a table of that size.
- Described MRT announcement time and throughput as UPDATE construction plus
  transmission, since the timer covers both.
- Removed the "~99% fewer UPDATE messages" claim, and corrected when MRT
  convergence timing starts and the `--idle-ms` default.
- Dropped "production-quality" and "published crate" from the root README.

---

## 2026-11-26 (ironbgpd: `daemon/mod.rs` split into smaller modules)

A structural change with no intended change in behaviour. `daemon/mod.rs` had grown to about
21,700 lines, most of them inline tests.

- The inline test modules moved to `daemon/tests/`, grouped by topic. Test function names are
  unchanged; their module paths are not (`daemon::stall_tests` is now `daemon::tests::stall`).
- Production code moved to `bootstrap`, `command`, `peering`, `state`, `rib_snapshot`,
  `rpki_feed` and `event_loop`. The module docs in `daemon/mod.rs` say which layer each is in.
- Log events from the moved code carry the new module path as their target. A filter on
  `ironbgpd::daemon` still matches them.

---

## 2026-11-25 (session timers survive load and backpressure; RFC 9687 Send Hold Timer)

Issue [#102](https://github.com/dbrucknr/ironbgp/issues/102). The session loop's `biased;`
`select!` polled commands and inbound messages ahead of the timers, and awaited socket writes and
event-channel sends inline. Reproduced before the fix:

- a KEEPALIVE that was due was sent only after all 5,000 ready UPDATEs had been processed, and the
  HoldTimer only after all 20,000 ready ROUTE-REFRESH messages;
- a ConnectRetry waited behind 10,000 ready commands;
- with the peer not reading, the HoldTimer never fired and `Stop` had no effect;
- with the event consumer stalled, no KEEPALIVE was sent, `Stop` had no effect and a dead peer was
  not detected.

**The fix**

- The session task waits in one place. Overdue timers and ready input alternate, so neither starves
  the other (`transport/schedule.rs`, no I/O).
- Writes are buffered and flushed alongside everything else, in batches of about 8 KiB
  (`transport/link.rs`).
- Events that do not fit the channel are held in order and the peer is not read meanwhile
  (`transport/outbox.rs`).
- An overdue HoldTimer first reads up to 16 messages that have already arrived, so a session that
  was behind does not declare a talking peer dead.

**RFC 9687 (Send Hold Timer, updates RFC 4271)** was not implemented. A peer that kept sending
KEEPALIVEs behind a closed TCP window kept the session up for ever. It is now implemented, enabled
by default at the greater of 8 minutes and twice the negotiated hold time, and configurable per
session with the validated `SendHoldTime`. It restarts for each message written, including each one
of a batch the peer is taking slowly; part of a message does not count (`transport/sink.rs`).

**Behaviour changes**

- Sessions close with NOTIFICATION code 8 and `TerminationReason::SendHoldTimerExpired` when nothing
  can be sent for the `SendHoldTime`. The daemon reports it as `reason="send_hold_timer_expired"` and
  retains routes for Graceful Restart only if the RFC 8538 N bit was exchanged.
- A session whose events are never consumed is reset with Cease / Out of Resources once 64 events
  are held.
- Sending an UPDATE now restarts the KeepaliveTimer (RFC 4271 §8.2.2).
- A NOTIFICATION that cannot be written no longer loses the `Terminated` event. This was also fixed
  on `main` first, by [#167](https://github.com/dbrucknr/ironbgp/pull/167); its tests are kept,
  ported to the split transport ports.
- Dropping a session handle now ends its task. It used to spin on the closed command channel.
- UPDATEs and ROUTE-REFRESH are sent only in Established, as the API documented.
- `ironbgp_session_event_send_blocked_seconds` now measures how long events waited, per blocked
  episode; the session is no longer parked for that time.

**Breaking API changes (`ironbgp-session`)**

- `BgpTransport` is now `into_split()` into a `BgpReader` and a `BgpWriter` (`queue` without waiting,
  cancel-safe `flush` that resolves as messages complete, with a `MessagesWritten` count).
- `SessionConfig` and `FsmConfig` have a new `send_hold_time` field.
- New variants: `FsmInput::SendHoldTimerExpired`, `FsmOutput::{Start,Stop}SendHoldTimer`,
  `NotificationError::SendHoldTimerExpired`, `TerminationReason::SendHoldTimerExpired`.

New metrics: `ironbgp_session_send_hold_expired_total`,
`ironbgp_session_event_backlog_resets_total`.

**Measurements**

Taken before the per-message flush reporting above was added, and not repeated.

`ironbgp-loadtest`, one loader with a 1,133,510-prefix RIPE RIS table plus a 9 s control peer,
loopback, release build, Apple M2 Max; base is the commit this change sits on. One loader only, so
this is not PR-1's two-full-table-peer run.

| | Base | This change |
|---|---|---|
| Initial convergence, median of 19 runs (range) | 5.81 s (5.67–6.08) | 5.75 s (5.36–5.89) |
| Reconvergence, median of 9 runs (range) | 5.99 s (5.92–6.11) | 5.94 s (5.90–7.19, one outlier) |
| Peer teardown, median of 9 runs | 2.07 s | 2.09 s |
| Control peer longest silence in convergence (hold 9 s) | ≤ 3.01 s | ≤ 3.01 s |
| `event_send_blocked` total in convergence, median of 18 alternated runs (range) | 640 ms (364–915) | 634 ms (395–973) |

Base and branch runs were alternated except for six a side in the first two rows. `keepalive_lateness` is unchanged in kind. It grows only while `watch_routes` snapshots run: with the
harness temporarily set to a 9 s loader hold time and 60 s churn phases (5 alternated runs a side,
about 20 KEEPALIVEs per session per run), the loader and control sessions were late by nearly the
same total within each run on both sides (base 1.35–2.57 s, this change 0.20–2.85 s). That points at
daemon-wide stalls, not at either session loop; the cause was not isolated. The `event_send_blocked`
metric now samples a blocked episode rather than one parked send.

The failures this change fixes (a stalled consumer, a non-reading peer, input that never pauses) do
not arise in these loopback runs, so they are shown by tests, not by these numbers.

---

## 2026-11-25 (ironbgpd: route-reflector non-client split-horizon on every send path)

On a route reflector, a route from a non-client iBGP peer goes to clients only (RFC 4456 §6).
Only incremental propagation and the opening table dump applied that rule (issue #168):

- Session loss, Graceful Restart stale marking, End-of-RIB prune, deadline expiry and
  export-policy changes reflected one non-client's route to another.
- A non-client holding a client's route was sent no withdrawal when a non-client's path took over
  as best, and kept the old route. RFC 4271 §9.1.3: "the previously advertised route in that
  Adj-RIB-Out MUST be withdrawn from service".
- The rule looked up the source's live session, so a peer connecting while a non-client's routes
  were retained for Graceful Restart was sent them.
- The rule was skipped when the source peer was reached over IPv6.

The rule now lives in `propagate_prefix` / `propagate_prefix_v6`, which every send path goes
through, and an excluded route yields a withdrawal if it was advertised before. It reads the
source's peer type from the route itself, so it still holds once the session is gone.

Tests: `daemon/rr_split_horizon_tests.rs`. IPv6 session loss without Graceful Restart still sends
nothing (issue #160), so the IPv6 teardown cases use the flush of a family not covered by the
Graceful Restart capability.

---

## 2026-11-25 (ironbgpd: a route reflector no longer resets the session on an iBGP withdrawal)

A route reflector added `ORIGINATOR_ID` and `CLUSTER_LIST` to each UPDATE it *received* from an
iBGP peer. A withdraw-only UPDATE then looked like one with attributes but no reachable NLRI, so
the RFC 7606 §5.2 check found ORIGIN missing and reset the session (issue #177). Both address
families were affected, so the session dropped the first time an iBGP neighbour withdrew anything.

- Fixed at the cause (issue #135): the two attributes are now added when a route is reflected
  (iBGP-learned, advertised to an iBGP peer), as RFC 4456 §8 describes, and received routes are
  stored as received (RFC 4271 §3.2). Inbound loop detection is unchanged.
- Adj-RIB-In and Loc-RIB no longer show attributes this speaker added. Best-path selection now
  compares the received `CLUSTER_LIST` length (RFC 4456 §9), so a reflector no longer penalizes
  `Internal` routes against `ConfedMember` ones.
- The fallback that used this speaker's own BGP Identifier as `ORIGINATOR_ID` is gone. A route
  whose source's identifier is unknown (not reachable on an Established session) is not reflected.
- API change in `ironbgp-rib`: `AdjRibOut::new_reflecting` now takes the reflector's
  `CLUSTER_ID`, and `AdjRibOut::cluster_id` returns it.
- Tests: `daemon/rr_reflection_tests.rs`, including one through `run_event_loop`. The test of the
  removed fallback was deleted.

---

## 2026-11-25 (ironbgp-rpki: Error Reports for undecodable RTR PDUs)

An unknown PDU type, an unknown protocol version or a wrong Length ended the RTR session
without telling the cache why. Each is now answered as RFC 8210 §§7 and 12 require before
the connection is closed.

| Received | Error Report | Resume serial |
|---|---|---|
| Unknown PDU type | 5 "Unsupported PDU Type" | forgotten: next query is a Reset Query |
| Wrong Length | 0 "Corrupt Data" | forgotten |
| Unknown version during negotiation | 4 "Unsupported Protocol Version" | kept |
| Unknown version after negotiation | 8 "Unexpected Protocol Version" | kept |
| Malformed PDU of the other version after negotiation | 8 | kept |
| Any broken Error Report | none (§5.11) | kept |

The installed VRPs are kept in every case, and nothing of a failed transfer is published.

- **Behaviour change:** after an unknown type or wrong Length the client used to resume
  with a Serial Query; it now sends a Reset Query, as it already did for a forbidden prefix
  tuple, since the same serial would draw the same change set.
- **Behaviour change:** a malformed prefix at the *other* protocol version in an agreed
  session is now code 8 and keeps the serial (it was code 0).
- **Also fixed:** a Serial Notify of an unknown version during negotiation ended the
  session. §7 says to ignore it "regardless of the Protocol Version field".
- An unknown type or version is now refused once its declared Length has arrived (at most
  64 KiB), so the report can echo the whole PDU; before, the header alone ended the session.
- The v1 to v0 fallback is unchanged. The decode path for valid PDUs is unchanged.
- Proof: nine black-box tests over raw wire bytes, v0 and v1, in negotiation,
  mid-transfer and idle, all failing before; guard tests for "never answer an Error
  Report" and for the fallback; a property test of the same §5.11 rule.

---

## 2026-11-25 (`RemovePeer` ends the session and always completes)

Found by reading the code during issue #102, then reproduced over loopback before the fix:

- removing an Established peer left its session task and forwarding task running: the forwarding
  task owns the handle, which holds a command sender, so the session never saw its command channel
  close;
- removing a peer that was not Established (never connected, in OpenSent, or between sessions)
  never completed. Such a session reports no `Terminated`, so the peer stayed configured and every
  later `AddPeer` for it was refused.

A third problem, found while making the change and shown by a test: if a Graceful Restart peer's
connection failed just before `RemovePeer`, that termination opened a restart window for the peer
being removed. Its routes stayed in the Loc-RIB with nothing left to withdraw them.

**The fix**

- `SessionCommand::Retire` stops a session and ends its task, whoever still holds a sender. The task
  first delivers the NOTIFICATION and every pending event, then `SessionEvent::Retired`.
- `RemovePeer` sends it after the stop. `Retired`, being the session's last event, is the only one
  that completes a removal, from any state, including a peer held down after a max-prefix CEASE.
- Until then the address stays taken and `AddPeer` for it is ignored, so no event of the removed
  session can be mistaken for one of a later session. A repeated `RemovePeer` does nothing more.
- `Terminated` for a peer being removed still withdraws its routes at once, and opens no restart
  window.
- A session task that dies emits no `Retired`, so its forwarding task adds one, behind every event
  the session did emit.

**API change:** `SessionCommand` has a new `Retire` variant and `SessionEvent` a new `Retired`
variant.

---

## 2026-11-25 (ironbgpd: IPv6 announcements are split at the maximum message size — issue #178)

IPv6 prefixes with equal attributes and next hop were all packed into one `MP_REACH_NLRI`. At
about 570 /48s that passed 4096 octets (RFC 4271 §4.1), and a large enough group also passed
the 65535 of RFC 8654.

- `flush_updates_v6` splits each group into as many UPDATEs as the peer's negotiated limit
  needs, repeating the attributes and next hop in each.
- An IPv6 route that does not fit even on its own is no longer sent (RFC 4271 §9.2). Its prefix
  is withdrawn instead, so the peer does not keep an earlier version (RFC 8654 §4), and a
  warning is logged. Adj-RIB-Out still lists it, and attributes are not discarded to make it
  fit (RFC 8654 §4, SHOULD).
- Tests: `outbound::v6_size_tests`, `coalesced_ipv6_announcements_stay_within_max_len`.

---

## 2026-11-25 (Session loss now withdraws and replaces IPv6 routes at other peers — issue #160)

### Fixes

- When a session ended outside Graceful Restart helper mode (TCP failure, hold timer,
  NOTIFICATION, `RemovePeer`), the lost peer's IPv6 routes left the Loc-RIB and FIB but no
  UPDATE was sent: other peers kept the unreachable prefixes and never learned the
  replacement path. RFC 4271 §3.1 / §8.2.2 delete those routes and §9.2 requires
  advertising the result. IPv6-capable peers now get `MP_UNREACH_NLRI` or the new best
  route.
- `WatchRoutes` subscribers were not told about IPv6 changes on any teardown path: session
  loss, the Graceful Restart flush, stale marking, deadline expiry and the End-of-RIB prune.
  They now are.
- Not covered: IPv6 changes from a received UPDATE, a next-hop change or an import-policy
  change still emit no `WatchRoutes` event (issue #169). Local origination and withdrawal do.

---

## 2026-11-25 (docs: one changelog file per PR)

Every PR inserted its entry at the top of `CHANGELOG.md`, so each merge to `main` put other open
PRs into conflict and resolving it re-ran CI. Replaying 42 recent sync merges, 24 conflicted in
`CHANGELOG.md` and nowhere else.

- PRs now add `changelog.d/YYYY-MM-DD-slug.md` and leave `CHANGELOG.md` alone.
- `scripts/collect-changelog.sh` folds the fragments into `CHANGELOG.md`, newest first.

---

## 2026-11-25 (ironbgp-policy: prefix matching with per-entry length windows — part of issue #84)

`PrefixListCondition` answers an address-coverage question through an `IpSet`, which merges
adjacent ranges and carries no prefix length, so it cannot express exact, or-longer or
bounded-length matching.

- **New: `PrefixMatchCondition`.** It matches when any of its entries does. Each entry is an
  `ipnetx::prefix_match::PrefixMatch`: one prefix with its own length window (`exact`,
  `or_longer`, or `new(prefix, min, max)`). Entries are never merged, so one entry's bounds
  never apply to another's prefix.
- **Entry rules come from `ipnetx`:** `prefix length <= min <= max <= address width`, with
  host bits normalized. An empty list matches nothing.
- **Dependency:** the workspace now requires `ipnetx` 0.3.1, which adds `prefix_match`. The
  release is additive over 0.3.0.
- **Unchanged:** `PrefixListCondition` keeps its whole-range union semantics.
- **Not included:** And/Or combinators (the rest of issue #84) and any daemon configuration.

---

## 2026-11-25 (outbound UPDATE ordering — issue #159)

### Fixes

- A peer could be left with a route the daemon had withdrawn, or with replaced attributes,
  when several decisions for one prefix were buffered before a flush: withdrawals were sent
  first and announcements grouped by attributes, regardless of decision order. Only the
  last announce or withdraw per prefix is now sent.
- Session teardown, Graceful Restart, End-of-RIB catch-up and export-policy changes sent
  their UPDATEs ahead of decisions still buffered, with the same result. They now go
  through the peer's buffer.
- IPv6 prefixes with equal attributes but different next hops were packed into one
  `MP_REACH_NLRI` and advertised with the first one's next hop (RFC 4760 §3).

---

## 2026-11-25 (ironbgp-rib: one destination, one key — issue #71)

RFC 4271 §4.3 says of the bits that pad a prefix to an octet boundary that "the value of
[the] trailing bits is irrelevant" (RFC 4760 §5 repeats it for the multiprotocol
attributes). `Nlri` keeps whatever bits it is built with, and `LocRib`, `AdjRibIn` and
`AdjRibOut` keyed their hash maps on that raw value while the best-path prefix tree masked
it. Inserting `10.1.2.3/8` left `longest_match(10.9.8.7)` returning `None` and
`best_routes()` empty beside `len() == 1`; two spellings of one destination became two
entries that never competed in best-path selection. The session decoders mask, so wire
ingestion was not affected, but the management API was: `OriginateRoute` parses the
operator's prefix unmasked.

- `ironbgp-rib`: new crate-private `CanonicalNlri` whose only constructor masks. Every
  RIB map and `BestTable` is declared in terms of it, so a non-canonical key cannot be
  stored. It implements neither `Borrow<Nlri>` nor `Deref`, so a map cannot be probed with
  a raw `Nlri`. Public signatures are unchanged. (`ipnetx` 0.3.0 provides
  `IpPrefix::masked`, used underneath, but no canonical-prefix type.)
- `ironbgpd`: `originate_routes` / `withdraw_originated_routes` (IPv4 and IPv6) mask at
  the boundary, so `originated_routes`, route events and UPDATEs carry one spelling.
  `GetBestRoute` and `ListCandidates` label results with the stored NLRI.
- Behavior change: `Route::nlri`, iterator keys and `BestPathChange` prefixes are always
  canonical, whatever was supplied.
- Docs: `LocRib`'s rustdoc had been attached to the `RibView` trait declared below it; the
  trait now sits above.
- Proof: `ironbgp-rib/tests/canonical_prefix.rs` — the reported reproductions, host-bit
  variants at non-octet-aligned lengths (including /0, /31) through every entry point in
  both families, and properties comparing the hash-keyed and prefix-tree views with an
  independently masked model after every step of random operation sequences. 16 of its 17
  tests failed before the fix (the other guards that host routes are *not* merged), as did
  the three `issue_71_*` daemon tests. `canonical::tests` checks every length of both
  families.
- Benchmarks (Apple M2 Max, release, jemalloc; old → new; minimum of five rounds that
  alternated the two binaries, because other work was loading the machine). The new
  `prefix_keyed_ops` bench times one pass over all `n` prefixes:

  | IPv4 | 100 | 1 k | 10 k | Takeaway |
  |---|---|---|---|---|
  | `LocRib::insert` | 29.9 → 29.9 µs | 300 → 299 µs | 3.16 → 3.14 ms | unchanged |
  | `LocRib::best` | 2.45 → 2.43 µs | 24.8 → 24.1 µs | 264 → 252 µs | unchanged |
  | `LocRib::longest_match` | 3.04 → 3.00 µs | 30.4 → 29.5 µs | 314 → 313 µs | unchanged |
  | `LocRib::withdraw` | 28.4 → 28.4 µs | 299 → 300 µs | 3.21 → 3.25 ms | unchanged |
  | `AdjRibIn` insert + get + withdraw | 2.90 → 3.13 µs | 32.1 → 34.4 µs | 374 → 396 µs | +6–8 %, about 2 ns per prefix for three canonicalizations |
  | `AdjRibOut` insert + get + withdraw | 3.66 → 5.86 µs | 41.8 → 60.6 µs | 467 → 450 µs | see below |

  | IPv6 | 100 | 1 k | 10 k | Takeaway |
  |---|---|---|---|---|
  | `LocRib::insert` | 38.8 → 38.0 µs | 391 → 387 µs | 3.97 → 4.00 ms | unchanged |
  | `LocRib::best` | 5.54 → 5.53 µs | 59.2 → 59.3 µs | 568 → 560 µs | unchanged |
  | `LocRib::longest_match` | 6.74 → 6.63 µs | 70.3 → 69.9 µs | 710 → 700 µs | unchanged (was +10–19 % until tree reads stopped re-masking) |
  | `LocRib::withdraw` | 37.8 → 37.4 µs | 372 → 374 µs | 3.92 → 3.85 ms | unchanged |
  | `AdjRibIn` insert + get + withdraw | 3.52 → 3.66 µs | 37.8 → 40.5 µs | 464 → 470 µs | +1–7 % |
  | `AdjRibOut` insert + get + withdraw | 4.20 → 4.22 µs | 45.6 → 48.5 µs | 517 → 546 µs | 0–6 % |

  Existing benches: `loc_rib_insert_steady` (best-path hot path) `hot` 534 → 511 ns,
  538 → 505 ns, 538 → 508 ns and `scattered` 600 → 599 ns, 1.20 → 1.07 µs, 1.36 → 1.42 µs at
  10 k / 100 k / 500 k; `outbound_pipeline` (`AdjRibOut::insert` into empty tables) 1–4 % faster at
  1 / 10 / 50 peers; `peer_win_count/scan` (the pre-#106 scan, no longer a daemon path)
  4–11 % slower, because `best_peer` now canonicalizes its argument.

  The `AdjRibOut` IPv4 figures at 100 and 1 k are unexplained. The old binary varies a lot
  from run to run (1 k: 42–58 µs) while the new one sits near 60 µs, so the new code is
  slower in most runs, by anything from a few percent to about 45 %. A throwaway build with
  the masking removed from `CanonicalNlri::new` also measured ~59.5 µs, so the mask
  arithmetic is not the cause; code generation or memory layout is a guess, not verified.
  It does not show at 10 k or for IPv6. `outbound_pipeline` does not settle whether the
  daemon sees it: it inserts into empty tables, never one of this size. Tracked in issue #155.

---

## 2026-11-25 (a session the daemon resets reconnects; a prefix limit keeps it down unless told to restart)

`ironbgpd` reset sessions with `SessionCommand::Stop` and `SessionCommand::Notification`, both of
which the session treats as an operator stop: it goes to Idle with no ConnectRetry timer, and the
daemon only sends `Start` when a peer is added. That is right for some of the daemon's resets and
wrong for others. A reset for a full outbound UPDATE channel (whose log line said the session would
re-establish) or for an UPDATE error the daemon detects, such as RFC 7606 §5.2, left the peer down
until an operator acted. So did a maximum-prefix Cease even with `max_prefixes_restart` set, as the
idle-hold expiry only removed its own deadline.

**Behaviour changes**

- A stalled peer and a daemon-detected UPDATE error now reconnect after `connect_retry_time`, using
  the new `SessionCommand::AutomaticStop(notification)`.
- Maximum-prefix, `max_prefixes_restart` absent or `0`: the session stays down, as it did before. It
  neither dials nor accepts a connection, and no other daemon reset brings it back. Clear it by
  restarting the daemon, or with `RemovePeer` then `AddPeer`. A peer re-added that way has only the
  settings `AddPeer` carries, which do not include a prefix limit, until a daemon restart. The config
  documentation used to say such a peer would reconnect.
- Maximum-prefix, positive `max_prefixes_restart`: the session is started that many seconds after
  the Cease, whether that is shorter or longer than `connect_retry_time`. It does not dial or accept
  connections in between.
- `RemovePeer` now completes for a peer held down by its prefix limit. It used to leave the peer in
  `pending_removal` for good, so a following `AddPeer` was dropped.
- Cease subcodes: a stalled peer gets Out of Resources (was Administrative Shutdown). A session
  refused while held down gets Connection Rejected.
- An Idle session now closes an inbound connection. It used to take the socket and ignore it, which
  left the peer's connection open and unanswered.
- `Stop` and `Notification` sent while a reconnect is pending now cancel it, and `Notification` now
  stops the session from every state. Both used to be ignored in places, and the session dialled
  again.
- A teardown now completes when its NOTIFICATION cannot be written. The session used to abandon
  the rest of the teardown: no `Terminated` event, so the daemon was never told the session had
  ended, and no reconnect timer. This also affected hold timer expiry and `Stop` before this change.
- `FsmInput::ProtocolErrorNotificationToSend` is renamed to `FsmInput::AutomaticStop`. Nothing
  outside the FSM's own tests constructed it.

**RFC basis**

RFC 4271 §8.1.2 defines Event 2 (ManualStop, by the administrator) and Event 8 (AutomaticStop, by the
local system, with a maximum-prefix limit as its example). §8.2.2 leaves both in Idle. Whether and
when to start again is local policy: §8.1.1 `AllowAutomaticStart`, and the `IdleHoldTimer` that
holds a peer in Idle for a set time. §6.7 makes terminating on a prefix limit a matter of local
configuration and requires the Cease. §8.2.2 Idle: "the BGP FSM refuses all incoming BGP
connections for this peer."

**Tests**

`ironbgpd/src/daemon/session_restart_tests.rs` runs a real session against the event loop and
command processor. `ironbgp-session/tests/stop_and_restart.rs` covers the session commands.
`event_loop_idle_hold_blocks_reconnect` had been passing for the wrong reason: its fixture dropped
the update receiver, so the `Stop` it saw was the stalled-peer one.

---

## 2026-11-25 (ironbgpd: UPDATEs from a refused reconnect no longer reach the RIB)

When a peer reconnected during its max-prefix idle-hold, `run_event_loop` skipped
`on_established` and sent `SessionCommand::Stop`, but an UPDATE already queued behind the
`Established` still went through `on_route_update`. Its routes were installed in Adj-RIB-In and
Loc-RIB and advertised to other peers. If it again exceeded the prefix limit, it also pushed the
idle-hold deadline out and drew a second Cease.

- `on_route_update` now ignores every UPDATE from a session that is not registered (no
  `rib.peer_types` entry), whatever the reason: no table changes, no End-of-RIB handling, no
  NOTIFICATION. RFC 4271 §9: "An UPDATE message may be received only in the Established state."
  The idle-hold itself is local policy.
- The guard covers both the first-event and drain-loop paths. The received-UPDATE counter still
  counts the ignored message.
- Tests: `update_behind_rejected_established_is_ignored`,
  `coalesced_update_behind_rejected_established_is_ignored`,
  `update_from_rejected_session_does_not_rearm_idle_hold`,
  `update_from_unregistered_session_is_ignored`. All four failed on the old code.
- `test_on_route_update_missing_adj_rib_in_logs_and_returns` now establishes its peer first, so it
  still reaches the guard it tests.

---

## 2026-11-25 (ironbgpd: a batch that ends in a NOTIFICATION no longer drops the idle-hold Stop)

`run_event_loop`'s drain loop had two exits with two hand-written send sequences. When a coalesced
UPDATE needed a NOTIFICATION, the early exit never sent the `SessionCommand::Stop` owed to a peer
that had reconnected during its max-prefix idle-hold in the same batch. The daemon had not
registered that session, but nothing told it to close.

- The early exit now leaves the drain loop with `break` and shares the code after it, so both exits
  send capability refreshes, the NOTIFICATION, stalled-peer Stops and idle-hold Stops after the
  state write lock is released.
- The early exit also skipped `update_rib_sizes`, so the Loc-RIB and Adj-RIB-Out gauges missed
  changes made by events coalesced ahead of the failing UPDATE until a later batch refreshed them.
  It now refreshes them. `ironbgpd_event_loop_batch_events` is still not recorded on that exit.
- Tests: `idle_hold_reconnect_is_stopped_when_batch_ends_in_notification`,
  `early_exit_idle_hold_stop_is_sent_without_the_state_lock`,
  `drain_loop_early_exit_refreshes_loc_rib_gauge`. All three failed on the old code.
- The idle-hold is local policy. RFC 4271 §6.7 and RFC 4486 §4 require the Cease NOTIFICATION when
  a prefix limit is exceeded; neither defines a hold-off before the peer may reconnect.

---

## 2026-11-25 (AS-number rules on the wire: RFC 6793 AS4_PATH, RFC 7607 AS 0, RFC 9774 AS_SET — issues #109, #110, #111)

### Behavior changes (read before upgrading)

- **Routes carrying `AS_SET` or `AS_CONFED_SET` are no longer accepted or advertised**
  (RFC 9774 §3). A received one is a withdrawal of the routes in that UPDATE. There is no
  setting to permit them during a transition.
- AS 0 is refused in `local_as`, `confederation_id` and `remote_as`; a persisted dynamic
  peer with `remote_as = 0` is skipped. A peer claiming AS 0 gets NOTIFICATION Bad Peer AS.
- `AsPath::downgrade_for_two_byte_peer` returns `(AsPath, Option<As4Path>)`.
- `BgpMessage::decode` now returns `MalformedUpdate` for a path with a set or AS 0. The
  offending attribute stays in `update.attributes` when the action is treat-as-withdraw.
- By RFC 7606 §5.2, an UPDATE with such a path and **no reachable NLRI** (a withdrawal
  that still carries path attributes) now resets the session.
- Replaying real routing tables (`ironbgp-mrt`) installs fewer routes: those that carry
  a set are withdrawn.

### Fixes

- #109 (`ironbgp-types`): the AS4_PATH result kept confederation segments (RFC 6793
  §4.2.2). The rule now lives in the new `As4Path` type, whose only constructor excludes
  them and yields nothing when no non-mappable ASN remains. The daemon builders already
  stripped them; they and the session encoder now use the same constructor.
- #111: OPEN claiming AS 0 was accepted when no peer AS was expected; AS 0 was accepted in
  AGGREGATOR, AS4_PATH and AS4_AGGREGATOR; nothing stopped AS 0 being advertised. The FSM no
  longer starts a session while its own identity is AS 0. New types: `SpeakerAsn` (a
  non-zero AS number), `ReservedAsZero`.
- #110: sets were decoded, installed and re-advertised like any segment.
- Found on the way: treat-as-withdraw dropped `MP_UNREACH_NLRI` attributes already in the
  UPDATE, so those IPv6 withdrawals were lost and the older routes stayed installed.

### Structure

- `ironbgp-session/src/message/as_rules.rs`: the receive rules, one pure step of
  attribute decoding, before the AS4 merge.
- `ironbgpd/src/egress.rs`: the send rules, pure, the counterpart of `daemon/ingress.rs`.

### Performance

UPDATE decode, `cargo bench -p ironbgp-session --bench codec -- decode`, Apple M2 Max,
release. Before = `385fdd4`, after = this change; five alternating runs, median (best in
brackets). Other work was running on the machine.

| UPDATE | before | after | Takeaway |
|---|---|---|---|
| 1 prefix | 173 ns (170) | 178 ns (178) | about +6 ns per UPDATE |
| 100 prefixes | 859 ns (856) | 872 ns (842) | within noise |
| 1000 prefixes | 4.82 µs (4.79) | 4.82 µs (4.78) | within noise |
| 4-hop AS_PATH + AGGREGATOR | 183 ns (181) | 200 ns (185) | +4 to +17 ns |
| 32-hop | 185 ns (185) | 194 ns (190) | +5 to +9 ns |
| 128-hop | 192 ns (188) | 204 ns (194) | +6 to +11 ns |

The cost is per UPDATE, not per prefix. A first version of the checks cost about +35 ns at
128 hops; scanning each path once with a branch-free AS 0 test removed most of that. The
`decode_update_path_len` group is new.

---

## 2026-11-25 (ironbgpd: a coalesced session teardown refreshes the capability set — issue #148)

`run_event_loop` had two hand-written copies of `SessionEvent::Terminated` handling. Only the one
for the first event of a batch sent `SessionCommand::SetCapabilities`. With `restarting = true`, a
session whose teardown was coalesced behind other events therefore kept the set it was spawned
with: its later OPENs carried Restart State (R) = 1 and Forwarding State (F) = 0 for IPv4 and IPv6
unicast. RFC 4724 §4.2 says a speaker re-establishing a session MUST NOT set R unless it has
restarted, and a peer that receives F = 0 MUST delete the stale routes it retained for that family.

- Both arms now call one `handle_session_terminated`, which returns the refresh owed to the
  session. The send happens after the state write lock is released, including when the drain loop
  leaves early to send a NOTIFICATION.
- Tests: `coalesced_teardown_refreshes_capabilities`,
  `coalesced_teardown_refreshes_capabilities_when_batch_ends_in_notification`,
  `coalesced_capability_refresh_is_sent_without_the_state_lock`. All three failed on the old code.
- Unchanged: a session that has not reached Established since our restart still sends R = 1 after
  `graceful_restart_time` has passed. RFC 4724 §4.1 requires the Restarting Speaker to set R to
  re-establish a session and defines no expiry for it.

---

## 2026-11-25 (ironbgp-rpki: partial RTR PDUs and prefix tuple bounds — issues #89, #91)

**#89 — a refresh could lose the bytes of a partly received PDU.** The idle loop races the
socket read against the RFC 8210 §6 refresh timer. The read kept its header and body in
local buffers, so when the timer won mid-PDU those bytes were gone and the remainder was
parsed as a header: a spurious protocol error and reconnect on a healthy session.

- New pure `frame.rs` (`FrameDecoder`) and `transport.rs` (`Connection`). Partial PDUs live
  in the connection, so a read can be cancelled at any await point. Buffering stays bounded
  (one PDU of at most 64 KiB plus a 16 KiB read).
- The socket is read in 16 KiB chunks instead of two `read` calls per PDU.
- Proof: black-box tests split a Serial Notify at all 11 offsets, v0 and v1, with the
  refresh timer firing in the gap (all 22 failed before); exhaustive two-way splits;
  cancellation at every byte and at the cooperative-budget yield; property tests over
  segmentation and cancellation points; the `rtr_pdu` fuzz target now asserts that
  segmentation does not change the result.

**#91 — impossible prefix tuples were accepted.** A Prefix Length past the family was
silently skipped while the transfer still committed; a Max Length past the family, or below
the Prefix Length, was installed.

- A `Vrp<A>` new-type enforces `prefix_len <= max_len <= family width` (RFC 8210 §§5.1,
  5.6, 5.7; RFC 6810 §5) in its only constructor; Prefix PDUs decode into it and the table
  accepts nothing else.
- A violation sends Error Report 0 "Corrupt Data" with the offending PDU and drops the
  session. Nothing of the failed transfer is published, the completed generation is kept,
  and the next query is a Reset Query.
- **Behaviour change:** a record whose Max Length was below its Prefix Length used to count
  as *covering* (RFC 6811 §2), making routes under it `Invalid` and, by default, rejected.
  RFC 8210 §5.1 says Max Length MUST NOT be less than Prefix Length, so it is not a VRP;
  it no longer reaches the table. A cache that serves one now cannot update the router
  until it is corrected; the previous data stays until the Expire Interval.
- Address bits beyond the Prefix Length are cleared, as the table already did implicitly.
- API: `PduError::InvalidPrefix(VrpError)` is new (a breaking change for exhaustive
  matches). `for_testing` / `insert_roa_*` now panic on a tuple no cache could send.

**Cost** (M2 Max, release build, loopback full load from Reset Query to the completed-sync
notification; median of 301 / 201 / 101 runs):

| VRPs | before | after | Takeaway |
|---|---|---|---|
| 100 | 162 µs | 73 µs | 2.2× faster: bulk reads replace ~200 `read` calls |
| 1 000 | 1.12 ms | 0.29 ms | 3.9× faster: per-PDU `read` calls and allocations, not table inserts, were most of the cost |
| 10 000 | 11.4 ms | 2.28 ms | 5.0× faster; the new bounds check is not visible |

Median of five alternated before/after rounds; reproduce with
`cargo test --release -p ironbgp-rpki -- --ignored --nocapture sync_cost`.
`validate_v4` / `validate_v6` are unchanged.

---

## 2026-11-24 (ironbgpd: list_peers / get_peer no longer scan the Loc-RIB — issue #106)

`build_peer_state` counted `prefixes_accepted` by walking every best route once per
configured peer, and the peer handlers did it on a cloned `Arc<RibSnapshot>`. So each
`list_peers` call was O(table × peers), and while a reader held the clone the event loop's next
`Arc::make_mut` deep-copied both Loc-RIBs under the write lock. On the 1.13 M-prefix table of
the PR #114 harness that was `list_peers` p50 ~230 ms, write-lock holds up to 500 ms and an
extra RIB copy in RSS (1.24 → 1.9 GiB) while a management client polled at 10 Hz.

- `ironbgp-rib`: new private `BestTable` owns the best-path winner map **and** a per-peer win
  count. Its single mutator updates both, so the counts cannot drift; `LocRib::best_win_count(peer)`
  is O(1). `LocRib::best_win_counts_consistent()` is the O(table) audit used by tests.
- `ironbgpd`: new read port `daemon/peer_stats.rs` (`RibSnapshot::peer_rib_stats` →
  `PeerRibStats`, with a saturating `PrefixCount` newtype for the `u32` wire fields). `list_peers`,
  `get_peer` and `watch_peers` (initial state and each `Changed` refresh) read it under the
  `DaemonState` read guard and take **no** `Arc<RibSnapshot>` clone, so they cannot force a
  copy-on-write. `watch_peers` now subscribes and reads its initial state under one guard.
- Behavior change: `prefixes_accepted` now counts IPv4 **and** IPv6 wins. It read only the IPv4
  Loc-RIB, so an IPv6-only peer showed 0 beside a non-zero `prefixes_received`.
- Proof: `prop_loc_rib_win_counts_equal_full_recount` (random insert/withdraw/peer-down/
  reachability sequences, checked after every step) and
  `prop_accepted_count_matches_full_recount_through_daemon_paths` (through import policy,
  withdrawals, session teardown and re-establishment); `test_list_peers_cost_is_independent_of_loc_rib_size`
  (8 peers × 120 k prefixes; fails at ~545 ms on the old scan, passes in microseconds); the
  winner-follows tests in `grpc.rs`. Both counting tests were confirmed to fail with the decrement
  removed / the scan restored.
- Benchmark `peer_win_count` (Apple M2 Max, release, jemalloc, one peer of four, per call):

  | Loc-RIB prefixes | old scan | `best_win_count` | `LocRib::clone` (the forced CoW copy) |
  |---|---|---|---|
  | 100 | 4.0 µs | 3.7 ns | 3.8 µs |
  | 1 k | 45 µs | 3.0 ns | 49 µs |
  | 10 k | 397 µs | 2.9 ns | 499 µs |
  | 100 k | 5.4 ms | 2.9 ns | 10.7 ms |
  | 1 M | 100 ms | 3.7 ns | 127 ms |

  `list_peers` paid the scan column once per peer; a management read can no longer cause the
  right-hand column.
- Insert cost (new steady-state bench `loc_rib_insert_steady`: RIB built once with exactly n distinct
  /24s, asserted `rib.len() == n`, then a long loop, so no cold-start artifact; 3 alternating
  before/after runs; before = `19d82fc`). A winner-changing insert on one hot prefix costs
  533–552 ns before and 549–579 ns after (+~25–30 ns, about 5 %, the two per-peer count updates)
  at 10k / 100k / 500k. Across every prefix of the table ("scattered", cache-cold) the runs overlap:
  10k 731–778 ns before vs 705–788 ns after, 100k 1.30–1.42 µs vs 1.36–1.43 µs, 500k 1.59–1.71 µs
  vs 1.57–1.67 µs. A route's whole UPDATE path (policy, Adj-RIB-In, propagation) is many
  microseconds, so this is on the order of 1 % of it (an estimate, not a measurement). The older
  `loc_rib_insert` bench is not a reliable comparison: it rebuilds the RIB per criterion sample
  (cold first touches at 500k), and its `nlri_for` keeps only 16 bits of the index, so its 100k
  and 500k RIBs hold 65,536 distinct prefixes, not 100k/500k (left unchanged here).
- Full-table harness comparison (PR #114's `loadtest`, real `latest-bview.gz`: 1,133,510 IPv4
  prefixes, one loader on 127.0.0.1 + control peer on the LAN address, release builds, Apple M2 Max,
  `--scenarios converge,cow`, one run per cell). "old" = #114 head, "new" = #114 head + this change.
  The "management client polling at 10 Hz" rows are the issue's scenario (default probe); the
  "none" rows use `--probe-interval-ms 0`.

  | `cow`, churn only (2000 prefixes, 12 s) | `list_peers` p50 | longest write-lock hold | peak RSS |
  |---|---|---|---|
  | old, 10 Hz client | 236 ms | ≤ 500 ms | 1651 MiB |
  | old, no client | n/a | ≤ 10 ms | 1215 MiB |
  | **new, 10 Hz client** | **526 µs** (max 11.5 ms) | **≤ 10 ms** | **1215 MiB** |
  | new, no client | n/a | ≤ 10 ms | 1215 MiB |

  With the polling client the new daemon behaves like one with no client (same lock-hold bucket,
  RSS flat at the table size instead of +436 MiB). `converge`: `list_peers` p50 230 ms → 425 µs,
  max 1.22 s → 454 ms; lock holds and convergence time (5.6–6.2 s) unchanged. The control peer's
  keepalive stayed on cadence (≤ 3.45 s silence, hold 9 s) in all 12 windows. In the `cow`
  "churn + concurrent `watch_routes` snapshots" window `list_peers` p99 is still 0.9 s (old: 1.3 s)
  and RSS 2.1 GiB (old: 3.3 GiB with the client): `watch_routes` itself materialises the table and
  is out of scope here. Each cell is a single run on a loaded laptop; treat differences of a bucket
  as noise. Raw output is in the PR comment thread.
- Not changed: the other `snapshot()` callers (`list_routes`, `watch_routes`, ...) legitimately
  walk the table and still clone the `Arc`; moving them off the write-lock path is a separate
  change.

---

## 2026-11-24 (ironbgpd: authorize BLACKHOLE and re-import retained routes through one pipeline — issues #81, #82)

Both issues share one root cause: the daemon had no single import classification path.
`handle_update` looked for the BLACKHOLE community before import policy and programmed a
kernel null route for any peer, whatever its import default; `reapply_import_policy` and
Graceful Restart stale marking then treated the stored raw route as an ordinary unicast
candidate. RFC 7999 §3.3 allows honoring BLACKHOLE only if "the announced prefix is covered
by an equal or shorter prefix that the neighboring network is authorized to advertise" and
"the receiving party agreed to honor the BLACKHOLE community on the particular BGP
session", and requires that origin validation not "inadvertently block legitimate
announcements carrying the BLACKHOLE community".

- **New config: `blackhole_authorized_prefixes`** (per peer, list of IPv4/IPv6 prefixes).
  Setting it is the agreement; the list is the authorized scope; omitted = **denied**
  (RFC 7999 §4). Validated at parse time (`BlackholeScope`): non-empty, canonical prefixes.
  **Behavior change:** a BLACKHOLE-tagged announcement from a peer with no setting is now
  ignored (no null route, never unicast). Existing deployments that rely on BLACKHOLE must add
  the setting. Peers added over gRPC have no agreement.
- **One pipeline.** `ImportPipeline::classify_gated` (`daemon/import.rs`) turns a received
  route into `Accepted` / `Blackhole(AuthorizedBlackhole)` / `Rejected` / `BlackholeDenied`;
  UPDATE arrival, `set_import_default`, RPKI ROA-change re-evaluation and Graceful Restart
  stale marking all use it, and `ImportDecision::apply` reconciles the Loc-RIB and the
  blackhole book identically. `AuthorizedBlackhole` can only be minted by
  `BlackholeAgreement::authorize` (`daemon/blackhole.rs`) and is the only thing
  `BlackholeBook::claim` takes. Authorized requests are judged by the agreement *instead of* the
  import policy, so ROV and `import_default = "reject"` cannot block them; an RFC 9234 leak is
  still ineligible. A denied request is stored but never imported as unicast.
- **Null-route ownership is recorded, not inferred.** `BlackholeBook` replaces the
  `holds_blackhole` community scan: a null route is installed by the first peer to claim a
  prefix and withdrawn by the last to release it, so a denied/dropped request can never delete
  another peer's route and two peers share one. `program_effects` (`daemon/fib.rs`) is the one
  place best-path and null-route changes become FIB port calls: a unicast change for a
  blackholed prefix is not programmed over the null route, and the Loc-RIB best route is
  restored when the blackhole goes.
- **Graceful Restart (#82).** Stale marking marks the Adj-RIB-In in place
  (`AdjRibIn::mark_all_stale` now returns the count, not raw clones) and re-imports through the
  pipeline: rejected routes stay out, LOCAL_PREF / communities / next hop / ingress OTC survive,
  authorized blackholes stay blackholes, and EOR / expiry sweeps release null routes. The
  originally reported rejected-route and LOCAL_PREF repros had already been fixed on main by
  #139/#140; they remain as pinned regression tests. Only the peer's own prefixes are
  re-propagated, in address order.
- **Also fixed:** an address family a GR peer did not advertise was cleared from the Adj-RIB-In
  at unclean termination but its Loc-RIB entries, FIB routes and advertisements lingered until
  the restart timer (`flush_family_v4/v6`).
- **Performance** (`gr_stale_marking_cost`, 60 000 IPv4 routes × 2 candidates, release build,
  Apple M2 Max): stale marking ~110 ms (~1.9 µs/route) vs ~130–145 ms before — one fewer
  `Route` clone per route, a single `Arc::make_mut`, and propagation limited to the peer's
  prefixes in address order (hash-order propagation was ~25 % slower).
- **Tests:** `issue_81_82_tests.rs` (the reported defects through the real entry points; the
  three BLACKHOLE ones fail on the pre-fix tree), `blackhole_tests.rs` (authorization, ROV
  exception, leak, revocation, multi-peer, GR lifecycle, config → agreement, model property
  tests: never unicast, book == authorized stored requests, fresh import == arrival, idempotent),
  unit tests for `BlackholeScope`, `BlackholeAgreement`, `BlackholeBook`. e2e: BLACKHOLE tests
  in `ironbgp-e2e/tests/fib.rs` now configure the agreement and gain denied / out-of-scope /
  IPv4 `/32` / IPv6 `/128` cases (Docker + Linux kernel; compiled, not run on macOS).
- Docs: `ironbgpd/RFC.md` (RFC 7999, RFC 4724), `RFC_AUDIT.md`, `ironbgpd/README.md`.

---

## 2026-11-24 (ironbgp-session: malformed-UPDATE recovery goes through the FSM — issue #98)

`handle_primary_message` handed a `BgpMessage::MalformedUpdate` straight to
`handle_malformed_update`, which applied RFC 7606 recovery itself and sent
`SessionEvent::RouteUpdate` on the event channel without ever asking the FSM. So a recoverable
malformed UPDATE (attribute discard, treat-as-withdraw) crossed the route-event boundary in
`OpenSent`/`OpenConfirm` — states where RFC 4271 §8.2.2 processes no UPDATE at all — and a
session-reset outcome in those states fed `ProtocolErrorNotificationToSend` to an FSM that only
handled it in `Established`, so no NOTIFICATION was sent and the connection stayed open. Real-wire
reproduction (before the fix): an UPDATE with a malformed `AGGREGATOR` in place of the peer's
OPEN made the session emit a `RouteUpdate` and send nothing.

RFC basis (read from the primary text; RFC 4271 §8.2.2, RFC 7606 §2/§3/§5.2, RFC 6608 §3):
Events 27 (`UpdateMsg`) and 28 (`UpdateMsgErr`) are *state-dependent*. Idle ignores them;
Connect/Active stop the ConnectRetryTimer, drop TCP and go Idle; OpenSent/OpenConfirm send a
Finite State Machine Error NOTIFICATION (RFC 6608 subcodes 1/2) and go Idle; Established processes
a valid UPDATE (Event 27: restart the HoldTimer) or, for an UPDATE error, sends an Update-error
NOTIFICATION and goes Idle (Event 28). RFC 7606 only changes *which* errors are Event 28 versus
recovered in place; it does not authorize processing an UPDATE before Established.

- New `fsm::UpdateRecovery` (`src/fsm/recovery.rs`): the pure RFC 7606 decision (session reset /
  treat-as-withdraw / attribute discard, incl. §3(h) precedence and §5.2 Missing-NLRI escalation).
  `make_treat_as_withdraw` and `is_nlri_less_with_attributes` moved here from the transport,
  with their tests. The type is opaque and only the FSM can consume it, so recovery cannot take
  effect outside the state machine: the transport has no path from a `MalformedUpdate` to
  `event_tx` any more (`handle_malformed_update` is gone).
- New `FsmInput::MalformedUpdate(UpdateRecovery)` (`MessageReceived(MalformedUpdate)` is
  normalised to it) with per-state handling as above. A recovered UPDATE in Established is now an
  ordinary Event 27 UPDATE, which also fixes a latent bug: recovered UPDATEs did **not** restart
  the HoldTimer, so a peer sending only RFC 7606-recovered UPDATEs would have been timed out.
- Review follow-up (Codex, PR #143): RFC 6608 §4 requires the FSM Error NOTIFICATION's Data
  to be "a 1-octet, unsigned integer that indicates the type of the unexpected message" in
  OpenSent, OpenConfirm *and* Established; every such NOTIFICATION was sent with empty Data. All
  four sites now carry the type octet (2 for an UPDATE, malformed or not; 1 OPEN, 4 KEEPALIVE,
  5 ROUTE-REFRESH) via the new `BgpMessage::type_code`.
- Connect/Active now treat a received UPDATE (valid or not) per §8.2.2 (drop to Idle) instead of
  silently ignoring it.
- The transport still classifies a session-reset recovery as `TerminationReason::OperatorStop`
  (locally detected: immediate flush, reconnect scheduled), unchanged.

Regression tests (each confirmed failing before the fix): the full state × outcome matrix with
exact outputs and normal-UPDATE parity in `src/fsm/update_error_tests.rs`; real loopback-TCP /
real-`BgpCodec` tests in `tests/malformed_update_fsm.rs` — raw payload bytes in OpenSent and
OpenConfirm (exact NOTIFICATION incl. the RFC 6608 type octet off the wire, connection closed, no session event), Established
discard/withdraw/reset (exact NOTIFICATION Data, `Terminated(OperatorStop)`, reconnect on a new
connection) and HoldTimer restart. Not done: a Docker/ironbgpd scenario (the e2e images are
shared tags; building them from this branch would replace other work's images) — the daemon-side
defenses behind the session boundary are unchanged and not re-exercised end to end. Pre-existing,
unchanged and noted for follow-up: an FSM-error teardown before Established leaves the peer in
Idle with no ConnectRetryTimer (same as any other OpenSent/OpenConfirm protocol error).

---

## 2026-11-24 (ironbgpd: withdraw the older route when a replacement is dropped before import policy — issue #138)

Same bug shape as #80 (PR #131), for announcements that never reach import policy.
`handle_update` dropped an AS_PATH loop (local AS or Confederation Identifier), AS 0, an
invalid IPv4 NEXT_HOP and an invalid IPv6 next hop with a bare `continue`. If the dropped
announcement replaced a route the same peer had advertised earlier, that older route stayed
in Adj-RIB-In and Loc-RIB: still selected, installed in the FIB and advertised, although
RFC 4271 §9 says the new route "SHALL replace the older route in the Adj-RIB-In, thus
implicitly withdrawing the older route from service". (A loop in the MP_REACH_NLRI
IPv4/IPv6 lists was worse: the NLRI were cleared without being counted or logged.)

- New pure module `daemon/ingress.rs`: `IngressGate` (our AS, Confederation Identifier and
  addresses) returns an `IngressDrop` for an AS_PATH or next hop, and
  `IngressDrop::disposition` maps the reason to what happens to the peer's route:
  `TreatAsWithdraw` for AS 0 (RFC 7607 → RFC 7606) and a syntactically invalid NEXT_HOP
  (RFC 4271 §6.3 + RFC 7606 §3(e): unspecified, loopback, multicast, broadcast; IPv6
  unspecified or multicast) — removed from Adj-RIB-In and Loc-RIB; `Ineligible` for an AS
  loop (RFC 4271 §9.1.2, RFC 5065 §4) and our own address as NEXT_HOP (RFC 4271 §6.3 (a)) —
  the replacement is stored in Adj-RIB-In and the peer has no Loc-RIB candidate, the same
  `ImportDecision::Rejected` reconciliation as #80.
- `route.rs`: one `withdraw_route` helper now serves WITHDRAWN ROUTES, MP_UNREACH_NLRI and
  every treat-as-withdraw (it replaces seven copies of the same eight lines), so the ways a
  route can be withdrawn cannot drift apart. A superseded BLACKHOLE route's kernel null
  route is reported for removal on every one of them.
- `reapply_import_policy` takes the gate, so soft reconfiguration (default-policy or ROA
  change) reaches the same verdict as arrival and cannot install a looped route kept in
  Adj-RIB-In.
- The next-hop check is now one function for both families and every NLRI source (it also
  covers a v4 next hop on an MP_REACH IPv6 route and a v6 one on an IPv4 route, which were
  unchecked).
- Behavior change: an AS-looped announcement is now stored in Adj-RIB-In (it was silently
  not stored). It counts toward max-prefix like a policy-rejected route.
- Review follow-ups (Codex, PR #139): Graceful Restart stale marking
  (`mark_stale_and_repropagate`) re-judges each retained route with the gate and import
  policy instead of inserting raw Adj-RIB-In routes into the Loc-RIB, so a looped,
  own-NEXT_HOP or policy-rejected route is not resurrected when the peer drops (the gate is
  built before teardown forgets the local address); a syntactically invalid NEXT_HOP
  *attribute* withdraws every NLRI of the UPDATE (RFC 7606 §2); a dropped BLACKHOLE-tagged
  announcement is not retained, so its tag cannot later be mistaken for an installed null
  route. Second review round: the gate falls back to `GracefulRestartState::retained_local_v4`
  (our last IPv4 address toward the peer), so own-NEXT_HOP routes stay rejected when a ROA or
  default-policy change re-evaluates the retained routes after teardown cleared `local_addrs`;
  and the whole-UPDATE NEXT_HOP check applies only when the classic NLRI field uses the
  attribute (RFC 4760 §3: MP-only UPDATEs ignore a stray NEXT_HOP).

Regression tests: `daemon/ingress_drop_tests.rs` — through `DaemonState::on_route_update`,
sole best replaced, takeover, no earlier route, mixed UPDATEs, re-evaluation, BLACKHOLE,
IPv4 and IPv6, every drop reason — plus a model property test; unit tests in
`daemon/ingress.rs`; e2e `as_loop_replacement_withdraws_the_older_route_session_stays_up`
and `invalid_next_hop_replacement_withdraws_the_older_route_session_stays_up`. See
`ironbgpd/RFC.md`. Still open: the session-side AS 0 checks (#111), a *non-dropped*
replacement does not retire an older BLACKHOLE route, and raw BLACKHOLE routes can still
reach selection through GR stale marking and re-evaluation (#82).

---

## 2026-11-24 (ironbgp-rpki: Cache Reset, negotiated version/session, atomic publication, cache expiry)

Four P1 defects in the RTR client (`ironbgp-rpki`), fixed together because they share
the sync state machine. Expected behaviour was derived from RFC 8210 §§4–8, 12 (read
from the RFC Editor text) with RFC 6810 and the 8210bis draft checked for amendments;
none of the four clauses is changed by them.

- **#87 Cache Reset as a normal reply to a Serial Query (§5.3/§5.9/§8.3).** It was
  `UnexpectedPdu`: the connection dropped and, because the old serial was still
  remembered, every reconnect repeated the refused Serial Query. Now the serial is
  forgotten at once and a Reset Query follows on the same connection; the old VRPs keep
  being served until the replacement load completes. A Cache Reset anywhere else (in
  reply to a Reset Query, or after a Cache Response) is a protocol violation — the old
  test that expected a resync there cited §5.7 and has been replaced.
- **#90 Negotiated version and session identity (§5.1, §5.8, §7).** A Cache Response
  with another session ID was accepted as a continuation; any Cache Response could change
  the protocol version; End of Data was checked only against its own Cache Response;
  idle Serial Notifies were not checked at all. Now: a session mismatch sends Error
  Report 0, flushes the cache and reconnects with a Reset Query; a PDU at another version
  than the negotiated one sends Error Report 8 and drops the session; a v0 answer to a
  v1 resume is a separate session and restarts at v0; Serial Notifies during negotiation
  are ignored whatever their version. The decisions live in a socket-free `protocol.rs`
  (`SessionId`, `Serial`, `Resume`, `Negotiation`, `Exchange`, `Violation`).
- **#88 Consistent data, serial and notifications.** Prefix PDUs were applied to the
  live table as they arrived, while the serial and the notification waited for End of
  Data. Records are now staged (a snapshot for a full load, a delta for an incremental
  update) and published with the serial, status and the notification at a validated End
  of Data, so a failed sync leaves the previous generation intact and resumable. Required
  invalidation (§5.1 flush) now notifies subscribers. Measured on an M2 Max: a 500 000-VRP
  load stages in 51 ms and installs in ≈ 0.3 µs (the replaced tables are freed after the locks are released, ≈ 20 ms); a 20 000-record delta applies in 1.9 ms
  under the table locks. A full load now needs old + new tables in memory at once.
- **#86 Cache expiry (§6).** The Expire Interval was read and thrown away. A monotonic
  deadline (`End of Data + Expire`) is now enforced by a watcher that runs independently
  of the connection: when it passes, all VRPs and the resume state are discarded (every
  validation result becomes `NotFound`), `RtrStatus::expired` is set and subscribers are
  notified. Connecting, bytes, Serial Notifies, stalled queries, "No Data Available" and
  reconnect back-off do not extend it; only a completed sync does. v0 sessions use
  `RtrConfig::expire_interval`; advertised intervals are clamped to the RFC ranges;
  `RtrConfig::validate()` checks the configured defaults. A delta that was in flight when
  the cache expired is discarded and a Reset Query issued.

Proof: 27 black-box regression tests (`src/regression_tests.rs`, loopback cache that
accepts every connection, paused clock for expiry) all fail on the previous `main` and
pass now, plus 36 socket-free unit tests of the state machine and timers and 4 of config validation. Not changed (separate
issues): #89, #91, #92, #93, #94.

## 2026-11-24 (RFC 6793: AS_PATH and AGGREGATOR used four-octet ASNs on every session)

**Bug (issue #95).** `ironbgp-session` read and wrote every ASN in `AS_PATH` as four
octets, whatever the peer negotiated; `AGGREGATOR` was width-aware on decode only. A valid
UPDATE from a peer without the four-octet AS capability — `AS_PATH` value `02 01 fd ea`,
AS_SEQUENCE of AS 65002 — was rejected as a truncated segment and its NLRI withdrawn, and
some longer legacy paths whose bytes happened to tile as four-octet ASNs were silently
misparsed into garbage ASNs. On the send side an OLD peer received four-octet `AS_PATH` and an
8-byte `AGGREGATOR`. The daemon's AS_TRANS substitution (`downgrade_for_two_byte_peer`) only
changed the ASN values, never the widths, and `AS4_PATH`/`AS4_AGGREGATOR` from an OLD peer
were never read into the path (the RFC 6793 §4.2.3 gap tracked since 2026-07-16).

**Fix.** A new `AsnWidth { Two, Four }` (`AsnWidth::negotiate(local, peer)`: four-octet only
if the capability was advertised to *and* received from the peer) replaces the bare
`four_byte_asn: bool`. The transport derives it once at `SessionEstablished` and hands it to
*both* the reading and the writing `BgpCodec` (the writer previously never learned the
negotiated capabilities). The codec then implements RFC 6793 in full:

- receive, two-octet peer: two-octet `AS_PATH`/`AGGREGATOR`; `AS4_PATH` merged into `AS_PATH`
  by the new `AsPath::reconstruct_with_as4_path` (§4.2.3: N<M ignores `AS4_PATH`; otherwise
  prepend the N−M leading hops, keeping leading/adjacent confed segments);
  `AS4_AGGREGATOR` replaces an `AS_TRANS` `AGGREGATOR`, and a non-`AS_TRANS` `AGGREGATOR`
  makes `AS4_AGGREGATOR` and `AS4_PATH` ignored; confed segments in `AS4_PATH` are discarded
  and reported; malformed `AS4_PATH` is attribute-discard (§6);
- receive, four-octet peer: `AS4_PATH`/`AS4_AGGREGATOR` are discarded and reported (§4.1, §6);
- send, two-octet peer: two-octet `AS_PATH`/`AGGREGATOR`, `AS_TRANS` for non-mappable ASNs,
  and `AS4_PATH` (confed excluded; omitted when every ASN is mappable) / `AS4_AGGREGATOR`
  generated when the caller has not attached them (§4.2.2);
- send, four-octet peer: `AS4_*` are never written (§4.1);
- RFC 7606 §7.2: a zero-length `AS_PATH` segment is now treat-as-withdraw (it was accepted);
  segments over 255 ASNs are split on encode instead of wrapping the one-octet count.

`ironbgpd` now also builds the `AS4_AGGREGATOR` for a non-mappable aggregator and omits
`AS4_PATH` when the only four-byte ASN sits in a confed segment (§4.2.2 "MUST NOT send"),
so UPDATE packing sees the true attribute sizes. `BgpCodec::set_four_byte_asn(bool)` and
`BgpTransport::set_four_byte_asn` became `set_asn_width(AsnWidth)`;
`BgpMessage::decode_with_limit_and_caps` is public and takes an `AsnWidth`;
`BgpMessage::encode_with(AsnWidth)` is new (`encode()` = four-octet, as before).

**Proof.** 35 wire-level tests in `message/asn_width_tests.rs` use hand-derived RFC bytes (the
issue's exact `02 01 fd ea`, a misparse-prone multi-segment path, AS_TRANS + `AS4_PATH`
merge, every §4.2.3/§6 branch, exact encode bytes, the 255 limit) plus five new proptest
properties; three loopback-TCP tests in `tests/transport.rs` drive a raw-socket legacy peer
through the whole OPEN → negotiation → codec chain in both directions. Mutating the codec to
ignore the width fails 21 of the original 34 of them; removing the transport's `set_asn_width` call
fails both legacy-peer TCP tests. `session_message` fuzz target now decodes at both widths.
Not covered: a live run against a real two-octet-only speaker (still tracked in `TODO.md`).
Related and untouched: #96 (extended-message/AS-width setup reads possibly stale
`Session.config` capabilities — `AsnWidth::negotiate` is now the single place to fix it for
the AS width), #97 (outbound size/length overflow — the segment split here removes only the
`AS_PATH` count wrap).

---

## 2026-11-23 (GH #105: metrics hooks now run for every event the event loop coalesces)

`run_event_loop` coalesces every event already queued behind the first into one
write-lock hold, but called its metrics hooks only for the first. The drain
loop handled Established, Terminated and RouteUpdate events without them, so
under load `ironbgpd_bgp_session_up` could stay at 1 for a peer that was
gone, `sessions_established_total` / `sessions_terminated_total` /
`updates_received_total` undercounted, and `adj_rib_in_prefixes` was stale
(read 785,254 against a true 1,133,510).

- The coalesced Established, Terminated and RouteUpdate arms now call the same
  hooks as the first-event arm, in the same order (Terminated records the
  reason before `on_terminated` consumes it).
- The first-event Terminated arm `continue`s before the end-of-batch gauge
  refresh, so `ironbgpd_bgp_loc_rib_prefixes` stayed at its pre-teardown
  value; it now refreshes the RIB-size gauges before returning.
- Three regression tests drive queued events through `run_event_loop` with a
  recording metrics recorder; each was confirmed to fail on the old code for
  the reported reason (`session_up` stuck at 1, no series for a coalesced
  Established, no Loc-RIB gauge after a first-event teardown).
- End to end: five full-table `ironbgp-loadtest` runs (converge, churn,
  teardown, reconverge; 1,133,510 prefixes) show no `METRIC DISCREPANCY`, where
  every convergence previously did and ~3 in 10 teardown checks hit the stuck
  `session_up`. The harness's teardown and reconverge scenarios now cross-check
  `session_up` so a regression is flagged. Convergence write-lock totals were
  3.25-3.52 s versus 3.1-3.7 s before: the per-event hooks add no measurable
  cost.

**Same root cause, not fixed here:** the coalesced Terminated arm also never
sends `SessionCommand::SetCapabilities` (the RFC 4724 §3 R-bit refresh the
first-event arm performs). Two hand-copied versions of the per-event handling
will keep drifting; that is a protocol-behaviour question, tracked separately.

## 2026-11-23 (PR-1 load harness `ironbgp-loadtest` + first full-table measurements)

New crate `ironbgp-loadtest` (binary `loadtest`, `just loadtest`): spawns a
real `ironbgpd`, connects N loader peers that each announce a full MRT table
plus one quiet control peer with a 9 s hold timer, and runs `idle`, `converge`,
`cow`, `teardown`, `reconverge` and `export` scenarios. Each reports the control
peer's longest keepalive silence, gRPC `list_peers` latency, peak RSS and the
daemon's own lock-hold / event-batch / session-blocked histograms, diffed over
exactly that scenario's window. See `ironbgp-loadtest/README.md`.
`ironbgp-mrt` became lib + bin so the UPDATE builder
(`build_update_messages`, `build_withdraw_messages`) is shared.

**First measurements** — one loader announcing a 1,133,510-prefix RIPE RIS
dump over loopback, Apple M2 Max, release build. *Not* the PR-1 exit-criteria
run (that needs ≥ 2 loaders; see below). The control peer's keepalive silence
stayed at 3.0–3.2 s in every window; it never approached the 9 s hold time.

| Scenario | Longest single write-lock hold (upper bucket bound) | gRPC `list_peers` worst |
|---|---|---|
| Initial convergence | ≤ 2.5 s (3.1–3.7 s total over 4–8 k batches; > 1,024 events coalesced into one hold) | 1.0–1.9 s |
| Teardown of a full-table peer | **one hold of 1.1–1.5 s** | 1.0–1.2 s |
| Reconvergence into a populated RIB | ≤ 2.5 s | 2.4 s |
| Churn of 2,000 prefixes, no management client | ≤ 25 ms | — |

- **Session backpressure is real and measured.** During convergence the
  loader's session task was parked on the full event channel 96,486 times for
  2.72 s in total (up to 250 ms at a stretch). That task owns the session's
  keepalive timer, so a busy *sending* peer delays its own keepalives.
- **A `list_peers` call makes the daemon clone the RIB under the write lock.**
  `build_peer_state` scans the whole Loc-RIB per peer (~230 ms on this table)
  while holding the `Arc<RibSnapshot>`, so the next event-loop mutation hits
  `Arc::make_mut`'s copy-on-write. A/B on identical churn: with the 10 Hz
  probe, single holds up to 500 ms and RSS 1.24 → 1.9 GiB; with it off, holds
  ≤ 25 ms and flat RSS. Cause inferred from the code path plus those two
  signatures, not isolated with a profiler. `watch_routes` snapshots do not
  have this effect on hold time (they cost ~760 MiB of RSS instead).
- **Daemon metrics bug, found by this harness (fixed — see the entry above).** The event loop
  calls `on_route_update`, `on_session_established` and
  `on_session_terminated` only for the first event of each coalesced batch;
  its drain loop handles the same events without them. Observed: the
  Adj-RIB-In gauge reads 785,254 when the daemon holds 1,133,510, and a
  coalesced Terminated left `ironbgpd_bgp_session_up{peer}` at **1** for a
  peer the daemon's own log and gRPC state showed as down.
- **Reconnect delay after an Established session ends.** The FSM goes to
  `Idle` and ignores inbound connections until its ConnectRetry timer fires
  (120 s by default), so a peer that flaps and redials gets no OPEN for that
  long. Observed directly; not changed.

**Harness corrections from review of PR #114** (2026-11-25):

- Silence before the control peer's first recorded message was not measured: a
  daemon that sent nothing after the handshake read as 0 ns and **OK**. It is
  now measured from the handshake KEEPALIVE. A one-loader full-table re-run
  with the fix (`idle`, `converge`, `cow`, `teardown`, `reconverge`; same
  machine and dump size) read 3.00 s in five windows and 3.69 s in the
  `watch_routes` window, hold 9 s.
- Bulk sends and the harness's `get_peer` / `set_export_default` calls had no
  deadline, so a stalled daemon hung the run instead of failing it. Each is now
  bounded by `--timeout-secs`, as is the startup readiness check.

**Not yet done** (PR-1 exit criteria): a run with ≥ 2 simultaneous full-table
peers (needs `lo0` aliases on macOS), the `export` scenario (needs ≥ 2
loaders), Graceful Restart recovery, route refresh and RPKI cache replacement.

## 2026-11-23 (PR-1 control-plane stall instrumentation — measurement only, no behaviour change)

First step of `PRODUCTION_READINESS.md` PR-1: make the stalls measurable before
changing the architecture. New Prometheus histograms (real buckets, 100 µs–30 s,
so `histogram_quantile()` works):

- `ironbgpd_state_lock_wait_seconds{kind}` / `ironbgpd_state_lock_hold_seconds{kind}` —
  every steady-state write-lock acquisition on `DaemonState` (event loop,
  RPKI install/re-evaluation, FIB change, GR deadline, selection deferral,
  max-prefix idle, MRAI, and the mutating gRPC handlers) via the new
  `lock_timing::write_timed` guard. `kind` is the call site, never peer-derived.
  The single startup acquisition that wires the FIB writer and route oracles
  before any session exists is deliberately not timed.
- `ironbgpd_event_loop_batch_events` — events coalesced under one
  `event_batch` hold (the drain loop is currently uncapped).
- `ironbgp_session_event_send_blocked_seconds{peer}` — time a session task
  was parked on a full event channel. That task also owns the hold/keepalive
  timers, so this is the direct backpressure path from a slow daemon loop to
  missed KEEPALIVEs. Fast path is a `try_send`; only genuinely blocked sends
  are timed.
- `ironbgp_session_keepalive_lateness_seconds{peer}` — how far past due the
  keepalive timer was serviced (also exposes starvation by the `biased;`
  `select!` ordering, independent of the daemon loop).

`ironbgp-session` gains a dependency on the `metrics` facade crate (a no-op
unless the embedding application installs a recorder). Not yet done: the
two-full-table-peers + control-peer load run that PR-1's exit criteria require.

---

## 2026-11-23 (IPv6 ECMP: re-read a set after a delete leaves an inferred head)

Follow-up to PR #122. A dump describes an IPv6 ECMP set only through its first sibling,
so a mixed-protocol set learned from a dump was misclassified for as long as it existed:
a BGP-first static+BGP set never used its static route, even after the BGP route was
deleted, and a static-first set counted its BGP route until that route was deleted.

A delete changes which sibling the kernel describes. When an `RTM_DELROUTE` leaves a set
headed by a route whose protocol is inferred (`RouteMirror::inferred_set_head`), the
snapshot supervisor (from #59) dumps that route's table again through a new port method,
`RouteFeed::reread`, and applies the set with `RouteMirror::redescribe`: the new head's
protocol is reported, a lone route is described in full, and the remaining inferred
siblings take the new head's protocol. The netlink adapter runs each read on a socket of
its own with `NETLINK_GET_STRICT_CHK`, filtered by table and device, because no request
can select one prefix (`ip_valid_fib_dump_req` rejects a nonzero `rtm_dst_len`;
`RTM_F_FIB_MATCH` describes the sibling the multipath hash picks), and accepts it only
on `NLMSG_DONE`. Notifications already received (up to 1024) are applied before the
dump, so a burst of deletes costs one dump per table and device; each change is still
signalled at once, and the snapshot lock is not held across the dump. A read that fails
or outlasts the dump timeout is dropped; an overrun met while reading ahead leaves the
set to the resynchronization. Untracked routes
with an inferred protocol are now kept whole instead of as a hash.

Live tests: a BGP-first mixed set regains its static path after the BGP delete, and a
static-first set stops counting its BGP route after the static delete; both fail without
the re-read, and both wait for its result (a marker route's notification can be applied
while it runs). The supervisor's fake-kernel tests cover batching, stalled and failed
reads, and an overrun while reading ahead. Still unresolved: the misclassification while
the head is installed, non-head siblings of sets of three or more, failed re-reads, and
deletes notified during a resynchronization's IPv6 dump (see the crate README).

## 2026-11-23 (RFC 4271 §9.2.1.1: MRAI-suppressed replacements were never sent)

**Bug.** `propagate_to_all_peers` ran `propagate_prefix`, which commits the new
route to the peer's Adj-RIB-Out, *before* the MRAI check. When MRAI held back a
replacement toward an eBGP peer (< 30 s since that destination was last
announced), the destination went into `mrai_pending`, but the Adj-RIB-Out
already claimed the replacement had been sent. At expiry `flush_mrai_pending`
re-propagated it, the Adj-RIB-Out diff came out `NoChange`, and the peer kept the
stale path indefinitely. That violates §9.2.1.1: "the last route selected SHALL
be advertised at the end of MinRouteAdvertisementIntervalTimer". The IPv6 path
applied no MRAI at all, although the clause is per destination and RFC 4760 does
not exempt MP_REACH_NLRI.

**Fix** (`ironbgpd/src/daemon/route.rs`, `ironbgpd/src/outbound.rs`). A new
generic `MraiTracker<A>` replaces the `mrai_last_sent`/`mrai_pending` maps, with
one instance per address family. `MraiTracker::gate` wraps each destination's
Adj-RIB-Out diff. When an announcement inside the interval is held back, the
gate restores the Adj-RIB-Out entry the peer actually has, so the release at
expiry diffs against that entry and sends the last route selected. Withdrawals
still bypass MRAI and cancel any held-back announcement. This deliberate
deviation from RFC 4271 follows RFC 1771 §9.2.3.1's "to avoid long-lived black
holes" exemption and is now cited in `ironbgpd/RFC.md`. A family-agnostic
`OutboundDecision` trait lets one gate serve `PrefixDecision` and
`PrefixDecisionV6`.

**Tests.** `daemon/mrai_flush_tests.rs` drives real UPDATEs through
`on_route_update` and the MRAI timer sequence (`flush_mrai_pending` →
`flush_pending`). It asserts that the held-back replacement reaches the peer at
expiry (v4 and v6), that the *last* selection wins, that a reverted selection
sends nothing extra, that the Adj-RIB-Out holds the route actually sent, that
withdrawals go out immediately and cancel a held-back announcement (v4 and v6),
and that iBGP peers are exempt (§9.2.1.1 option (b)). Five of these failed
before the fix. The tautological `mrai_*` unit tests in `daemon/mod.rs` (one
asserted only that an enum it had just built matched itself) were replaced by
tracker unit tests, including real per-destination readiness coverage.

`ironbgpd/RFC.md` §9.2.1.1 was rewritten. iBGP moves from ❌ to ✅: the RFC
offers "SHOULD NOT apply to routes sent to internal peers" as a compliant option,
and the old row misread the 5 s §10 default as a SHOULD. The section also lists
the paths that still bypass the gate: session termination, graceful restart,
selection-deferral release, and the initial dump.

---

## 2026-11-23 (issue #80: a rejected replacement withdraws the old candidate)

`handle_update` stored a replacement advertisement in Adj-RIB-In before running
import policy, and on `Reject`/`Next` only counted the rejection. The peer's
previously accepted route stayed in the Loc-RIB, selected, installed in the FIB
and advertised, although RFC 4271 §9 says the replacement "SHALL replace the
older route in the Adj-RIB-In, thus implicitly withdrawing the older route from
service" and §9.1.2 only considers "routes that are eligible". Both address
families, and therefore ROV-Invalid (RFC 6811) and OTC-leak (RFC 9234 §5)
replacements too, were affected.

Import is now one generic path, `ironbgpd/src/daemon/import.rs`:
`ImportDecision::{Accepted(Route), Rejected}` (`#[must_use]`) is the Phase 1
result, and its only consumer, `apply`, inserts an accepted route or withdraws
the peer's candidate. `import_announcement` serves both `handle_update`
branches; `reapply_import_policy` is now generic and replaces the v4/v6 copies,
so arrival and re-evaluation apply identical decisions. Per accepted route the
cost is unchanged; a rejected route costs one extra Loc-RIB lookup.

Regression tests: `ironbgpd::daemon::import_reject_tests` (FIB, peers,
Adj-RIB-In and candidate set for sole-best, takeover, no-churn, rejected →
accepted, ROV and OTC cases, both families) and the model property test
`prop_loc_rib_candidates_are_latest_accepted_advertisement_per_peer`.

Replacements dropped before import policy (AS_PATH loop, AS 0, invalid NEXT_HOP) were
fixed afterwards by issue #138, above.

---

## 2026-11-23 (ironbgp-rib, ironbgpd: RFC 4456 §9 reflected-route tie-breakers — issue #69)

### [ironbgp-rib] ORIGINATOR_ID and CLUSTER_LIST now take part in selection

`best_path::prefer` compared the advertising peer's BGP Identifier at RFC 4271
§9.1.2.2 (f) and then the peer address. It ignored the ORIGINATOR_ID and
CLUSTER_LIST stored on the route, so two reflected routes were ordered by their
reflectors' identifiers. RFC 4456 §9: "If a route carries the ORIGINATOR_ID
attribute, then in Step f) the ORIGINATOR_ID SHOULD be treated as the BGP
Identifier of the BGP speaker that has advertised the route", and "a BGP Speaker
SHOULD prefer a route with the shorter CLUSTER_LIST length" between (f) and (g),
with an absent list counting as zero.

- New `EffectiveRouterId` (re-exported from the crate root). Its constructor
  `for_route(peer_bgp_id, originator_id)` is the only place the substitution
  rule lives. Its `Ord` is preference order: the RFC 4271 §6.8 unsigned-integer
  comparison, with an unknown identifier ranked after every known one.
- New accessors `Route::originator_id`, `Route::cluster_list_len` and
  `Route::effective_router_id`, and builder setters
  `RouteBuilder::originator_id` / `RouteBuilder::cluster_list`.
- **Behavior change:** step (f) is no longer *skipped* when only one side's
  identifier is known. That rule was not transitive: a = 1.1.1.1 on .3,
  b = unknown on .2 and c = 1.1.1.2 on .1 formed a cycle, so `max_by` picked an
  iteration-order-dependent winner. The test asserting the skip was rewritten
  as `test_select_best_known_bgp_identifier_beats_unknown`.

### [ironbgpd] Ingestion stores the attributes selection now depends on

- The IPv6 path parsed ORIGINATOR_ID and CLUSTER_LIST but never stored them. A
  route reflector therefore re-advertised IPv6 routes without the attributes it
  had inserted on ingress, which defeats RFC 4456 §8 loop prevention downstream.
- RFC 7606 §7.9/§7.10: these attributes "received from an external neighbor
  [...] SHALL be discarded using the approach of 'attribute discard'". They were
  stored from any peer. Once they decide step (f), an eBGP peer could win the
  tie-break with a forged ORIGINATOR_ID. They are now kept only from `Internal`
  peers. A confederation Member-AS peer gets no RFC 5065 exception for them,
  which matches the existing outbound stripping toward `ConfedMember`.

### Tests

- `ironbgp-rib` `best_path::reflection_tests`: both issue acceptance cases;
  absent CLUSTER_LIST = 0; (f) before CLUSTER_LIST before (g); direct versus
  reflected; ORIGINATOR_ID without a known peer identifier; unknown identifiers;
  earlier steps still dominate. Proptests: an RFC reference model, and a strict
  total order over tied candidates. `prop_prefer_is_a_strict_total_order` now
  mixes known/unknown identifiers and RR attributes, and its saved seed is the
  pre-fix cycle. `route::tests` covers `EffectiveRouterId` ordering and
  substitution.
- `ironbgpd` `daemon/rr_tie_break_tests.rs`, through real UPDATE ingestion:
  IPv4 and IPv6 selection, attribute discard from External and ConfedMember
  peers (both families, plus selection), and RR reflection of IPv6 routes with
  ORIGINATOR_ID and CLUSTER_LIST.
- Every new test fails against either the old selector or the old ingestion.

### Performance

New `select_best_reflected_tie` benchmark (M2 Max). The candidates tie through
step (e), so every comparison reaches the tie-breakers. The existing
`select_best` group is unchanged (within ±0.7%). With equal decision work (no
ORIGINATOR_ID) the tie-break path costs +0% / +1.7% / +8.4% at 2 / 10 / 100
candidates, about 2.5 ns per comparison that reaches step (f). The extra cost is
the heap read of the boxed `RareAttrs` that ORIGINATOR_ID now requires. Keys are
built only once every earlier step has tied, without allocation.

---

## 2026-11-23 (ironbgp-rib, ironbgpd: conventional Graceful Restart keeps ordinary route preference — issue #68)

### [ironbgp-rib] Stale routes are no longer depreferenced

`best_path::prefer` ranked any fresh route above any Graceful-Restart-stale
route before every other criterion, so a peer restart could move selection
(and forwarding) from a LOCAL_PREF-300 route to a LOCAL_PREF-100 one for the
whole restart window. The test that proved it,
`stale_loses_to_non_stale_before_all_other_criteria`, cited RFC 4724 §4.2 —
which requires the opposite: the router "MUST NOT differentiate between stale
and other routing information during forwarding" (kept verbatim by RFC 8538
§4.1). RFC 9494 §1 is explicit: "in conventional GR, route preference is not
affected"; only Long-Lived GR depreferences retained routes (§4.4), and only
for a speaker that advertised the LLGR Capability (§4.3).

- **Breaking (workspace-internal):** `Route::stale: bool` is replaced by
  `Route::staleness: Staleness` (`Fresh` | `GrStale`, `#[non_exhaustive]`,
  re-exported from the crate root). Its rustdoc carries the selection
  semantics and RFC basis, and states that LLGR is not implemented — an LLGR
  variant would be added separately rather than overloading `GrStale`.
- `prefer` no longer reads staleness. A stale route competes on its
  attributes until the peer replaces it, End-of-RIB sweeps it, or the
  Restart Time expires (all unchanged).
- `prepare_outbound` / `prepare_outbound_v6` reset staleness on the
  advertised copy. Staleness took part in `Route`'s `PartialEq`, so marking a
  selected route stale made the outbound copy differ from `AdjRibOut` and
  re-sent an identical UPDATE for every retained prefix to every peer —
  the churn RFC 9494 §1 says conventional GR avoids.

### Tests

- `ironbgp-rib`: `conventional_gr_stale_route_keeps_its_higher_local_pref_preference`
  (the issue's acceptance case), `..._with_lower_local_pref_still_loses`,
  `..._wins_on_every_later_decision_step`, `conventional_gr_staleness_is_not_a_tie_breaker`
  (§9.1.2.2 (f) and (g)); proptests `prop_conventional_gr_staleness_never_changes_the_winner`,
  `prop_prefer_ignores_conventional_gr_staleness`, and
  `prop_prefer_is_a_strict_total_order` (irreflexive, asymmetric, total,
  transitive over every triple of 3–6 candidates, staleness mixed in);
  `test_prepare_outbound_never_carries_staleness`; `AdjRibIn` mark/replace tests.
- `ironbgpd`: new `daemon/gr_preference_tests.rs` — iBGP LOCAL_PREF-300
  route retained over a fresh LOCAL_PREF-100 one (Loc-RIB and FIB), no UPDATE
  on stale marking (with and without an alternative, IPv4 and IPv6), fallback
  to the fresh route on Restart Time expiry, replacement on re-announcement
  and End-of-RIB sweep. All failed before the fix.
- Rewritten because they asserted the old behavior:
  `stale_marking_lets_fresh_peer_win_immediately` →
  `stale_marking_keeps_equally_preferred_route_selected`;
  `stale_mark_repropagates_withdrawals_to_established_observer` →
  `stale_mark_sends_no_update_to_established_observer`. The two
  repropagation stall-path tests now force an Adj-RIB-Out desync, since stale
  marking alone no longer sends anything.

Found while writing the ordering proptest, **not** fixed here (unrelated to
staleness): step (f) is skipped when only one side's BGP Identifier is known,
which is not transitive — with ids `a=1`, `b=None`, `c=2` on peers `.3`,
`.2`, `.1`, `c ≻ b ≻ a ≻ c`. The proptest keeps each candidate set
all-known or all-unknown and documents why.

---

## 2026-11-23 (issue #67: withdraw when an UPDATE removes the last feasible path)

`LocRib::insert` returned `BestPathChange::Unchanged` whenever no best route
remained after the insert, without checking whether one existed before. A
replacement UPDATE (RFC 4271 §9 implicit withdrawal) whose NEXT_HOP is
unresolvable could therefore remove the only selected route from the Loc-RIB
(§9.1.2: "Unresolvable routes SHALL be removed from the Loc-RIB and the
routing table") without the FIB writer ever hearing about it — the kernel kept
forwarding via the old next hop. Outbound withdrawal to peers was already
correct, because propagation re-reads the Loc-RIB per affected prefix.

The replay-model property test written for this fix also found the mirror
bug in `LocRib::withdraw`: removing one of several candidates that were *all*
unresolvable emitted a spurious `Withdrawn` for a prefix that was never
selected, which would make the FIB writer delete a kernel route BGP never
installed.

Both are fixed structurally: `insert`, `withdraw` and `recompute_all` now
derive their `BestPathChange` from one private
`BestTransition::between(previous, next, replaced)`, an exhaustive match on
the `(Option<PeerId>, Option<PeerId>)` selected-peer pair. No extra clones
on the insert path. Regression tests: RIB unit tests (both families), a
`BestTransition` truth table, `prop_loc_rib_change_stream_replays_to_best_table`
(change stream replayed onto an empty map equals `best_routes()` after every
insert / withdraw / peer-down / reachability operation), and
`ironbgpd::daemon::last_feasible_tests` (FIB `Withdrawn`, WITHDRAWN ROUTES /
MP_UNREACH_NLRI to peers, Adj-RIB-In retention, both families).

---

## 2026-11-23 (issue #66: TCP MD5 keys on the BGP listener)

`run_bgp_listener` received the TCP MD5 key map as `_md5_passwords` and never used it, and
its comment claimed the listener used "the keys that were active at bind time". No key was
ever installed on the listening socket, for static or dynamic peers, so a configured
`md5_password` protected only the connections ironbgpd dialled. An unsigned connection
from the peer's address was accepted and handed to the session. RFC 5925 §8: required
TCP MD5 "must be added to all outgoing segments and validated on all incoming segments".

**New in `ironbgp-session`: `transport::listener`.**

- `ListenerKeys` is the table of inbound keys and their state on the listening sockets
  (`set_peer`, `remove_peer`, `admission`, `is_current`, `configured`), over the
  `TcpMd5Port` from #58.
- `BgpListener::bind` creates the socket (`IPV6_V6ONLY` for IPv6, `SO_REUSEADDR`, never
  `SO_REUSEPORT`), installs its family's keys, and only then calls `listen()`. Later
  `set_peer` / `remove_peer` calls change the live socket at once (Linux updates an
  existing key in place, `__tcp_md5_do_add`).
- **Key changes replace the socket.** Linux copies the listener's key into each
  connection when its handshake completes (`tcp_v4_syn_recv_sock`, `tcp_md5_key_copy`)
  and appends it to the accept queue a moment later (`inet_csk_reqsk_queue_add`), so a
  connection created before a key was added or changed has no key, and no amount of
  waiting proves that every such connection has reached the queue. After a key is
  installed while listening, `BgpListener` takes up to `backlog + 1` queued connections
  off the socket (rejecting the changed peer's), shuts it down, and binds a new socket at
  the same address with every key installed before `listen()`. `shutdown(SHUT_RD)` on a
  listener runs `tcp_disconnect` → `inet_csk_listen_stop`, which discards the queue; a
  late append checks `sk_state != TCP_LISTEN` under the queue lock and discards the
  connection; a half-open handshake on the closed socket is re-looked-up and checked
  against the new socket's keys. Only installed adds and rotations trigger this, not
  removals or refused keys. This replaces an earlier draft of this PR that waited 100 ms
  between two clearings of the queue, which the PR review showed could not be a barrier.
- **Accepted connections carry a stamp.** `BgpListener::accept` returns an `Inbound` with
  an `AuthStamp`; `ListenerKeys::is_current` is false once the peer's key has been set
  since. The listener re-checks connections it buffered while replacing the socket, and
  ironbgpd re-checks after looking up the session (`route_inbound`), so a connection
  accepted unkeyed just before `AddPeer` never reaches the new session.
- Whether a socket replacement is needed is a per-family counter, so screening a
  connection costs O(1) in the number of configured keys.
- A required key the host cannot enforce, or any `setsockopt` failure, rejects the peer's
  inbound connections (the kernel would not have checked them) and is reported to the
  caller. `best-effort` admits them unauthenticated with a warning.

**`ironbgpd`.** Static peers' keys are recorded by `build_daemon` and installed by each
listener before it listens. `AddPeer` installs the key before the peer is added to
`incoming_senders`; `RemovePeer` removes the peer from `incoming_senders`, then removes the
key. Inbound connections are routed only if still current after the session lookup, and
an accept error (for example, a failed socket replacement) backs off 100 ms. Failures are
logged at error level as `refusing inbound connections from <peer>`.
`bind_listener` moved into `BgpListener::bind`. TODO.md's "re-bind the listener for
dynamic MD5 peers" item is closed: keys can be added to a listening socket at any time;
the socket is now replaced after a runtime key change for a different reason (the
barrier above).

**Behaviour change.** On a host that enforces TCP MD5, a peer with `md5_password` must now
sign its inbound connections too; a peer that dials in without the key times out. On a
host that cannot enforce it, the peer's inbound connections are closed unless
`tcp_md5_enforcement = "best-effort"`.

**Proof.** Fake-port unit tests for install-before-listen, per-family keys, add / rotate /
remove, socket replacement (the replacement's keys go on before `listen()`), stale
buffered and routed connections (the three review regressions), the unsettled counter,
and the refusal paths, each run on every platform. Mutating the listener to admit
everything, to settle without replacing the socket, to skip the buffered or routed
re-check, or to miscount, or the daemon to skip the key on `AddPeer`, fails them. `ironbgp-session/tests/listener_md5_loopback.rs` and
ironbgpd's `daemon::listener_md5_tests` open real loopback connections and observe the
client's handshake and whether the connection reaches the session, for static, added,
rotated and removed keys. They fail rather than skip under `CI` on Linux, and on hosts
without TCP MD5 they check the fail-closed path live instead. Three CI-only e2e tests in
`ironbgp-e2e/tests/auth.rs` have GoBGP dial ironbgpd while ironbgpd's own dial
goes to a dead port, so only the listener can bring the session up: matching key
establishes; unsigned (the #66 bug: it used to establish) and wrong key never do.

Also corrected TESTING.md's second "Platform behaviour" table, left over from before #58,
which said `ENOPROTOOPT` was treated as success.

## 2026-11-23 (issue #59: the FIB snapshot recovers from netlink loss)

`ironbgp-sys`'s `KernelFib` ignored `NLMSG_OVERRUN` (how `netlink-proto` reports
`ENOBUFS`), treated the end of its notification stream as success, ran its netlink
connection as a detached task, and accepted any dump whose reply stream ended, including
one cut short by a closed connection. netlink(7) is explicit that the kernel drops
notifications when the receive buffer is full and that "It is up to the application to
detect when this happens [...] and resynchronize"; nothing did, so one dropped
notification left the next-hop oracle answering from stale state for good. Confirmed on
a live kernel: after a 1000-route burst while the reader was blocked, the old snapshot
never learned the dropped routes.

A supervisor (`fib/supervisor.rs`, behind a `RouteSource` / `RouteFeed` port) now
detects overruns, connection loss, dumps that end without `NLMSG_DONE` or fail, and
dumps that may have missed routes (`NLM_F_DUMP_INTR`, or a notification for the same
family during that family's dump: the kernel's route dumpers never set
`NLM_F_DUMP_INTR`, and `fib6_dump_table` can skip an unchanged route after a tree
change). It marks the snapshot `Degraded`, waits with bounded exponential backoff while
still applying notifications, redumps both families, and swaps the result in with one
move under the write lock; it reconnects the same way. Notifications are read while a
dump runs and each dump has a deadline (`DumpTimeout`), because `netlink_dump` can stop
a dump with `-ENOBUFS` and resume it only after another message is read; abandoning a
running dump replaces the socket, since a new dump on it would get `EBUSY`. The dump and
its deadline are polled ahead of the notification channel and the supervisor yields
cooperatively, so sustained route churn cannot starve them. New public API: `SnapshotHealth`,
`DegradedCause`, `FibStatus`, `ResyncBackoff`, `DumpTimeout`, `KernelFib::builder`
(backoff, dump deadline, `SO_RCVBUF`), `KernelFib::status`, `KernelOracle::health` / `status`. Lookups while
degraded answer from the last snapshot (stale but flagged). `KernelFib::spawn` now
returns only if the first netlink socket cannot be opened; `ironbgpd` logs that, the
status present when its logger starts, every health transition, and reminders during a
long outage. Proof: 26 supervisor tests against a scripted fake kernel that
models the congestion bit, a proptest model check (Ready always means the snapshot equals
the kernel table; convergence once faults stop), Linux adapter tests, and a live-kernel
test that forces `ENOBUFS` and checks agreement with a fresh dump.

## 2026-11-23 (issue #58: TCP MD5 never reports an unenforced key as enabled)

`ironbgp-sys::apply_tcp_md5sig` returned `Ok(())` when the kernel rejected
`TCP_MD5SIG` with `ENOPROTOOPT`/`EOPNOTSUPP` and on every non-Linux build, so callers
could not tell an enforced key from no key at all, and the warning its docs promised was
never logged. It also accepted an empty password, which Linux reads as "delete this
peer's key" (`tcp_v4_parse_md5_keys`: zero `tcpm_keylen` → `tcp_md5_do_del`).
Reproduced on macOS and in a Linux container whose kernel lacks `CONFIG_TCP_MD5SIG`:
both an empty key and an unenforceable key returned `Ok(())`. The gRPC client and CLI had
the same hole one layer up: `Some("")` was sent as proto3's unset string, adding the peer
without MD5.

**Breaking API changes.**

- `ironbgp-sys`: `apply_tcp_md5sig` is replaced by
  `install_tcp_md5_key(BorrowedFd, IpAddr, &TcpMd5Key) -> Result<(), TcpMd5Error>` and a
  separately named `remove_tcp_md5_key`. `TcpMd5Key` (1–80 bytes, `Debug`-redacted) makes
  empty and over-length keys unrepresentable. `TcpMd5Error::Unsupported(TcpMd5Unsupported)`
  (`Kernel { errno }`, `Platform`, `Ipv6Peer`) is distinct from `TcpMd5Error::Os`. The
  `TcpMd5Port` trait / `KernelTcpMd5` adapter let callers test their policy with a fake.
- `ironbgp-session`: `SessionConfig::md5_password: Option<String>` is now
  `tcp_md5: Option<TcpMd5Auth>` (key + `Md5Enforcement`). New module
  `transport::tcp_md5` holds the policy: `protect_socket` returns
  `Md5Protection::{Enforced, Unenforced(reason)}`, and under `Md5Enforcement::Required`
  (the default) an unenforceable key fails the connect before the SYN is sent
  (RFC 5925 §8). The `apply_tcp_md5sig` re-export is gone.
- `ironbgpd`: `md5_password` is validated when the config or sidecar is parsed
  (empty or over 80 bytes is an error; gRPC `AddPeer` returns `INVALID_ARGUMENT` for
  over 80 bytes). New `[daemon] tcp_md5_enforcement = "required" | "best-effort"`
  (default `"required"`): `"best-effort"` is the explicit development opt-in, logged at
  startup and on every unauthenticated connection attempt. An unparseable dynamic-peer
  sidecar is now logged instead of being silently ignored.
- `ironbgp-client` rejects `AddPeerParams { md5_password: Some("") }` with
  `INVALID_ARGUMENT` before sending; `ironbgp peer add --md5-password ""` is a CLI
  error.

**Behaviour change.** A peer with `md5_password` on a host that cannot enforce it (Docker
Desktop, macOS, IPv6 peer) no longer connects unless `tcp_md5_enforcement =
"best-effort"`. Both e2e MD5 tests are now CI-only.

**Proof.** Key, errno-classification and platform unit tests; session policy tests with a
fake port, including "no SYN reaches the peer when a required key is unenforceable";
daemon wiring tests for static and dynamic peers; config, gRPC, client and CLI rejection
tests; and `ironbgp-sys/tests/tcp_md5_loopback.rs`, which opens real loopback
connections to show that matching keys connect while unsigned, wrong-key and
unexpectedly signed SYNs are dropped, that re-installing rotates the key, and that
removal stops enforcement. Those live tests fail rather than skip when `CI` is set.

**Review fixes (PR #124).** `toml::de::Error`'s `Display` quotes the offending source
line, so sidecar and startup config errors could print an `md5_password`; they now go
through `config::describe_toml_error` (message + line number only), and `Md5Password`'s
deserializer never echoes a non-string value. The dynamic-peer sidecar is parsed entry by
entry: an entry that fails validation (an empty or over-80-byte password accepted by older
versions) is logged, skipped, and written back unchanged, instead of turning the whole
file into an empty list that the next `AddPeer` would overwrite; a file that cannot be
read or parsed at all is never overwritten. A session that refuses to connect because a
required key cannot be enforced now logs the peer and reason at `error` level (the
session loop only reports `TcpFailed`), proven through a spawned session.

Not in scope: inbound listener keys (#66), exact UAPI struct layout (#60), IPv6 MD5.

## 2026-11-23 (issue #57: negative kernel routes decide reachability)

`ironbgp-sys`'s FIB snapshot ignored every non-unicast route for reachability, so with a unicast
default route and a more-specific `blackhole`, `unreachable`, `prohibit` or `throw`
route the oracle fell back to the default and reported the destination reachable, and
BGP could pick a next hop the kernel deliberately cannot forward to. Confirmed on a live
kernel: beneath a blackhole the old snapshot said reachable while `RTM_GETROUTE` (what
`ip route get` sends) failed with `EINVAL`.

Linux selects the route first and only then looks at its type: `fib_table_lookup`
returns the selected alias's `fib_props` error without backtracking to a shorter prefix,
and `fib6_table_lookup` backtracks only when a node yields no route. The snapshot now
tracks the four negative types (non-BGP; `KernelRouteV4` / `KernelRouteV6::route_kind`
gives the typed `RouteKind`; the type is part of the IPv4 alias identity, not the IPv6
one, as in the kernel), and resolves lookups to a typed `FibLookup` (`Forward`, `Reject`, `Throw`,
`NoRoute`). Only `Forward` counts as reachable or yields an IGP metric. A `throw` is
reported as no route in the mirrored table, since policy rules are not modelled. New
public API: `FibSnapshot::lookup_v4` / `lookup_v6`, `FibLookup`, `RouteKind`,
`RejectKind`, `RoutePreference`; `route_to_v4` / `route_to_v6` now return only
forwarding routes.

Review follow-up (Codex on PR #123, both reproduced on a live kernel): IPv6 selection
ranks routes of one metric by router preference (`RTA_PREF`, `rt6_score_route`) before
list order, so a high-preference unicast route is not hidden by an earlier blackhole;
and `is_v6_reachable` applies its link-local fallback only when no route covers the
address, so a negative route over link-local space is honoured. Built on #122's
full-table mirror: negative routes were already mirrored there, as untracked hashes;
they are now tracked, and a tracked entry keeps its typed `RouteKind`. Proof:
domain and property tests (the reference model now includes route types), netlink
adapter tests, and live-kernel tests that compare every verdict with the kernel's own
lookup.

## 2026-11-23 (PR #122 review round 3: unreported IPv6 siblings inherit the protocol)

Round 2 counted every IPv6 ECMP sibling whose protocol the kernel did not report as an
IGP path. Review showed that this lets an **all-BGP** ECMP set supply IGP reachability
after a restart: live events reported both BGP routes and gave no path, but a fresh
dump gave `Some(10)`. So restarting changed next-hop eligibility with no FIB change.

The kernel's dump of a BGP-first static+BGP set is byte-for-byte the same as an all-BGP
set (now checked by a live test), so no decoder can be right for both. The policy is now
explicit: an unreported sibling takes the described sibling's protocol, marked with the
new `KernelRouteV6::protocol_inferred` flag (`protocol` is a plain `u8` again), and a
message reporting the real protocol replaces the inference. This is exact for every
single-protocol set. Only mixed-protocol sets learned from a dump can be misclassified,
documented in the crate README with both directions. Live tests: all-BGP set live vs.
after a dump (fails on the previous commit), and the byte-identity check.

## 2026-11-23 (PR #122 review round 2: IPv6 ECMP siblings are dumped once)

The round-1 fix assumed every IPv6 ECMP sibling gets its own dump message, and kept
non-leading legs unused until one arrived. That was wrong: `fib6_dump_node` dumps a
sibling set once, as one `RTA_MULTIPATH` message, then jumps past the siblings ("no need
to dump the sibling routes again"). An ordinary all-static ECMP set therefore lost its
second path: after deleting the first route the prefix read as unreachable although the
kernel still had the second. With BGP added first, the static sibling was missed straight
after the dump. Both were reproduced on a live kernel.

`KernelRouteV6::protocol` is now `Option<u8>`. `None` means no message has described the
route (a sibling seen only as a leg), and such a route counts as a path. (Superseded by
round 3 above: that also admitted all-BGP sets.)
Two new live-kernel tests (all-static set, BGP-first mixed set) fail on the previous
commit and pass now; the adapter test that simulated per-sibling dump messages now uses
the single aggregate message the kernel actually sends.

## 2026-11-23 (PR #122 review: untracked routes in a slot or ECMP set)

Review found two cases where routes the snapshot does not use for reachability still
mattered, both reproduced on a live kernel. (1) An IPv6 ECMP set mixing a static and a
BGP route: `rt6_fill_node` reports the set under one route's protocol, so the BGP leg
was recorded as static, its delete was then ignored, and the prefix stayed reachable
after both routes were gone. (2) A BGP alias prepended ahead of a static alias: an
`NLM_F_REPLACE` of the BGP alias removed the static alias from the snapshot, because the
mirror did not know the BGP alias was first.

The snapshot now mirrors every route in the tracked table and applies the tracking rule
(unicast, not BGP) at lookup time. Untracked routes are stored as an identity hash, so
the cost is about 86 MB per million kernel BGP routes; inserts and deletes are now
hashed. An IPv6 multipath message's first leg is described by its header; other legs
not yet seen take the header's protocol only for a create/replace (same request). (The
handling of the remaining legs was corrected in round 2 above.) Mutations report a change exactly when the
tracked routes change. Proof: property tests against a kernel slot-list model including
untracked routes and replaces, adapter tests, and two new live-kernel tests that fail on
the previous commit.

## 2026-11-23 (issue #56: FIB snapshot keeps every route for a prefix)

`ironbgp-sys`'s `FibSnapshot` identified kernel routes by prefix alone. Adding a
metric-100 route after a metric-10 route for the same prefix overwrote the snapshot
entry with metric 100; deleting either route removed the prefix even though the other
was still in the kernel; and a dump that listed both could select metric 100. Confirmed
on a live kernel in a network namespace: after `add metric 10`, `add metric 100`, the
old snapshot reported 100, and after deleting the 100 route it reported the prefix as
unreachable.

The snapshot now mirrors routes under the identity Linux uses (`fib_table_insert` /
`fib6_add_rt2node`): table, prefix, IPv4 TOS or IPv6 source prefix, priority, and next
hop, with IPv6 ECMP siblings stored separately. `RTM_DELROUTE` removes exactly the named
route; `NLM_F_REPLACE` notifications displace the replaced route; lookups take the
longest prefix and then the lowest priority. New validated types: `Ipv4Prefix`,
`Ipv6Prefix`, `TableId`, `KernelRouteV4`, `KernelRouteV6`. The public `FibEntry4` /
`FibEntry6` types are removed (nothing outside the crate used them). Proof: domain unit
and property tests against an independent reference model, netlink adapter tests, and
live-kernel tests run in a network namespace in CI.

---

## 2026-08-05 (PR #52 code review, round 3: the round-2 fix's own doc comment overclaimed)

Round-2 review response (below) replaced `restart_time_zero_peer_blocks_release_until_its_own_eor_arrives`'s
fixed mock-EOR sleep with a real control-socket signal, and its doc
comment claimed this made the test's sequencing "fully deterministic."
Re-review found that claim too strong: ironbgpd's own
`Selection_Deferral_Timer` is a second, independent clock anchored at
daemon *process* startup (`daemon/deferral.rs::new`), running the entire
time the harness spends starting three containers and performing two
sequential `wait_for_established` calls plus `wait_for_route`. At the
previous `DEFERRAL_SECS = 30`, sufficiently slow harness startup could
still let the daemon's own timer force-release before the test's negative
check ever ran — a real, if narrower, residual gap the round-2 fix's own
comment didn't account for.

Since the EOR release is now test-controlled, the happy path's runtime no
longer depends on `DEFERRAL_SECS` at all — raising it costs nothing.
Raised to 120s (comfortably exceeding any realistic harness-startup time)
and corrected the doc comment to state precisely what's now deterministic
(the mock's own EOR release) versus what still has a margin, however
generous (the daemon's independent timer not auto-firing first). Full
`selection_deferral` suite (3/3) reconfirmed passing, with the fixed test
still completing in ~7s regardless of the higher ceiling.

## 2026-08-05 (PR #52 code review, round 2: a distinct synchronization bug survived the round-1 fix)

Round-1 review response (below) raised `DEFERRAL_SECS` from 8 to 20 in both
Selection Deferral e2e tests to give more margin against harness-startup
wall-clock overhead. Re-review found this did not close the gap for
`restart_time_zero_peer_blocks_release_until_its_own_eor_arrives`: that
test's race is against `mock_bgp_gr_peer.rs`'s own fixed 3-second
`EOR_DELAY` (started the instant the mock announces its route, right
after *its own* session establishes), not against
`SelectionDeferral`'s `DEFERRAL_SECS` timer (which starts at daemon
*process* startup). The harness starts the mock source's session first,
then separately waits for a second (observer) session to establish before
the test's negative assertion runs — if that second session takes longer
than 3 seconds to come up (a real possibility under load), the mock's EOR
had already fired before the test ever checked for its absence. Raising
`DEFERRAL_SECS` doesn't touch this because it's a different clock
entirely.

Fixed properly per the reviewer's suggested approach (real synchronization
point, not a longer wall-clock guess): `mock_bgp_gr_peer.rs`'s
`restart-time-zero-delayed-eor` scenario now blocks on an explicit release
signal (`tokio::sync::Notify`, fed by a small control-port listener on
`EOR_RELEASE_CONTROL_PORT` = 1790) instead of a fixed sleep. The test calls
`SelectionDeferralHarness::release_delayed_eor()` — added to
`ironbgp-e2e/src/lib.rs` — only after its own negative ("not yet
released") check has already run, so the mock is deterministically
guaranteed to still be blocked at that point; there is no wall-clock
window to lose a race against at all.

First implementation of `release_delayed_eor()` connected directly from
the test process to the container's docker-network IP via
`tokio::net::TcpStream::connect` — this failed with a connection timeout
on Docker Desktop for macOS, since the host has no route to a container's
internal bridge-network IP there (containers run inside a VM). Fixed by
going through `docker exec <container> nc -z 127.0.0.1 1790` instead,
matching every other cross-container signal already in this file (e.g.
`external_withdraw`'s `docker exec gobgp ...` pattern) — this is a
platform constraint of Docker Desktop specifically, not something bare-Linux
Docker hosts (including this project's own CI runners) would necessarily
hit, but the `docker exec` approach works identically on both.

Real-teeth verified: temporarily made `recompute_selection_deferral`
source its `restart_time > 0`-only peer set (`gr_capable_peers`) instead
of the full GR-advertised set (`gr_advertised_peers`) — reproducing the
exact PR #50 P1 regression this test guards against — confirmed the test
failed with the route reaching the observer immediately, reverted (clean
no-op diff) and reconfirmed passing. Full targeted regression check
(`selection_deferral`, `unknown_transitive_attribute`, `as4path_confed`,
`fault_injection`, `confederation` — 32 tests) green.

## 2026-08-05 (PR #52 code review: fix Docs CI + 3 test-quality gaps)

External code review of PR #52 (the round-2 e2e coverage gaps below) found
a broken Docs CI job plus three real coverage/robustness issues in that
same PR's new tests. All four addressed before merge.

### [ironbgp-e2e] Docs CI failure: broken intra-doc links from a `bin` target to the lib crate

`mock_bgp_fault_peer.rs` (a `[[bin]]` target in the `ironbgp-e2e`
package) had three doc comments referencing `[`FaultInjectionHarness::*`]`
— a type defined in the package's own `lib.rs`. Rustdoc's intra-doc-link
resolution operates per compilation unit; a bin target doesn't
automatically have the sibling lib crate's items in scope for link
resolution unless explicitly `use`d, so `cargo doc --workspace --no-deps`
(the CI `Docs` job, `-D warnings`) failed with three `unresolved link`
errors. Fixed by rendering the three references as plain inline code
(no link brackets) instead of intra-doc links — matches Codex's suggested
resolution; no other doc comments in the `ironbgp-e2e` bin targets had
the same issue.

### [ironbgp-e2e] Unknown-transitive-attribute test's "Partial bit clear on the wire" claim was never actually true

`mock_bgp_attr_peer.rs`'s `source` role built its UPDATE through
`ironbgp_session`'s typed `BgpMessage`/`PathAttribute` encoder, which
unconditionally ORs the Partial bit into any Optional+Transitive
`PathAttribute::Unknown` on encode (RFC 4271 §5's forwarding rule, applied
indiscriminately by that shared encoder regardless of whether the caller
is originating or relaying). That means `source`'s own wire bytes already
had Partial=1 before ironbgpd ever received them — the test proved
storage/relay/value-preservation and that the *observer* sees Partial set,
but never proved ironbgpd itself performs the clear-to-set transition,
since the source could not produce a genuinely Partial-clear instance
through that encoder in the first place.

Fixed by hand-rolling `source`'s raw UPDATE frame bytes directly (mirroring
`mock_bgp_fault_peer.rs`'s `attribute_flags_conflict_frame()` pattern —
reclaim the raw `TcpStream` via `Framed::into_inner()`, write a
purpose-built byte sequence), so the unknown-transitive attribute's
Partial bit is genuinely clear on the wire the source sends. The
observer's decode-side assertions are unchanged.

### [ironbgp-e2e] AS4_PATH confederation-stripping test overclaimed genuine two-byte wire interop

The `two-byte-observer` role name and doc comments in
`mock_bgp_as4path_peer.rs`/`as4path_confed.rs` implied the test proved
interop with a real two-octet-per-ASN peer. Review found ironbgpd's
AS_PATH encoder (`encode_as_path_segments`) always writes 4 bytes per ASN
regardless of capability negotiation — encode-side capability downgrade
is implemented for AGGREGATOR only (a separate, already-tracked open gap;
see `TODO.md`'s "No e2e test for AS_TRANS wire encoding against a real
2-byte-only peer" item). The observer's own `BgpCodec` is likewise never
switched into a genuine 2-byte decode mode, so it parses the (still
4-byte-wide) wire bytes correctly by construction, not because real 2-byte
interop was exercised.

Rather than implementing full encode-side AS_PATH downgrade (a
substantial, separately-scoped production feature), corrected the doc
comments in both files plus this file's own RFC.md entries to state
precisely what the test proves: the *logical* AS_TRANS-substitution/
AS4_PATH-split decision is triggered correctly by capability
non-negotiation, and the confed-segment inclusion/exclusion split between
AS_PATH and AS4_PATH is correct. Real two-byte-only wire interop remains
an explicitly open gap.

### [ironbgp-e2e] Selection Deferral e2e tests had a wall-clock race against real harness startup overhead

Both Selection Deferral e2e tests' "route not yet released to the
observer" snapshot assertion runs after 3-4 containers have started,
passed healthchecks, and 2-3 BGP sessions have reached Established — but
the Selection_Deferral_Timer's deadline is `daemon_start + DEFERRAL_SECS`
(`daemon_start` captured at ironbgpd *process* startup, not at session
Established; see `daemon/deferral.rs::new`). At the original
`DEFERRAL_SECS = 8`, a slow/loaded CI runner could exhaust that margin
before the snapshot check runs, turning it into a real (not spurious)
intermittent failure. The tests passed in PR #52's actual CI run, but the
synchronization was not deterministic.

Mitigated by raising both tests' `DEFERRAL_SECS` to 20 for more headroom
against realistic harness-startup overhead — this reduces the probability
of the race but does not eliminate it structurally; a fully deterministic
fix would need an explicit synchronization point (e.g. a gRPC-exposed
deferral-pending status) instead of inferring "still pending" from a
timed snapshot. Filed as an explicit open item in `TODO.md` rather than
implemented here, given the scope of adding a new gRPC surface.

## 2026-08-05 (round 2: additional e2e coverage gaps, Codex follow-up review)

### [ironbgp-e2e] PR #48's "exact NOTIFICATION" claim had no Docker-level proof, only a single-process real-TCP test

The lowest-priority of the round-2 follow-ups per Codex's own ranking
("its marginal value is lower than the three gaps above"), but still real
coverage this project lacked: `ironbgp-session`'s own RFC 4271 §6.3
"Unrecognized Well-known Attribute" coverage
(`test_raw_unrecognized_well_known_attribute_sends_real_notification_bytes`)
proves the real wire codec on both ends, but as a raw-loopback-TCP test
within a single process — it has no separate mock-peer container and no
unaffected control peer running alongside it.

Added an `unrecognized-well-known-attribute` scenario to
`mock_bgp_fault_peer.rs` (real OPEN/KEEPALIVE handshake, then an UPDATE
carrying the mandatory well-known attributes plus one
`PathAttribute::Unknown` with the Optional bit clear) and
`unrecognized_well_known_attribute_resets_session`
(`ironbgp-e2e/tests/fault_injection.rs`), which asserts, via the fault
peer's `SCENARIO_OUTCOME:` log line, both the exact `NotificationError`
variant and the exact Data field bytes (type, length, value) — plus that
`FaultInjectionHarness`'s paired GoBGP control peer stays Established
throughout.

Real-teeth verified: temporarily disabled the `flags & FLAG_OPTIONAL == 0`
check in `ironbgp-session`'s `update.rs` decoder, confirmed the test
failed (NOTIFICATION never arrived, `wait_for_docker_log` timed out after
15s), reverted (clean no-op diff) and reconfirmed passing. Full
`fault_injection` suite (20/20) regression-clean.

### [ironbgp-e2e] Selection Deferral wait-set must cover the full configured peer set, not just one peer's EOR

A follow-up Codex review of the PR #50 gap closure (below) pointed out that
the single-source `SelectionDeferralHarness` cannot distinguish "the
wait-set correctly waits on every configured GR peer" from "the wait-set
incorrectly releases as soon as any one peer sends EOR" — both produce
identical observable behavior with only one GR peer configured. The
underlying `daemon/deferral.rs::recompute` algorithm already iterates the
full configured peer set correctly (a first design draft that only checked
established peers was caught during planning review — see that module's
doc comment), but nothing had proven this at the real-session level.

Added an `eor-immediately` scenario to `mock_bgp_gr_peer.rs` (sends its EOR
the instant the handshake completes, no route announced) and a
`TwoSourceSelectionDeferralHarness` (`ironbgp-e2e/src/lib.rs`) running
two independent GR-capable mock peers plus a plain GoBGP observer. New test
`fast_eor_from_one_source_does_not_release_wait_set_for_the_other`
(`ironbgp-e2e/tests/selection_deferral.rs`): one source sends its EOR
immediately, the other (`withhold-eor`) never does; asserts the observer
does not receive the route right after the fast EOR, and only receives it
once the Selection_Deferral_Timer itself expires.

Real-teeth verified: temporarily patched `SelectionDeferral::recompute` so
that any single peer's EOR release the whole wait-set (ignoring the rest of
the configured peer set), confirmed the new test failed with the exact
diagnostic (route present at the observer immediately after the fast EOR,
well before the timer deadline), reverted (`git diff --stat` confirmed a
clean no-op diff) and reran green.

### [ironbgp-e2e] PR #49 unrecognized-transitive-attribute relay had no full-pipeline e2e coverage

Codex's review of PR #49 found the existing coverage for RFC 4271 §5's
unrecognized-transitive-attribute handling — accept, store, and re-forward
with the Partial bit set — was decode-level and daemon-storage-level only.
Nothing proved the complete decode → daemon storage → RIB →
outbound-reconstruction → encode pipeline through a real relay, and a GoBGP
CLI's rendered RIB text can't assert an exact re-encoded flags octet anyway.

Added a new mock binary, `mock_bgp_attr_peer.rs`, playing either a `source`
role (injects an unrecognized Optional+Transitive attribute with the
Partial bit deliberately clear, plus an unrecognized Optional-only
non-transitive attribute as a negative control) or an `observer` role
(decodes ironbgpd's re-advertised UPDATE with the real wire codec and
logs a `SCENARIO_OUTCOME:` line). New `UnknownTransitiveAttrHarness`
(`ironbgp-e2e/src/lib.rs`) and test
`unknown_transitive_attribute_relayed_with_partial_bit_set`
(`ironbgp-e2e/tests/unknown_transitive_attribute.rs`) assert the
transitive attribute survives with its value unchanged and the Partial bit
now set, while the non-transitive one never reaches the observer.

Real-teeth verified in two independent places: (1) temporarily disabled
`ironbgp-session`'s Partial-bit-setting logic on re-encode — confirmed
the test failed with `partial_bit_set=false`; (2) temporarily widened
`ironbgpd`'s attribute-storage guard to also store non-transitive
unknown attributes — confirmed the test failed with
`nontransitive_present=true`. Both reverted (clean no-op diffs) and
reconfirmed passing.

### [ironbgp-e2e] RFC 5065 §5 condition 2 (confed-member peer, wrong-first-segment AS_PATH) had no e2e coverage

The RFC 5065 confederation-member support PR added e2e coverage for §5
condition 1 (an ordinary `External` peer sending a confederation segment),
but condition 2 — a peer ironbgpd is actually configured to treat as a
fellow confederation Member-AS, whose AS_PATH doesn't lead with
`AS_CONFED_SEQUENCE` — had none.

Added two `mock_bgp_fault_peer.rs` scenarios
(`rfc5065-confed-member-wrong-first-segment-with-nlri`/`-no-nlri`, mirroring
condition 1's pair) and `FaultInjectionHarness::new_confed_member`, which
configures ironbgpd with a `confederation_id` and marks the fault peer
`confederation_member = true` so it's genuinely classified as
`PeerType::ConfedMember`. Also added `write_gobgp_config_confed_control`:
once `confederation_id` is set, ironbgpd presents that value — not its
private Member-AS number — toward peers it classifies as `External` (RFC
5065 §4.1(c)), so the plain control peer's GoBGP config needs a matching
`peer-as` or it rejects ironbgpd's OPEN with Bad Peer AS. Diagnosed via
a temporary `RUST_LOG=debug` container env var before finding the real
cause (not an ironbgpd bug — a test-harness config mismatch).

Real-teeth verified: disabled the `malformed_from_confed_member` check in
`daemon/route.rs`, confirmed both new tests failed for the right reason,
reverted (clean no-op diff) and reconfirmed passing. Full `fault_injection`
suite (18/18) regression-clean.

### [ironbgp-e2e] RFC 5065 §5 no-NLRI session-reset tests only asserted "left Established"

Codex noted `rfc5065_confed_segment_no_nlri_resets_session` and its
condition-2 sibling (above) only checked that the session left
`Established`, which would also false-pass on an unrelated disconnect
(e.g. a hold-timer race) — not proof ironbgpd actually sent the
`MalformedAsPath` NOTIFICATION RFC 7606 §5.2 requires.

Both `mock_bgp_fault_peer.rs` no-NLRI scenarios now log a
`SCENARIO_OUTCOME:` line naming the exact NOTIFICATION subcode received;
both tests now require `malformed_as_path_notification_received`
specifically via `wait_for_docker_log`, matching the precedent set by
`role_differing_duplicates_are_rejected`.

Real-teeth verified: temporarily swapped the session-reset NOTIFICATION in
`daemon/route.rs` to a different subcode (`MissingWellKnownAttribute`),
confirmed both tests failed waiting for the expected log line, reverted
(clean no-op diff) and reconfirmed passing.

### [ironbgp-e2e] RFC 6793 §4 / RFC 5065 §5.3 AS4_PATH confederation-stripping had no wire-level proof

`ironbgpd/src/outbound.rs`'s `as4.strip_confed_segments()` call (RFC 6793
§§3, 4.2.2: confed segments "MUST NOT be included" in AS4_PATH) had unit
coverage only. Nothing proved the real wire codec on both ends produces the
expected shape: a confed segment surviving the downgraded wire AS_PATH
toward a fellow `ConfedMember` peer (RFC 5065 §5.3 — the opposite of the
`External` case) while AS4_PATH excludes it entirely.

Added `mock_bgp_as4path_peer.rs` (a `confed-source` role advertising
`FourByteAsn` that sends an UPDATE with AS_PATH = `[AS_CONFED_SEQUENCE,
4-byte ASN]`; a `two-byte-observer` role that deliberately omits
`FourByteAsn` so ironbgpd downgrades that specific session, then decodes
the real wire bytes it receives) and `As4PathConfedHarness` — both mock
peers configured as fellow confederation Member-AS peers on ironbgpd's
side. New test
`as4_path_excludes_confed_segment_while_wire_as_path_keeps_it`
(`ironbgp-e2e/tests/as4path_confed.rs`).

Real-teeth verified: temporarily removed the `strip_confed_segments()`
call, confirmed the test failed with `as4_path_excludes_confed_segments=false`,
reverted (clean no-op diff) and reconfirmed passing. Also caught and fixed
an overly-strict assertion of my own during development: ironbgpd's
`prepend_confed()` extends the existing leading `AS_CONFED_SEQUENCE` with
its own Member-AS number rather than appending a new segment, so the
source's own AS is not necessarily the *first* ASN in that segment — only
still present within it.

**Scope correction (PR #52 code review):** the write-up above and the
`two-byte-observer` role name overclaimed genuine two-octet-per-ASN wire
interop. Review found that ironbgpd's AS_PATH encoder
(`encode_as_path_segments`) always writes 4 bytes per ASN regardless of
capability negotiation — encode-side capability downgrade is implemented
for AGGREGATOR only, a separate, still-open gap (see `TODO.md`'s "No e2e
test for AS_TRANS wire encoding against a real 2-byte-only peer" item).
The observer's own `BgpCodec` is also never switched into a genuine 2-byte
decode mode, so it parses the (still 4-byte-wide) wire bytes correctly by
construction. What the test validly proves: ironbgpd's *logical*
decision to substitute AS_TRANS and split AS4_PATH out is triggered
correctly by the peer not negotiating `FourByteAsn`, and the confed-segment
inclusion/exclusion split between AS_PATH and AS4_PATH is correct. Real
two-byte-only wire interop remains open. Doc comments in
`mock_bgp_as4path_peer.rs`, `as4path_confed.rs`, and this file's `RFC.md`
table row were corrected to state this scope precisely.

### [ironbgp-e2e] Confederation-identifier loop detection had no e2e coverage

`daemon/route.rs`'s `has_loop` check — extending RFC 4271 §9.1.2 loop
detection to also match the confederation identifier, not just `local_as`
(RFC 5065 §4) — was unit-tested only.

Added a `confederation-id-loop` scenario to `mock_bgp_fault_peer.rs` (a
plain `External` peer sends a well-formed UPDATE whose AS_PATH contains the
confederation identifier) and `FaultInjectionHarness::new_with_confederation_id`
(confederation_id set on the daemon, fault peer stays `External` — the
check applies to AS_PATH content regardless of peer type). New test
`confederation_id_in_as_path_is_treated_as_loop_and_dropped` asserts the
route never reaches ironbgpd's own Loc-RIB while the session stays
Established throughout.

Real-teeth verified: disabled the confederation-ID half of `has_loop`,
confirmed the test failed with the route present in Loc-RIB (AS_PATH
visibly containing the confederation identifier), reverted (clean no-op
diff) and reconfirmed passing. Full `fault_injection` suite (19/19)
regression-clean.

### [ironbgp-e2e] Confederation withdrawal propagation had no e2e coverage

The existing `ConfederationHarness` tests verify announcements and AS_PATH
transforms crossing both confederation boundaries, but never withdrawal
propagation — a route stuck in a peer's RIB after its source withdrew it
would be a stale/leaked route, exactly the failure mode withdrawal
propagation exists to prevent.

Added `ConfederationHarness::external_withdraw()` and a new
`wait_for_frr_rib_withdrawn` helper (mirroring `wait_for_frr_rib_entry`'s
polling shape). New test
`withdrawal_from_external_peer_propagates_to_confed_member`: the genuinely
external GoBGP peer withdraws its route after it has already reached FRR
(the fellow Member-AS) via ironbgpd; asserts the route disappears from
FRR's own RIB.

Real-teeth verified: temporarily changed `propagate_prefix`'s
`loc_rib.best() == None` branch (the code path that fires when a
withdrawal empties Loc-RIB for a prefix) to swallow the withdrawal into
`NoChange` instead of generating a real `Withdraw` decision, confirmed the
test failed (timed out waiting for FRR to drop the route), reverted (clean
no-op diff) and reconfirmed passing. Full `confederation` suite (4/4)
regression-clean.

### [ironbgp-e2e] Confederation-specific attribute exceptions (LOCAL_PREF/NEXT_HOP/MED/NO_EXPORT_SUBCONFED) had no e2e coverage

The `ConfederationHarness` suite proved AS_PATH transforms and withdrawal
propagation but never exercised the four attribute-handling exceptions
RFC 5065 §5.1/§5.2 and RFC 1997 carve out specifically for a
`ConfedMember` peer (as opposed to plain `External`): LOCAL_PREF is
accepted rather than ignored, NEXT_HOP is left unchanged by default,
MED is not stripped, and `NO_EXPORT_SUBCONFED` (unlike plain `NO_EXPORT`)
still blocks advertisement.

Extended `route_from_external_relayed_to_confed_member_prepends_confed_sequence`
with a NEXT_HOP assertion, and added `local_pref_survives_relay_from_confed_member`,
`med_is_preserved_when_relayed_to_confed_member`, and
`no_export_subconfed_suppresses_advertisement_to_confed_member`
(`ironbgp-e2e/tests/confederation.rs`), backed by two new
`ConfederationHarness` methods (`external_announce_with_med`,
`external_announce_no_export_subconfed`) and two new well-known-prefix
constants in `ironbgp-e2e/src/lib.rs`.

Real-teeth verified independently for all four: LOCAL_PREF by narrowing
`daemon/route.rs`'s accept guard back to `Internal`-only; NEXT_HOP by
removing the `next_hop_self` gate on `prepare_outbound`'s `ConfedMember`
branch; MED by widening `outbound.rs`'s `strip_med` to include
`ConfedMember`; `NO_EXPORT_SUBCONFED` by narrowing
`is_export_suppressed`'s check back to `External`-only. Each confirmed to
fail for the stated reason, then reverted to a clean (`git diff --stat`-
empty) diff and reconfirmed green. The MED assertion needed a second
iteration: a first-draft `route.contains("50")` false-positived against
the broken code because the external peer's own AS number (65099)
contains "50" as a substring — fixed by matching the literal `"metric 50"`
FRR renders for the real attribute, then re-verified RED/GREEN against the
corrected assertion. Full `confederation` suite (7/7) regression-clean.

## 2026-08-05 (e2e/integration test gaps identified by Codex review of PR #48 and PR #50)

### [ironbgp-session] PR #48 (docs-only) — one test's "real NOTIFICATION bytes on the wire" claim was inaccurate

Review of PR #48 found that `test_unrecognized_well_known_attribute_sends_correct_notification_and_terminates`
uses `MockTransport` and injects a pre-decoded `MalformedUpdate` directly —
it proves the FSM picks the right NOTIFICATION given that input, but never
exercises the actual byte-level decoder that classifies a raw attribute as
"unrecognized well-known" in the first place, nor the NOTIFICATION's own
wire encoding.

Added `test_raw_unrecognized_well_known_attribute_sends_real_notification_bytes`
to `ironbgp-session/tests/transport.rs`: a hand-rolled raw UPDATE frame
(Optional bit clear, Transitive bit set, unrecognized type code — RFC 4271
§4.3) goes in over a real loopback TCP socket, decoded by the real
`BgpCodec`, and the NOTIFICATION that comes back out is itself decoded by
the real codec on the peer's side. Mirrors the existing
`raw_update_with_attr`/`accept_and_handshake` pattern already used by the
AGGREGATOR decoding tests in that file.

Real-teeth verified: temporarily disabled the RFC 4271 §6.3
unrecognized-well-known-attribute check, confirmed the new test failed (the
attribute silently fell through as `Unknown`, no NOTIFICATION sent),
restored and reran green. Full transport integration suite (19 tests)
passes.

### [ironbgp-e2e] PR #50 — RFC 4724 §4.1 Selection_Deferral_Timer had no real end-to-end coverage

Review of PR #50 found that its four "integration" tests all operate
directly on `DaemonState`, bypassing TOML config parsing, real OPEN
capability negotiation, receiving an actual wire-encoded EOR, the
`tokio::select!` timer branch in `daemon/mod.rs`, and delivery of the
catch-up dump over a real BGP session. The existing Docker e2e suite passed
throughout PR #50 but never configured `selection_deferral_time` at all, so
it supplied regression coverage without ever exercising the new feature.

Added a new mock binary, `mock_bgp_gr_peer.rs` (+ `mock-bgp-gr-peer` Docker
stage, Justfile target, and CI step, mirroring `mock_bgp_fault_peer`'s
established pattern), with two scenarios: `withhold-eor` (advertises GR
with a nonzero `restart_time`, announces a route, then never sends EOR) and
`restart-time-zero-delayed-eor` (advertises GR with `restart_time == 0` —
RFC 4724 §3's EOR-only mode — announces the same route, then sends EOR
after a fixed delay). `SelectionDeferralHarness` (ironbgpd + this mock
as the GR-capable "source" + a plain GoBGP "observer") and
`ironbgp-e2e/tests/selection_deferral.rs`'s two tests validate the full
path Codex asked for:

- `route_withheld_from_observer_until_deferral_timer_expires`: the route
  reaches ironbgpd's own Loc-RIB immediately (deferral is scoped to
  outbound advertisement only) but is withheld from the observer until the
  Selection_Deferral_Timer force-releases and flushes it.
- `restart_time_zero_peer_blocks_release_until_its_own_eor_arrives`: a
  `restart_time == 0` peer still blocks the wait-set until its own real EOR
  arrives (not exempted just because it claims no forwarding-state
  preservation) — release happens well before a deliberately much longer
  deferral deadline, distinguishing the wait-set-satisfied path from the
  timer-expiry path. This is exactly PR #50's own P1 fix (EOR-only GR peers
  must stay in the deferral wait-set), now proven over a real session.

Real-teeth verified both: reverted PR #50's P1 fix
(`gr_advertised_peers` insertion gated on `peer_gr_time.is_some()` instead
of unconditionally on `peer_gr_advertised`), confirmed
`restart_time_zero_peer_blocks_release_until_its_own_eor_arrives` failed
(route reached the observer within ~1-2s, before the mock's 3s EOR delay);
separately forced `SelectionDeferral::new` to always construct disabled,
confirmed `route_withheld_from_observer_until_deferral_timer_expires`
failed (route reached the observer immediately); restored both and reran
green.

---

## 2026-08-05 (RFC 5065: 4 blocking fixes from external code review of PR #51)

### [ironbgpd, ironbgp-session] External code review found four real gaps in the RFC 5065 Member-AS work below — all four confirmed against directly-fetched RFC text and fixed

An external review of PR #51 (RFC 5065 full Member-AS support, entry
below) identified four blocking issues. Each was independently re-verified
against directly-fetched RFC text (not from memory, not taking the review's
word for it) before fixing:

1. **External OPENs still advertised the private Member-AS Number, not the
   Confederation Identifier.** RFC 5065 §4: "A member of a BGP
   confederation MUST use its AS Confederation Identifier in all
   transactions with peers that are not members of its confederation...
   this number is used in OPEN messages... MUST use its Member-AS Number
   in all transactions with peers that are members of the same
   confederation." The original work applied this only to AS_PATH
   generation, missing the session's own `my_as` field and `FourByteAsn`
   capability. Added `FsmConfig.public_as`/`SessionConfig.public_as`
   (`ironbgp-session`) and `effective_session_as` (`ironbgpd`),
   threaded through every session-spawn site (static startup, dynamic
   `AddPeer`) and the reconnect capability-refresh path.

2. **RFC 5065 §5's two malformed-AS_PATH conditions were session-reset;
   RFC 7606 §3(e) actually reclassifies them as treat-as-withdraw.** The
   original reasoning — RFC 5065 is absent from RFC 7606's formal
   "Updates: 1997, 4271, 4360, 4456, 4760, 5543, 5701, 6368" list, so its
   citation of RFC 4271 §6.3 stays literal — was wrong. RFC 7606 §3 states
   "This specification amends Section 6.3 of [RFC4271]," and §3(e): MUST
   use treat-as-withdraw "for the cases that specify a session reset and
   involve any of the attributes ORIGIN, AS_PATH, NEXT_HOP,
   MULTI_EXIT_DISC, or LOCAL_PREF." RFC 5065 §5 delegates to "the
   procedures of [BGP-4], Section 6.3" by reference rather than hard-coding
   session-reset itself, and both conditions specify a session reset
   involving AS_PATH — so RFC 7606's amendment to the referenced procedure
   text applies regardless of RFC 5065's absence from the formal
   "Updates:" list, which names documents RFC 7606 edits directly, not
   every document that cites §6.3. This ends up matching BIRD's actual
   practice after all — just derived from RFC text rather than trusted
   from BIRD's behavior or the Updates-list heuristic alone. The one
   preserved exception is RFC 7606 §3(j)/§5.2 (session reset when NLRI
   wasn't parseable), handled by gating the RFC 5065 §5 checks on
   `notification.is_none()` so an already-decided §5.2 reset wins.

3. **An empty AS_PATH from a `ConfedMember` peer was wrongly exempted.**
   The original condition-2 check required `!as_path.is_empty()` before
   flagging a missing leading `AS_CONFED_SEQUENCE`. RFC 5065 §5's actual
   wording has no such exemption ("does not have AS_CONFED_SEQUENCE as the
   first segment" — an empty path has no first segment at all), and §4.1(b)
   requires even an originated route sent to a neighboring Member-AS to
   carry a ConfedSequence. Removed the exemption; folded into the same
   condition-2 check as a natural consequence of `.first()` returning
   `None` for an empty path.

4. **AS4_PATH could carry AS_CONFED_SEQUENCE/AS_CONFED_SET segments.**
   RFC 6793 §§3, 4.2.2: these segment types "are declared invalid for the
   AS4_PATH attribute and MUST NOT be included." `route_to_attributes`/
   `route_v6_to_attributes` built AS4_PATH from the full original
   (pre-downgrade) path, which — once RFC 5065 relaying could legitimately
   leave confed segments in a route sent to a `ConfedMember` peer — could
   propagate those segments into AS4_PATH when the same route was later
   downgraded for a two-byte-only peer. Fixed by applying the existing
   `AsPath::strip_confed_segments()` to the AS4_PATH value specifically,
   leaving the (downgraded) wire AS_PATH untouched.

Real-teeth verified: fix #1's `make_open` change (reverted, confirmed
`test_sent_open_uses_public_as_not_local_as` failed with `left: 65001,
right: 64512`, restored); fix #4's AS4_PATH strip (reverted, confirmed
`as4_path_excludes_confed_segments_for_two_byte_peer` failed with the
confed ASN present in AS4_PATH, restored). Fixes #2/#3 rewrote the
existing test suite's expectations from session-reset to treat-as-withdraw
(the tests' own prior assertions were the thing proven wrong, not new
code) plus one new explicit empty-AS_PATH regression test.

See `ironbgp-session/RFC.md` and `ironbgpd/RFC.md`'s RFC 5065
sections for the full corrected requirement tables.

### [ironbgpd] Follow-up review pass: RFC 5065 §5 treat-as-withdraw was a silent no-op on UPDATEs with no reachable NLRI

A second review pass on the fixes above found one remaining gap in the
treat-as-withdraw fix (finding #2): when an UPDATE carrying a malformed
AS_PATH (RFC 5065 §5) has no announced NLRI at all — no traditional NLRI,
no MP_REACH_NLRI — draining the (empty) announced-NLRI list into
withdrawals does nothing, and no NOTIFICATION was sent either, so the
malformed condition was silently ignored. RFC 7606 §5.2: "if an UPDATE
message is encountered that does contain path attributes other than
MP_UNREACH_NLRI and doesn't encode any reachable NLRI... if any path
attribute errors are encountered in such an UPDATE message and if any
encountered error specifies an error-handling approach other than
'attribute discard', then the 'session reset' approach MUST be used."
Treat-as-withdraw is "other than attribute discard," so this exact case
requires session reset, not a silent no-op.

Fixed by branching the RFC 5065 §5 checks on the already-existing
`has_reachable_nlri_on_wire` variable: treat-as-withdraw when there's
reachable NLRI to drain, `MalformedAsPath` NOTIFICATION/session-reset
otherwise. Real-teeth verified (forced the old `if true` no-op branch,
confirmed all three new regression tests failed with `got None`, restored
and reran green). Added regression tests for both RFC 5065 §5 conditions
with no reachable NLRI, including the empty-`ConfedMember`-path case.

Full workspace re-verified after this fix: `cargo build --workspace`,
`cargo clippy -p ironbgpd --all-targets -- -D warnings`, `cargo fmt
--all -- --check`, `cargo nextest run --workspace --exclude
ironbgp-e2e` — 1967/1967 passing.

### [ironbgp-e2e] Real end-to-end coverage for RFC 5065: a 3-node confederation interop harness and two new fault-injection scenarios

Everything above (both the original RFC 5065 Member-AS work and the
review-driven fixes) was verified at the unit level only — hand-built
`UpdateMessage`/`Route` structs and `handle_update` calls, never a real
wire codec exchanging bytes with a real BGP implementation. Requested
explicitly after PR #51 merged (user-prioritized: real confederation
interop first, then the two RFC 5065 §5 error-handling scenarios fitted
into the existing fault-injection harness).

**`ConfederationHarness`** (`ironbgp-e2e/src/lib.rs`) stands up
ironbgpd as a real confederation Member-AS (local_as 65001,
confederation_id 64512) against two real peers: FRR configured as a
fellow Member-AS via FRR's own `bgp confederation identifier`/`bgp
confederation peers` directives (FRR is confederation-aware — a plain
eBGP speaker would originate routes with an ordinary AS_SEQUENCE, not
the AS_CONFED_SEQUENCE RFC 5065 §5 requires from a fellow Member-AS
peer), and a genuinely external GoBGP peer whose config expects the
confederation identifier in ironbgpd's OPEN rather than the private
Member-AS — itself part of the interop proof, since a `public_as`
regression would make that specific session fail to establish (Bad Peer
AS) while the FRR session still came up fine.
`ironbgp-e2e/tests/confederation.rs`'s three tests confirm both
sessions establish with the correct visible AS, a route originated by
FRR crosses to the external peer with confederation segments fully
stripped (checked against real `gobgp global rib` output — AS_PATH
shows only `64512`, no trace of either private Member-AS number), and a
route originated by the external peer crosses to FRR with a prepended
confederation segment (checked against real FRR `vtysh show bgp`
output: `(65001) 65099`, with FRR's own `confed-external` status
marker).

**Two new `mock_bgp_fault_peer` scenarios**
(`rfc5065-confed-segment-with-nlri`, `rfc5065-confed-segment-no-nlri`)
exercise RFC 5065 §5's two malformed-AS_PATH conditions over a real BGP
session with the real wire codec on both ends, mirroring the file's
existing `missing-origin`/`duplicate-mp-reach` scenario shapes — both
fully expressible via `AsPath`/`AsPathSegment` with no raw-byte
hand-rolling needed, unlike the invalid-ORIGIN-byte scenarios elsewhere
in the file.

Real-teeth verified end to end: temporarily disabled
`strip_confed_segments()` in `ironbgp-rib`'s `prepare_outbound`,
rebuilt the ironbgpd Docker image, confirmed the route-crossing test
failed (the malformed export never even reached the external GoBGP
peer — GoBGP itself refuses to accept it), restored and reran green;
the two fault-injection scenarios were verified the same way against
`daemon/route.rs`'s RFC 5065 §5 check (temporarily forced to its old
no-op branch). Full `ironbgp-e2e` suite (129 tests, all harnesses)
passes with no regressions from the `lib.rs` additions.

---

## 2026-08-04 (RFC 5065: full BGP Confederation Member-AS support)

### [ironbgp-types, ironbgp-rib, ironbgp-session, ironbgpd, ironbgp-client] Originate/relay as a confederation Member-AS, not just pass-through interop

Prior to this work, RFC 5065 support was pass-through/interop only —
correctly stripping confederation segments from routes relayed from
someone else's confederation, but with zero representation for
*originating or relaying as an actual confederation Member-AS*: `PeerType`
had only `Internal`/`External`/`Local`, and there was no confederation
config schema at all. Flagged as "significant, architectural, not a quick
fix" by `RFC_AUDIT.md`'s 2026-07-16 audit-the-audit finding and filed as
its own initiative (`TODO.md` task #128) rather than folded into the
smaller RFC 4271/9234/1997 fixes shipped earlier this session.

Grounded in three research passes, not memory: RFC 5065's full text (§4.1
AS_PATH modification rules, §5 error handling, §5.1-§5.3 NEXT_HOP/MED/
LOCAL_PREF/best-path exceptions); RFC 1997's exact `NO_EXPORT` vs.
`NO_EXPORT_SUBCONFED` wording; and RFC 7606's own scope statement ("This
document updates error handling for RFCs 1997, 4271, 4360, 4456, 4760,
5543, 5701, and 6368") — RFC 5065 is absent from that list, so its two new
malformed-AS_PATH conditions (§5) are implemented as session-reset, not
treat-as-withdraw, a deliberate departure from BIRD's more lenient
practice matching the precedent this session already established for RFC
4271 §6.3 (see the entry below).

**New:** `PeerType::ConfedMember`, `AsPath::prepend_confed()`,
`DaemonConfig.confederation_id`/`PeerConfig.confederation_member` config
schema, `FsmConfig.confederation_member` (the authoritative classifier for
live Established sessions), `config_peer_type`/`effective_confederation_member`
(the pre-Established/post-disconnect classifier), an explicit best-path
rank function (`ConfedMember` ties with `Internal`, which `PeerType`'s
derived `Ord` cannot express), the `public_as` outbound parameter
(`confederation_id.unwrap_or(local_as)`), a strip-then-prepend ordering
fix in `prepare_outbound`/`prepare_outbound_v6`, the RFC 1997
`NO_EXPORT`/`NO_EXPORT_SUBCONFED` split, LOCAL_PREF-accept widening,
confederation-ID-aware loop detection, and two new RFC 5065 §5
malformed-AS_PATH session-reset checks.

**Critical finding caught during planning:** `PeerType` is classified in
two independent places workspace-wide — `ironbgpd`'s `config_peer_type`
(authoritative only for the pre-Established/post-disconnect windows) and
`ironbgp-session`'s FSM (`Fsm::build_session_info`, authoritative for
every live Established session). A design extending only
`config_peer_type` would have shipped a daemon that silently
misclassifies every live confederation-member session as plain
`External` — caught by a dedicated Plan-subagent review pass before any
code was written, independently re-verified by reading `fsm/mod.rs`
directly, the same defensive pattern that caught the RFC 4724 §4.1
EOR-only-peer wait-set bug earlier this session.

**Second finding:** the existing (unmodified) `prepare_outbound`/
`propagate_prefix` pipeline prepended before stripping confederation
segments, producing two separate `Sequence` segments instead of one
canonically-merged one for a route that already carries confed segments —
fixed by reordering to strip-then-prepend inside `prepare_outbound`'s
`External` branch.

Real-teeth verified throughout: the FSM classification fix, the
confederation-ID loop-detection extension, and both RFC 5065 §5
malformed-AS_PATH checks were each reverted, confirmed to fail for the
right reason, then restored and reran green against the full test suite
(ironbgp-session: 343 tests; ironbgpd: 726 tests).

See `ironbgp-types/RFC.md`, `ironbgp-rib/RFC.md`,
`ironbgp-session/RFC.md`, and `ironbgpd/RFC.md`'s RFC 5065 sections
for the full requirement-by-requirement writeup, and `TODO.md` item #128
for the closure note.

---

## 2026-08-04 (RFC 4724 §4.1 Restarting-Speaker Selection_Deferral_Timer)

### [ironbgpd] No deferral of our own outbound route advertisement after a daemon restart

RFC 4724 §4.1: a Restarting Speaker "MUST defer route selection for an
address family" until it either receives End-of-RIB from all GR-capable
peers (excluding restarting ones) or a configurable
`Selection_Deferral_Timer` expires. No such mechanism existed anywhere in
the codebase — `handle_update`/propagation ran immediately per-UPDATE with
no notion that this daemon's own restart might still be settling, so a
route could be advertised to one peer moments before a slower peer's
routes arrived and changed the best-path outcome. This project's existing
GR work covered the *Receiving Speaker* role (holding a peer's stale
routes during *their* restart) well; the *Restarting Speaker* role
(deferring *our own* decisions after *our* restart) had no code path.

Researched BIRD's actual source (`nest/proto.c`'s doc comment, not
trained-in memory of "how BIRD generally works") before scoping: BIRD
implements this by deferring **export only** — Loc-RIB/route selection
itself stays immediate; only outbound advertisement to peers is held back
while tables refill. Adopted the same scope here, over the RFC's more
literal "defer route selection" text, per explicit direction to match
BIRD's real-world practice. New `selection_deferral_time` config field
(`[daemon]`, seconds, `0` disables) applies on **every** startup when
nonzero — deliberately not gated behind the pre-existing `restarting` flag
(which only controls the R-bit), since incomplete peer state on startup is
a risk regardless of whether the restart was planned.

New `SelectionDeferral` struct (`ironbgpd/src/daemon/deferral.rs`)
tracks a one-way per-family (v4/v6) latch. `recompute()` implements the
wait-set: a family blocks release for every peer in the **full configured
peer set** that is either not yet established, or established-and-GR-capable-
and-not-itself-restarting-and-hasn't-sent-EOR. Using the full configured
set rather than just currently-established peers was a deliberate
correction — a design-review pass caught that an established-only
wait-set would let one fast peer's EOR falsely satisfy the wait-set before
a slower peer even attempted its TCP connection, defeating the feature in
the ordinary multi-peer-restart case. `force_release()` implements the
Selection_Deferral_Timer expiry path (b), overriding an unsatisfied
wait-set unconditionally.

`propagate_prefix`/`propagate_prefix_v6` (`outbound.rs`) gained a
`deferred: bool` parameter: when `true`, returns `NoChange` immediately
without touching `loc_rib`/`adj_rib_out`/`export_policy` at all, so
nothing needs reconciling once the gate genuinely opens — an earlier
design draft considered filtering announcements out downstream in
`flush_updates` instead, but that would have left AdjRibOut believing a
route was sent when it wasn't. `on_established`'s initial full-table dump
is now independently gated per family (skipped entirely, no EOR sent,
while deferred); `recompute_selection_deferral` — triggered on EOR
receipt, peer establishment, and permanent peer removal — runs a gate-open
catch-up (full dump + EOR) across every currently-established peer once a
family transitions to released. A new event-loop `tokio::select!` arm
fires the Selection_Deferral_Timer itself, calling a dedicated
`force_release_selection_deferral()` that drives the catch-up directly off
`force_release`'s own return value — calling plain `force_release()`
followed by `recompute_selection_deferral()` was tried first and found (by
its own new test going red) to silently skip the catch-up entirely, since
`force_release` already flips both released flags before `recompute()`
runs, leaving nothing for it to see as "newly transitioned."

13 new `daemon::deferral::tests` (wait-set membership rules including the
corrected full-configured-peer-set semantics, one-way latch, force-release
override), 4 new `outbound::propagate_tests` (deferred suppresses
Announce/Withdraw for both v4 and v6, AdjRibOut left completely
untouched), 4 new `daemon::selection_deferral_tests` (gate blocks
propagation until EOR then catches up; an unestablished configured peer
keeps the gate closed even after other peers EOR; forced release
overrides an unsatisfied wait-set and still catches up; `0` is a true
no-op regression guard). Real-teeth verified: reverted the
configured-peer-set wait-set fix back to established-only and confirmed
the corresponding test failed with the expected diagnostic; reverted the
`propagate_prefix` deferred early-return and confirmed the corresponding
test failed; both restored and reconfirmed passing. The
`force_release`/`recompute_selection_deferral` ordering bug was caught the
same way, just not injected deliberately — the first version of the test
suite found it on its own. Full workspace build/test (713 passing in
`ironbgpd`), `cargo fmt`, and `cargo clippy -D warnings` clean.

### [ironbgpd] Follow-up: EOR-only (`restart_time = 0`) GR peers were wrongly excluded from the deferral wait-set

A Codex review on the PR carrying the above feature caught a real
RFC-compliance bug before merge: RFC 4724 §3 explicitly recommends
advertising the GracefulRestart capability with `restart_time == 0` and no
`<AFI, SAFI>` families specifically to signal "I don't preserve forwarding
state, but I will still generate End-of-RIB" — and §4.1's Restarting-Speaker
wait-set excludes only peers that "do not advertise the graceful restart
capability" at all, not peers advertising it with `restart_time == 0`.
`extract_gr_capability()` collapsed the zero-time case to the same `None`
result used for "no capability sent at all," so the deferral wait-set (which
was consulting `gr_capable_peers`, itself correctly `restart_time > 0`-gated
for its actual purpose — stale-route retention) treated an EOR-only peer as
non-GR and released the gate before that peer's EOR arrived, defeating the
feature for the project's own documented default configuration
(`graceful_restart_time = 0`).

Fetched RFC 4724 §3/§4.1 again directly to confirm the exact wording before
fixing. Added `RibSnapshot::gr_advertised_peers: HashSet<IpAddr>` as a signal
distinct from `gr_capable_peers`: populated whenever a GracefulRestart
capability was present at all, regardless of `restart_time`.
`extract_gr_capability()` now returns a separate `advertised: bool` alongside
`restart_time: Option<u16>` (still `None` for the zero case, preserving the
existing stale-route-retention semantics `gr_capable_peers` needs), and
extracts the R-bit unconditionally whenever a capability is present — the
previous version only extracted it inside the `restart_time > 0` branch, so
an EOR-only peer's own Restart State bit was silently discarded and
`gr_peer_restarting` was never set for it either. `deferral.rs`'s
`family_blocks`/`recompute` now consult `gr_advertised_peers` instead of
`gr_capable_peers`.

New test `eor_only_gr_peer_keeps_gate_closed_until_its_eor`
(`daemon::selection_deferral_tests`) establishes a peer advertising GR with
`restart_time = 0` and confirms the gate stays closed until that peer's own
EOR arrives. Real-teeth verified: reintroduced the `restart_time > 0`
collapse in `extract_gr_capability()`, confirmed the new test failed with
exactly the diagnostic the review predicted, then restored and reconfirmed
passing. Full `ironbgpd` test suite (717 passing), `cargo fmt`, and
`cargo clippy -D warnings` clean.

---

## 2026-08-04 (RFC 4271 §6.3: revert treat-as-withdraw back to session-reset)

### [ironbgp-session] Restored RFC-4271-literal session-reset for unrecognized well-known attribute

A code review (Codex) on the branch carrying yesterday's treat-as-withdraw
revision (below) flagged it as a compliance regression before it merged.
On reflection, correctly so: RFC 4271 §6.3's requirement here is an
unamended MUST, not an area the RFC leaves ambiguous — confirmed again
that RFC 7606's §3 revisions are an explicit, exhaustive (a)-(j) list that
never touches this subcode. "A specific other implementation (BIRD) does
X" is a fine tie-breaker when the RFC text itself is genuinely silent or
underspecified (as with RFC 4724 §4.1's Restarting-Speaker deferral
scope), but it isn't a valid basis for deviating from unambiguous RFC
text just because the RFC's chosen behavior (full session reset) is
stricter than what's convenient.

Restored `AttributeErrorPolicy::SessionReset { error, data }` and the
exact decode/transport-layer behavior from the original 2026-07-31 fix by
checking out that commit's version of `ironbgp-session/src/message/update.rs`
and `ironbgp-session/src/transport/mod.rs`, rather than reimplementing
from scratch — guarantees an exact match rather than a close
approximation. All three original tests are back:
`test_unrecognized_well_known_attribute_is_session_reset`,
`test_unrecognized_well_known_attribute_extended_length_data_field`, and
`test_unrecognized_well_known_attribute_sends_correct_notification_and_terminates`.

Real-teeth re-verified: reintroduced yesterday's treat-as-withdraw policy,
confirmed the two decode-level tests failed for the right reason, restored
and reconfirmed passing. Full `ironbgp-session` test suite (341 unit +
18 integration + 2 doctests) green.

## 2026-08-03 (RFC 4271 §6.3 policy revision: session-reset → treat-as-withdraw)

### [ironbgp-session] Unrecognized well-known attribute now treat-as-withdraw, matching real-world practice instead of the literal RFC 4271 text

The 2026-07-31 fix for this clause implemented RFC 4271 §6.3 literally:
an unrecognized attribute with the Optional bit clear triggers
NOTIFICATION(UPDATE Error, Unrecognized Well-known Attribute) and a full
session reset, since RFC 7606's §3 revisions are an explicit, exhaustive
(a)-(j) list that never mentions this subcode. Asked what a real-world
implementation actually does here rather than relying on the literal
text alone: checked BIRD's source directly
(`proto/bgp/attrs.c`'s `bgp_decode_attrs`). For exactly this case, BIRD
uses its `WITHDRAW` path (`s->err_withdraw = 1`, session stays up), not
`REJECT` (session reset) — extending RFC 7606's "minimize blast radius"
philosophy to a clause it doesn't explicitly cover, rather than the
stricter literal-RFC-4271 reading. This project now follows the same
practice: an ordinary peer sending one unrecognized attribute (version
skew, a vendor extension) shouldn't tear down the whole session over it.

Changed the policy from `SessionReset` to `TreatAsWithdraw` in
`decode_path_attributes`. This let `AttributeErrorPolicy::SessionReset`
revert to a unit variant (only the pre-existing duplicated
MP_REACH_NLRI/MP_UNREACH_NLRI case still uses it, RFC 7606 §3(g)),
`handle_malformed_update` revert to its simpler hardcoded-NOTIFICATION
form, and removed the now-obsolete Data-reconstruction logic entirely —
a net simplification on top of the policy change, not just a flip.
Renamed the decode-level test to
`test_unrecognized_well_known_attribute_is_treat_as_withdraw` (dropped
the now-irrelevant extended-length Data-field variant) and removed the
dedicated session-level NOTIFICATION test — the transport layer no
longer has any behavior specific to this clause, since it's fully
absorbed into the pre-existing generic treat-as-withdraw pathway
(already proven by `test_rfc7606_treat_as_withdraw_keeps_session_up_and_withdraws_nlri`).

Real-teeth verified: flipped the policy back to `SessionReset` and
confirmed the renamed decode-level test failed with the exact expected
diagnostic; restored and reconfirmed passing. Full workspace
build/test, `cargo fmt`, and `cargo clippy` clean.

---

## 2026-08-03 (RFC 4271 §5 unrecognized-transitive-attribute storage)

### [ironbgp-types, ironbgp-rib, ironbgpd] Unrecognized transitive optional attributes couldn't survive a relay through this router

RFC 4271 §5: "Paths with unrecognized transitive optional attributes
SHOULD be accepted [and] passed... to other BGP peers with the Partial
bit... set to 1. Unrecognized non-transitive optional attributes MUST be
quietly ignored and not passed along." `Route`/`RareAttrs`
(`ironbgp-rib`) had no field of any kind for an opaque/unrecognized
attribute, so any unrecognized attribute — transitive or not — was
unconditionally dropped the moment a route was accepted into the RIB.
This was a real transit-correctness concern: any future/foreign BGP path
attribute riding through this router as a transit AS would have been
silently stripped, not just an incomplete-coverage gap.

Checked what a real-world implementation does before scoping this: BIRD
(`proto/bgp/attrs.c`) already stores unknown attributes generically as
opaque bytes in its extended-attribute system and re-exports transitive
ones with the Partial bit set — confirming this really was "just" a
data-model gap, not a deeper architectural problem.

Added `ironbgp_types::UnknownAttribute { type_code: u8, value: Vec<u8> }`
rather than having `ironbgp-rib` depend on `ironbgp-session`'s
wire-level `PathAttribute` type directly — both crates already depend on
`ironbgp-types`, so this avoids a new dependency edge between
siblings. Only the type code and raw value bytes are stored: only the
Optional=1,Transitive=1 combination is ever stored (matching RFC 4271
§5's own text), and re-encoding always emits that flag combination
unconditionally — `ironbgp-session`'s own encoder then sets the
Partial bit for exactly that combination, correctly ignoring whatever
the incoming Partial bit was (forwarding an attribute we didn't
originate/verify always requires Partial=1).

`RareAttrs` gained `pub unknown: Vec<UnknownAttribute>` following the
existing lazy-allocate-on-first-write pattern used for
communities/cluster_list/etc.; `RouteBuilder` gained
`.unknown_attribute(attr)` mirroring `.community(c)`. On ingest,
`handle_update`'s attribute loop gained a match arm for
`PathAttribute::Unknown` guarded on both flag bits, wired into both the
IPv4 and IPv6 `RouteBuilder` construction sites. On egress,
`route_to_attributes`/`route_v6_to_attributes` forward stored unknown
attributes unconditionally regardless of peer type — matching how OTC
(RFC 9234 §3, also optional+transitive) is already handled, since RFC
4271 §5 doesn't gate transitive-attribute forwarding on peer type
either.

4 new tests across ingest, egress, and the new type itself. Real-teeth
verified: removed the new `handle_update` match arm and confirmed the
storage test failed with the exact expected diagnostic; separately
removed the new outbound calls and confirmed the egress test failed;
both reverts restored and reconfirmed passing. Full workspace
build/test, `cargo fmt`, and `cargo clippy` clean.

---

## 2026-08-03 (RFC 4271 §4.1 trailing-padding rejection)

### [ironbgp-session] OPEN and ROUTE_REFRESH silently accepted trailing padding within the declared header Length

RFC 4271 §4.1: "'padding' of extra data after the message is not allowed.
Therefore, the Length field MUST have the smallest value required, given
the rest of the message." `decode_with_limit`'s `Keepalive` arm already
checked `cur.remaining() != 0` after decode, but the `Open` and
`RouteRefresh` arms didn't — a message with extra bytes inside the
declared frame length (beyond what OPEN's capabilities or
ROUTE_REFRESH's fixed 4-byte body actually need) was silently accepted
with the padding discarded. Low severity (permissive, not corrupting),
found by the original systematic clause audit (`RFC_AUDIT.md`), the last
remaining gap in RFC 4271 §4.

Checked RFC 7606 and RFC 8654 directly for an amendment — neither
mentions padding, so RFC 4271's original text stands. Added the same
`cur.remaining() != 0` check to the `Open` and `RouteRefresh` match arms
in `decode_with_limit_and_caps`, mirroring the pre-existing `Keepalive`
check exactly. `Update` and `Notification` remain correctly unaffected —
both are required by the RFC itself to consume the rest of the message.

3 new tests: a minimal (no-capabilities) OPEN with one trailing byte, an
OPEN with a real capability plus one trailing byte (ruling out the check
being accidentally tied to the empty-capabilities case), and a
ROUTE_REFRESH with one trailing byte. Real-teeth verified: reverted each
of the two new checks in turn, confirmed the corresponding test(s) failed
with the exact expected diagnostic, then restored and reconfirmed
passing. Full workspace build/test, `cargo fmt`, and `cargo clippy`
clean.

This closes out every gap the original 2026-07-16 systematic clause
audit found in RFC 4271 §4 — the section is now fully ✅.

---

## 2026-07-31 (RFC 4271 §6.2/§6.3 unrecognized-parameter/attribute rejection)

### [ironbgp-session] Unrecognized OPEN optional parameter types and unrecognized well-known UPDATE attributes were silently accepted instead of rejected

Two shovel-ready gaps left over from the original systematic clause audit
(`RFC_AUDIT.md`, item #14 in TODO.md), both about a well-formed message
from a technically-valid peer that a strict reading of RFC 4271 requires
rejecting outright:

- **§6.2**: `decode_capabilities` silently skipped any OPEN Optional
  Parameter whose Parameter Type wasn't 2 (Capabilities) — a comment in
  the code said as much. §6.2: "If one of the Optional Parameters in the
  OPEN message is not recognized, then the Error Subcode MUST be set to
  Unsupported Optional Parameters." Fetched RFC 5492 directly to check
  whether it revises this (it doesn't — RFC 5492 §3 confirms this is
  still RFC 4271's own pre-existing mechanism, and only adds a separate,
  finer-grained subcode for an unsupported capability *inside* an
  already-recognized Capabilities parameter). Added
  `CodecError::UnsupportedOptionalParameter`, mapped in
  `header_error_notification` to NOTIFICATION(OPEN Error,
  `OpenMsgError::UnsupportedOptionalParameter`).
- **§6.3**: `decode_attr_value`'s fallback arm treated any unrecognized
  UPDATE attribute type code identically regardless of the Optional bit
  — accepted as `PathAttribute::Unknown` whether the sender claimed it
  optional or well-known. §6.3: "If any of the well-known mandatory
  attributes are not recognized, then the Error Subcode MUST be set to
  Unrecognized Well-known Attribute. The Data field MUST contain the
  unrecognized attribute (type, length, and value)." Fetched RFC 7606
  directly and confirmed its §3 revisions are an explicit, exhaustive
  (a)-(j) list that never mentions this subcode — it remains a full
  session reset, not treat-as-withdraw. `AttributeErrorPolicy::SessionReset`
  widened from a unit variant to `SessionReset { error: NotificationError,
  data: Vec<u8> }` so the pre-existing duplicated-MP_REACH_NLRI case and
  this new case share one code path in `handle_malformed_update` instead
  of the handler hardcoding one specific NOTIFICATION.

Both existing pre-fix tests told the same story this project's testing
discipline exists to catch: `test_unknown_opt_param_type_is_skipped`
asserted the RFC-violating silent-skip as correct behavior by name —
flipped to `test_unknown_opt_param_type_is_rejected`. 7 new tests added
across both clauses (codec-level: unrecognized parameter type, the
deprecated Authentication type-1 parameter, an unrecognized parameter
after valid capabilities; unrecognized well-known attribute in both
1-byte and extended-length encodings; session-level: the actual
NOTIFICATION reaching the wire for both clauses). Real-teeth verified at
every layer — codec-level checks, the NOTIFICATION-mapping function, and
`handle_malformed_update`'s notification-selection logic each reverted in
turn and confirmed to reproduce the exact pre-fix failure before being
restored.

---

## 2026-07-31 (RFC 7606 §7.7 AGGREGATOR capability-dependent length)

### [ironbgp-session] AGGREGATOR decode always expected 8 bytes, ignoring whether the 4-octet AS number capability was actually negotiated

RFC 7606 §7.7 requires AGGREGATOR's expected length to depend on whether
RFC 6793's 4-octet AS number capability was negotiated bilaterally with
the peer: 6 bytes (2-byte ASN) if not, 8 bytes (4-byte ASN) if so.
`decode_attr_value`'s `ATTR_AGGREGATOR` arm unconditionally required 8
bytes, with no capability awareness at all — a legitimate 6-byte
AGGREGATOR from a 2-byte-ASN-only peer was silently discarded as
malformed. Low-severity (completeness, not correctness — the *outcome*,
discard, happened to coincidentally match what RFC 7606 wants for a
genuinely malformed AGGREGATOR), deliberately deferred out of the earlier
attribute-flags/OTC cluster (PR 4) as "PR 4b" since it needed
capability-threading into the decoder, an architecture change. Fixed as
PR 4b (`fix/rfc7606-aggregator-capability-length`).

Threaded a `four_byte_asn: bool` through the exact chain scoped in the
original deferral: `decode_attr_value` → `decode_path_attributes` →
`UpdateMessage::decode` → a new `BgpMessage::decode_with_limit_and_caps`
(`pub(crate)`), while leaving the widely-used `BgpMessage::decode`/
`decode_with_limit` entry points unchanged (defaulting to `true`,
preserving ~18 existing call sites across `ironbgp-mrt`, benches, and
proptests with no session context). `BgpCodec` gained a
`four_byte_asn_negotiated` field and `set_four_byte_asn()` setter
mirroring the existing RFC 8654 `set_extended_message()` pattern; the
transport layer computes the bilateral negotiation
(`peer_capabilities.contains(FourByteAsn) && local
config.capabilities.contains(FourByteAsn)`) the same way it already does
for `ExtendedMessage`, and calls it from `SessionEstablished` alongside
the existing call.

3 new tests cover both directions of the capability check, plus the
actual completeness fix (a legitimate 6-byte AGGREGATOR from a 2-byte
peer now decodes successfully instead of being discarded). Real-teeth
verified: confirmed the relevant tests failed against the pre-fix
unconditional-8-byte code, confirmed all passed after the fix, then
reverted just the `ATTR_AGGREGATOR` decode arm and confirmed the
identical failures reappeared before restoring. Also fixed a related
issue the change itself exposed: `BgpCodec::new()`'s default needed to
be `true`, not `false`, to stay consistent with `encode_path_attributes`'s
own unconditional 8-byte AGGREGATOR encoding — otherwise generic
`BgpCodec` round-trip proptests (which don't simulate real capability
negotiation) failed.

A Codex review of GH PR #44 raised a non-blocking coverage suggestion (no
code issues found): the decoder-level tests above proved both length
modes in isolation but not that `SessionEstablished`'s negotiation
actually reaches `BgpCodec` in production. Added two real-TCP integration
tests to `tests/transport.rs` driving a genuine loopback session through
`spawn()` (not `MockTransport`, which bypasses the codec), writing
hand-crafted raw UPDATE bytes directly to the socket since the encoder
can't produce a 6-byte AGGREGATOR. Real-teeth verified: temporarily
removed just the `set_four_byte_asn` call from `SessionEstablished`,
confirmed the "not negotiated" integration test failed, then restored.

---

## 2026-07-30 (RFC 5492 Unsupported Capability NOTIFICATION Data field)

### [ironbgp-session] NOTIFICATION Data field for a rejected capability encoded only the code, not the full TLV

RFC 5492 §5 requires each capability in an Unsupported Capability
NOTIFICATION's Data field to be "encoded in the same way as it would be
encoded in the OPEN message" — the full `code(1) + length(1) + value`
TLV. `encode_unsupported_capabilities` (`ironbgp-session/src/fsm/mod.rs`)
instead built `[code, 0x00]` placeholder pairs, deliberately omitting the
value. Diagnostic-quality impact only — a peer could see *that* a
capability was rejected and its code, but not *which variant* (e.g. which
AFI/SAFI) caused it. Fixed as PR 11 of the RFC audit roadmap
(`fix/rfc5492-unsupported-capability-notification-data`, GH PR #43).

Made `encode_capability_value` (`message/open.rs`) `pub(crate)` and
re-exported it, then rewrote `encode_unsupported_capabilities` to build the
real TLV using that same encoder the OPEN message path already uses —
guaranteeing the two can't drift apart. Checked RFC 8810 (the only RFC
updating RFC 5492) for relevance — it only revises Capability Code IANA
registration ranges, unrelated to error handling.

Added a new test using `MultiProtocol(IPv6 unicast)` rather than the
existing test's `RouteRefresh`, since `RouteRefresh`'s capability value is
empty and can't distinguish the old placeholder encoding from the correct
one. Real-teeth verified: confirmed the new test failed against the
pre-fix code (`[1, 0]` vs expected `[1, 4, 0, 2, 0, 1]`), confirmed it
passed after the fix, then reverted just the encoder function and
confirmed the identical failure reappeared before restoring. Full
`cargo test -p ironbgp-session` (329 unit + 16 integration + 2
doctests) and clippy clean.

---

## 2026-07-30 (RFC 1997 well-known community enforcement)

### [ironbgp-rib, ironbgpd] NO_EXPORT/NO_ADVERTISE/NO_EXPORT_SUBCONFED were defined and decodable but never enforced in outbound propagation

`RFC_AUDIT.md`'s "audit-the-audit" pass (2026-07-16) had flagged this as
overclaiming: `Community::is_no_export()`/`is_no_advertise()`/
`is_no_export_subconfed()` existed and were correctly tested at the type
level, but grepping the entire outbound propagation path
(`propagate_prefix`/`propagate_prefix_v6` in `ironbgpd/src/outbound.rs`,
`prepare_outbound`/`AdjRibOut::insert` in `ironbgp-rib`) turned up no
call to any of them — a route tagged `NO_EXPORT` or `NO_ADVERTISE`
propagated exactly like an untagged route. Fixed as PR 10 of the RFC audit
roadmap (`fix/rfc1997-well-known-community-enforcement`, GH PR #42).

Added `ironbgp_rib::outbound::is_export_suppressed()`, gating both
`propagate_prefix` and `propagate_prefix_v6` immediately after the export
policy evaluates a route as `Accept` — a suppressed route is withdrawn or
left alone exactly like a rejecting policy would, reusing the existing
`Decision::Reject` branch rather than a parallel code path:

- `NO_ADVERTISE` ("MUST NOT be advertised to other BGP peers") blocks every
  peer, internal or external.
- `NO_EXPORT` and `NO_EXPORT_SUBCONFED` both block eBGP peers only. RFC
  1997 defines `NO_EXPORT`'s boundary as the confederation boundary,
  explicitly noting a stand-alone AS not in a confederation is its own
  confederation — since this project has no confederation-member
  `PeerType` (see TODO.md's RFC 5065 gap), that boundary collapses to the
  plain AS boundary, identical to `NO_EXPORT_SUBCONFED`, for today's
  deployment shape. Documented explicitly rather than left as an
  unexplained coincidence.

7 new regression tests (v4 + v6) cover each community's suppression
behavior for both peer types, plus a route already advertised being
withdrawn once it starts carrying `NO_ADVERTISE` reactively. Real-teeth
verified: confirmed all 7 failed against the pre-fix code with the exact
expected assertion messages, confirmed all pass after the fix, then
mechanically reverted just the suppression guard and confirmed the same 7
failures reappeared before restoring.

A Codex review of GH PR #42 flagged that RFC 1997 is itself updated by
RFC 8642 (Policy Behavior for Well-Known BGP Communities), which governs
how a "set"/"add"/"delete community" policy directive should treat
well-known communities — relevant here since `is_export_suppressed()` is
checked *after* export policy mutates the route. Fetched RFC 8642 directly:
its only normative content is that a vendor's "set" directive behavior
toward well-known communities (implementations diverge — some strip them,
some preserve specific ones) MUST be documented and MUST NOT change once a
community becomes newly well-known. Documented `SetCommunities::apply()`'s
existing behavior (replaces the entire list unconditionally, matching the
Junos/Huawei/Brocade model) in `ironbgp-policy/RFC.md`. Added 2 new
tests proving the suppression check's ordering is intentional, not an
implicit accident: a `NO_ADVERTISE` added by policy suppresses even when
absent from Loc-RIB, and a `NO_EXPORT` removed by policy lifts suppression
even when present in Loc-RIB. Real-teeth verified: both tests passed
immediately (the ordering was already correct); to confirm they have teeth,
temporarily switched the check to read pre-policy communities instead,
confirmed both failed with the expected messages, then restored.

A second Codex round on the same PR noted the ordering fix's coverage
exercised `AddCommunity`/`RemoveCommunity` but not `SetCommunities` —
the pre-existing `test_set_communities` only used ordinary values, so a
future well-known-preserving special case in `SetCommunities::apply()`
could pass every cited test while violating RFC 8642. Added
`test_set_communities_replaces_well_known_communities`
(`ironbgp-policy/src/action.rs`), starting with `NO_EXPORT`/
`NO_ADVERTISE` present and asserting `set` replaces them too. Real-teeth
verified: temporarily patched `SetCommunities::apply()` to preserve
well-known communities across `set`, confirmed the new test failed while
the ordinary one stayed green, then restored.

---

## 2026-07-20 (RFC 7606 §5.2 missing-NLRI session reset — 3-layer fix)

### [ironbgpd, ironbgp-session] An UPDATE with attributes but no reachable NLRI was silently accepted instead of resetting the session

A Codex review of already-merged PR #31 (the RFC 7606 §3(d) missing-mandatory-
attribute fix, below) found a gap: `handle_update`'s mandatory-attribute check
only ran when the message had at least one recognized announced NLRI. An
UPDATE carrying path attributes (e.g. AS_PATH but no ORIGIN) with no
traditional NLRI, no MP_REACH_NLRI, and no MP_UNREACH_NLRI bypassed the check
entirely and was silently accepted as a no-op — neither treated-as-withdraw
nor session-reset. RFC 7606 §5.2 ("Missing NLRI") is explicit that this
message shape can't be confidently treated-as-withdraw (there's no reliable
NLRI to withdraw), so an attribute error here — one that would otherwise
resolve via treat-as-withdraw per §3(d) — must instead reset the session.

Fixing this correctly took four rounds, each surfacing a deeper layer of the
same underlying gap (`fix/rfc7606-missing-nlri-session-reset`, PR #41):

1. **Daemon layer** (`ironbgpd/src/daemon/route.rs`): added the §5.2
   escalation — an UPDATE with no reachable NLRI but an attribute other than
   MP_UNREACH_NLRI, plus a missing ORIGIN/AS_PATH, now returns a
   `MissingWellKnownAttribute` NOTIFICATION and resets the session. The two
   legitimate NLRI-less encodings (a fully empty legacy End-of-RIB, an
   MP_UNREACH_NLRI-only End-of-RIB) remain unaffected.
2. **Transport layer** (`ironbgp-session/src/transport/mod.rs`): the same
   escalation was missing in `handle_malformed_update`, where a *decode-time*
   attribute error (e.g. a malformed NEXT_HOP, not merely an absent one) on an
   NLRI-less message was forwarded as an ordinary treat-as-withdraw before the
   daemon ever saw it. Added `is_nlri_less_with_attributes`, applied to the
   *original* pre-transform UPDATE, gating the same escalation.
3. **Stripped-attribute blindness**: that same predicate only inspected the
   already-cleaned attribute list — the decoder removes a malformed attribute
   before `MalformedUpdate` is built, so a message whose *only* attribute was
   a malformed NEXT_HOP had an empty attribute list, indistinguishable from a
   legitimate empty End-of-RIB. Fixed by also consulting the decoder's
   per-attribute error list for attributes that didn't survive.
4. **AFI/SAFI conflation** (daemon layer again): the "no reachable NLRI" check
   conflated "did this daemon install anything locally" with "does the wire
   message have reachable NLRI" — a valid MP_REACH_NLRI for an AFI/SAFI this
   daemon doesn't support (e.g. IPv4 multicast) was silently skipped and never
   counted, wrongly triggering a session reset for a message that plainly
   does encode reachable NLRI. Added a wire-level reachability check
   independent of local AFI/SAFI support.

Each round shipped with a regression test real-teeth verified against the
specific bypass it closed (reverted, confirmed the exact pre-fix symptom,
restored, confirmed passing) before commit. Full workspace suite, clippy
`-D warnings`, and fmt clean at every step; all 7 CI checks (including E2E
Docker and fuzz) green on the final commit.

## 2026-07-20 (RFC 4271 §6.8 collision-identity validation — 4-round fix)

### [ironbgp-session] Reversed-pair identity, OpenSent deferral, staging-context preservation, and operator-teardown eviction

Codex's review of already-merged PR #30 (the collision-resolution inversion
fix, below) surfaced that the fix's `ConnectionOrigin`-only tracking wasn't
sufficient proof of a genuine RFC 4271 §6.8 "reversed pair" — two connections
where one side dialed the other's listening port and vice versa. Closing this
took four rounds on `fix/rfc4271-collision-identity-validation` (PR #40):

1. **Reversed-pair identity check.** `TcpStream::local_addr()`/`peer_addr()`
   report "my end"/"their end" symmetrically regardless of which side dialed
   — not RFC 4271's packet-direction-based source/destination. Added
   `ConnectionIdentity { local, peer, origin }`, requiring same-local,
   same-peer, *and* opposite-origin — all three independently necessary (same
   endpoints alone also matches two inbound connections from the same peer;
   opposite origin alone also matches a multihomed speaker's unrelated
   connections). A first attempt at the endpoint comparison had the fields
   backwards ("crossed" instead of same-local/same-peer) — caught via manual
   derivation before it shipped.
2. **OpenSent premature adoption.** A candidate connection validating while
   the primary session is still `OpenSent` (its own peer identity not yet
   known) was being adopted immediately, guessing rather than deferring — RFC
   4271 §6.8 doesn't sanction examining an `OpenSent` connection without an
   out-of-band identity source, which this codebase doesn't have. Fixed by
   deferring the decision until the primary's own OPEN arrives (or it dies).
3. **Staging-context preservation.** The deferred-candidate mechanism
   re-derived "why was this candidate staged" from the primary's *current*
   state at resolution time — so a candidate staged as a §6.8 collision
   candidate could be reinterpreted as an RFC 4724 §4.2 GR reconnect if the
   primary reached `Established`+GR while the candidate was still pending,
   displacing a healthy primary. Fixed by recording the staging purpose
   (`CollisionPurpose::Collision` vs `GracefulRestart`) at staging time and
   gating every branch on that recorded purpose instead.
4. **Operator-teardown eviction.** `State::Idle` alone can't distinguish a
   genuine primary failure from a deliberate `ManualStop` or `NotificationToSend`
   teardown (RFC 9003 peer removal, etc.) — both land in `Idle` from
   `OpenConfirm`. A pending candidate could survive an operator-issued
   teardown and be silently adopted afterward, reopening a session the
   operator explicitly closed. Fixed by evicting any pending candidate
   outright the moment `run()` processes either input.

Every round shipped with real-teeth-verified regression tests (reverted,
confirmed the exact pre-fix symptom, restored, confirmed passing). Full
workspace suite, clippy, and fmt clean at every step; all 7 CI checks green
on the final commit.

## 2026-07-19 (RFC 6811 origin-ASN confederation-segment derivation)

### [ironbgp-types, ironbgp-policy, ironbgpd] `AsPath::origin_as()` now applies RFC 6811 §2's confederation-segment substitution rule, and fixes a ROV bypass for terminal `AS_SET` paths

`fix/rfc6811-origin-as-confederation-segments` (PR #39). RFC 6811 §2 defines a
specific three-way rule for the ASN used in Route Origin Validation lookups:
an AS_PATH ending in a plain `Sequence` segment uses its rightmost ASN; one
ending in `ConfedSequence`/`ConfedSet` (or an empty path) substitutes the
*local speaker's own AS number*; any other final segment type (a terminal
`AS_SET`) yields RFC 6811's distinguished "NONE" sentinel. `AsPath::origin_as()`
instead searched backward past confederation/Set segments for the nearest
earlier plain `Sequence` — a materially different ASN could end up checked
against the VRP database in a confederation deployment, flipping a
Valid/Invalid/NotFound verdict incorrectly. Fixed by matching directly on the
path's final segment instead of searching backward; `origin_as()` now takes
`local_as: Asn`, threaded through its one production caller
(`RoaValidityCondition`) from `ironbgpd`'s daemon state. Two tests that had
actively codified the old (wrong) backward-search behavior as correct were
rewritten with RFC-derived expectations, real-teeth verified against the
pre-fix code.

**Codex's review of the same PR found a second, more serious gap**: RFC
6811's "NONE" sentinel means "cannot be Matched by any VRP" — not "exempt
from validation." `RoaValidityCondition::matches` had been short-circuiting
to `false` (no match) whenever `origin_as()` returned `None`, which silently
let a *covered-but-unmatchable* route (AS_PATH ending in a plain `AS_SET`)
bypass a `reject Invalid` policy entirely, rather than correctly resolving to
`Invalid` per the RFC's own definition. Fixed by following RFC 6811 §2's own
pseudo-code, which represents "NONE" as ASN 0 — `matches` now feeds
`origin_as(local_as).map_or(0, Asn::as_u32)` into the existing covering-walk
in `RoaTable::validate`, which naturally produces `Invalid` (covered) or
`NotFound` (uncovered) instead of a silent non-match; `RoaTable::validate`
also gained an explicit `asn != 0` guard mirroring the RFC pseudo-code's own
check. Two new tests prove both the covered (`Invalid`) and uncovered
(`NotFound`) cases, real-teeth verified against the pre-fix short-circuit.

### [ironbgp-rpki] RTR Error Code 2 ("No Data Available") no longer torn down like the 8 genuinely fatal error codes — took four Codex-review rounds to get right

`fix/rfc8210-error-code-2-no-data-available` (PR #38). RFC 8210 §12 marks
Error Code 2 as the one *non-fatal* RTR error — a transient "cache still
rebuilding" signal that should keep the session alive and retry, not tear the
whole RTR connection down like the other 8 codes. The initial fix added a
dedicated retry-in-place arm, but three successive Codex review passes each
found a real remaining bug: (1) a code-2 response to a routine *Serial* Query
should force the *next* query to be a genuine Reset Query per §8.4 ("issue
periodic Reset Queries until it gets a new usable load"), not a repeat Serial
Query, since `sync_once` otherwise just recomputes and resends the same query
type it already had; (2) the fix for that then cleared the ROA table
*eagerly* on receiving Error Code 2, discarding the last known-good data for
the entire (potentially long) retry window — RFC 8210's own stale-data
philosophy explicitly prefers stale data to no data, so the clear was moved
to fire only once the forced Reset Query's `CacheResponse` actually arrives;
(3) the regression test proving the "stale data survives the retry window"
property used an unsynchronized poll loop that could pass trivially against
data from *before* Error Code 2 was ever sent, proving nothing — fixed with a
`oneshot` handshake pinning the assertion to a moment provably inside the
retry window. Also added `RtrStatus::last_error` tracking and threaded the
cache's own advertised Retry Interval (RFC 8210 §6) into the retry cadence,
replacing a flat config default. Each of the four rounds shipped with a
regression test real-teeth verified against the specific bug it closed.

## 2026-07-18 (RFC 4271 best-path tie-break, LOCAL_PREF eBGP filtering, GR/Role capability duplicates)

### [ironbgp-rib, ironbgpd] Best-path tie-break steps (f) BGP Identifier and (g) peer address were conflated into one peer-IP-only comparison

`fix/rfc4271-bestpath-tiebreak-f-g` (PR #37). RFC 4271 §9.1.2.2's final two
tie-break criteria are two *distinct* values — a router's BGP Identifier is
commonly a loopback address unrelated to its session/peer IP — but
`best_path.rs`'s tie-break skipped Identifier comparison entirely and used
peer-IP for both steps, silently diverging from the RFC whenever a route's
BGP-Identifier ordering and peer-IP ordering disagreed. Added
`Route::peer_bgp_id`, populated at UPDATE-ingest time from the daemon's
existing per-peer BGP-ID tracking (already maintained for ORIGINATOR_ID
fallback), and a real step (f) comparing it ahead of the renamed step (g)
peer-IP fallback (used when either side's Identifier is unknown, e.g. locally
originated routes). Also corrected a mislabeled `ironbgp-rib/RFC.md` row
that had claimed a peer-IP test was proving BGP-Identifier comparison — split
into two accurate rows. Real-teeth verified at both the isolated-comparator
level (unit + proptest) and the daemon-wiring level (a dedicated test proving
`handle_update` actually threads the established peer's BGP ID onto the
route, not just that the comparator works on hand-built fixtures).

### [ironbgpd] LOCAL_PREF received from an eBGP peer is no longer honored — the audit's highest-severity RFC 4271 finding

`fix/rfc4271-local-pref-ebgp-ignore` (PR #35). RFC 4271 §5.1.5 requires
LOCAL_PREF from an external peer to be ignored — specifically so an eBGP peer
can't manipulate this router's best-path selection. `handle_update` captured
`LocalPref` with no peer-type check, letting a malicious or misconfigured
eBGP peer send an arbitrary value (e.g. `u32::MAX`) to force its route to win
the very first best-path tie-break step against routes this router would
otherwise prefer. Fixed by gating the capture on `peer_type == Internal`; from
any other peer type the attribute is now silently dropped rather than
substituted. Three new tests prove the gate itself (both directions) and the
actual security property end-to-end (a bogus-LOCAL_PREF, longer-AS_PATH eBGP
route no longer beats a shorter-AS_PATH one once the bogus value can't
short-circuit the comparison). Also proven over a real wire-level session via
`ironbgp-e2e`'s `mock_bgp_fault_peer`. The RFC's confederation exception to
this rule is deliberately not handled — this daemon has no confederation-aware
peer classification yet, tracked as its own larger initiative.

### [ironbgp-session] Duplicate GracefulRestart capability instances used first-nonzero, not last; peer-side duplicate/conflicting Role Capabilities went undetected

`fix/rfc4724-rfc9234-capability-duplicates` (PR #36). Two instances of the
same "first-wins instead of RFC-mandated last-wins" bug shape, found in the
same audit pass:

- RFC 4724 §3 requires the *last* GracefulRestart capability instance to win
  if a peer sends 2+. The existing code searched for "the first instance with
  `restart_time > 0`" — so a peer sending `[restart_time=120, restart_time=0]`
  incorrectly kept the earlier 120 instead of reaching the true (authoritative,
  EOR-only) last instance. Fixed with a dedicated `extract_gr_capability()`
  that finds the actual last instance first, then interprets it.
- RFC 9234 §4.2 requires rejecting a connection (Role Mismatch) if a peer
  sends 2+ Role Capabilities with *differing* values — `validate_open` took
  only the first via `find_map`, so a peer sending `[Customer, Peer]` against
  a compatible-with-`Customer` local role proceeded to `OpenConfirm` without
  ever noticing the conflicting second value. Fixed by collecting every Role
  value the peer sent and rejecting immediately if they're not all identical.

Both fixes shipped with tests written first and confirmed to fail against the
unfixed code with clear diagnostics before the fix landed.

## 2026-07-17 (RFC 7606 attribute-flags/OTC/truncation cluster)

### [ironbgp-session] Attribute Flags conflicts were never checked; a malformed OTC evaded RFC 9234 leak detection; five fixed-length attributes silently truncated instead of erroring

`fix/rfc7606-attribute-flags-cluster` (PR #34), closing out several related
findings from the same audit pass:

- RFC 4271 §4.3's Attribute Flags requirement (Transitive bit MUST be 1 for
  well-known attributes; Partial bit MUST be 0 for well-known/optional-
  non-transitive) was decoded off the wire but never checked against what
  each known attribute type is supposed to have.
- OTC (RFC 9234's route-leak detection mechanism) fell into the generic
  attribute-discard policy for a malformed-length value instead of RFC
  9234 §5's mandated treat-as-withdraw — a plausible leak-detection evasion
  path, since a route that should be caught by `OtcLeakCondition` could
  instead pass through untagged if its OTC attribute were deliberately
  malformed.
- ATOMIC_AGGREGATE had no length check at all (should be exactly 0).
- ORIGIN, NEXT_HOP, MED, LOCAL_PREF, and AS4_AGGREGATOR all used a
  too-short-only length check (`< N` instead of `!= N`), so a value declared
  longer than its correct fixed size had its excess bytes silently discarded
  with no error — found live while fixing the ATOMIC_AGGREGATE gap, not part
  of the original audit pass.

All fixed by moving OTC into the `TreatAsWithdraw` policy arm and correcting
the five truncation checks to exact-length. Real-teeth verified individually
per attribute; also proven over a real wire-level session via
`ironbgp-e2e`'s `mock_bgp_fault_peer` (`malformed-otc` scenario).
AGGREGATOR's own length-vs-negotiated-4-octet-ASN-capability gap was
deliberately deferred as its own follow-up ("PR 4b" in the roadmap).

### [ironbgp-e2e] Satisfy `clippy::similar_names` in test helpers without an `-A` override

`fix/clippy-similar-names-e2e` (PR #33). Housekeeping: renamed several
similarly-named IP/ID test-helper bindings in `ironbgp-e2e/src/lib.rs` so
the lint passes on its own merits rather than being suppressed.

### [ironbgp-session] Duplicate MP_REACH_NLRI/MP_UNREACH_NLRI now correctly forces a session reset; every other duplicated attribute is silently normalized, not withdrawn

`fix/rfc7606-duplicate-attribute-handling` (PR #32). RFC 7606 §3(g)/(h)
requires two different, opposite-direction behaviors for a duplicated
attribute depending on type: a duplicated MP_REACH_NLRI/MP_UNREACH_NLRI needs
a full session reset (stronger than the codebase's prior treat-as-withdraw for
everything); any other duplicated attribute should be silently normalized —
keep the first, drop the rest, no error at all (weaker than the prior
blanket treat-as-withdraw, which wrongly withdrew the whole route for an
ordinary duplicate like two COMMUNITY attributes). Fixed by branching on type
code in the decoder and adding a `session_reset` flag alongside the existing
`treat_as_withdraw`, with §3(h)'s "strongest action wins" rule applied where
both can independently be true for the same UPDATE.

**Two rounds of Codex review then found real bugs in the fix itself**: the
session-reset path was recording the wrong `TerminationReason` (`Unclean`
instead of `OperatorStop`), which would have wrongly triggered RFC 4724 GR
helper-mode route retention for what's actually a deliberate, locally
detected protocol-error teardown — fixed by routing through the FSM's
existing `NotificationToSend` input, which already maps to `OperatorStop`.
The fix for *that* then left a still-configured peer stuck in `Idle` forever
with no reconnect, since `NotificationToSend`'s existing semantics
deliberately omit the connect-retry timer (correct for its other two
call sites, RFC 9003 shutdown and max-prefix-exceeded, but wrong for an
ordinary protocol error a peer might recover from) — fixed by adding a new,
narrowly-scoped `FsmInput::ProtocolErrorNotificationToSend` per RFC 4271
§8.2.2 Event 28, identical to `NotificationToSend` plus the retry timer. All
three rounds real-teeth verified; also proven over a real wire-level session
via `ironbgp-e2e`'s `mock_bgp_fault_peer` (`duplicate-mp-reach` scenario),
whose own e2e test needed two further fixes (a keepalive loop so the
session's own hold timer couldn't confound the assertion, and an
Established-confirmation wait) before it was a reliable real-teeth signal.

## 2026-07-16/17 (RFC 4271 §6.8 collision resolution, RFC 4724 GR override, RFC 7606 missing-mandatory-attribute)

### [ironbgp-session] BGP connection-collision resolution had its BGP-ID comparison backwards; RFC 4724 GR restart wasn't recognized during collision; both missing the RFC-required NOTIFICATION

`fix/rfc4271-collision-resolution` (PR #30). `handle_incoming_connection`'s
collision comparison (`should_close_outbound = local_bgp_id > peer_id`) was
inverted relative to RFC 4271 §6.8, which retains the connection *initiated
by* the higher-ID speaker. Self-consistent when two instances of this same
daemon collide with each other (both invert the same way and still converge),
but against any standards-compliant peer in a genuine simultaneous-connect
race, each side would compute a different required survivor and close the
connection the other side was trying to keep — potentially preventing the
session from ever establishing in that race window. The existing test asserting
this behavior had locked in the inverted outcome as correct. Also found in the
same pass: neither collision-detection FSM arm sent the RFC-required
Cease/ConnectionCollisionResolution NOTIFICATION before closing.

Same branch also fixed a related RFC 4724 §5 gap: an incoming connection
arriving while the session is `Established` with GR negotiated is supposed to
be recognized as evidence the peer restarted (retain its routes, drop the old
connection) rather than rejected as an ordinary collision — the
`Established`-state handler didn't check GR status at all.

Proven both at unit level and against a real, separately-built Docker image
via a new `mock_bgp_collision_peer` e2e test double (two real TCP connections
forcing each direction of the comparison, plus a route-retention check across
the GR-override switchover), each real-teeth verified by reverting the
specific fix, rebuilding the image, and confirming the corresponding test
fails before restoring. (This area went on to need a further four rounds of
identity-validation hardening after a later Codex review — see the
2026-07-20 entry above.)

### [ironbgpd] A missing well-known mandatory attribute (ORIGIN/AS_PATH/NEXT_HOP) was tearing down the whole session instead of withdrawing just that route

`fix/rfc7606-missing-mandatory-attribute` (PR #31) — the highest-priority
finding of the whole audit pass, since it's triggerable by an entirely
ordinary condition (any peer's UPDATE encoding quirk that happens to omit
ORIGIN or AS_PATH once) rather than a rare race or a peer willing to send a
deliberately bogus value. RFC 7606 §3(d) explicitly revises RFC 4271 §6.3:
"treat-as-withdraw MUST be used," not session reset. `handle_update` sent a
`MissingWellKnownAttribute` NOTIFICATION and reset the session instead. Fixed
by withdrawing the affected route (Adj-RIB-In and LocRib, both IPv4 and the
initially-uncovered IPv6/MP_REACH_NLRI path) instead of returning a
NOTIFICATION; every sibling test asserting the old session-reset behavior was
rewritten, not just the misleadingly-named one that first surfaced the gap.
Proven at the wire level via `ironbgp-e2e`'s `mock_bgp_fault_peer`
(`missing-origin` scenario), real-teeth verified by reverting the fix,
rebuilding the actual Docker image, and confirming the test fails first.
(This area went on to need a further four rounds of missing-NLRI hardening
after a later Codex review — see the 2026-07-20 entry above.)

## 2026-07-16 (adversarial input / fault-injection testing)

### [ironbgp-session, ironbgp-e2e] Close the chaos/adversarial testing gap, fix two real bugs found along the way

TODO.md's Tier 3 item 11 ("Adversarial input / NOTIFICATION path testing") was
blocked on RFC 7606, which shipped earlier. With that prerequisite in place,
added `ironbgp-e2e/tests/fault_injection.rs`: 6 scenarios driven by a new
adversarial test double, `mock_bgp_fault_peer` (see
`ironbgp-e2e/src/bin/mock_bgp_fault_peer.rs`), against a real running
ironbgpd — corrupted BGP header (bad marker/length/type), truncated bytes
during the OPEN exchange (both held-open and closed-immediately variants), a
malformed UPDATE (invalid ORIGIN, RFC 7606 treat-as-withdraw), and a
mid-session TCP reset via `disconnect_gobgp`/`reconnect_gobgp`. Every scenario
asserts a GoBGP **control** peer's session stays healthy throughout — proving
a fault on one connection can't wedge the rest of the daemon (each peer's
session runs on its own independent `tokio::spawn`ed task).

Writing these tests surfaced two real, previously-unnoticed bugs in
`ironbgp-session`, not just gaps in test coverage:

- **RFC 4271 §6.1 non-compliance.** A corrupted header (bad marker, bad
  length, or an unrecognized message type) was silently dropping the TCP
  connection instead of sending the RFC-mandated NOTIFICATION first —
  `transport/mod.rs`'s `recv_message` error arm treated a framing-layer
  `CodecError` identically to a real TCP failure. Fixed by mapping
  `CodecError::InvalidMarker`/`InvalidLength`/`UnknownMessageType` to the
  correct `NotificationError::MessageHeader` subcode (with the erroneous
  length/type byte in the NOTIFICATION's `data` field, per RFC 4271 §6.1) and
  sending it before tearing down. Non-header `CodecError` variants (malformed
  OPEN/NOTIFICATION bodies) remain unmapped — tracked as a follow-up in
  TODO.md.
- **FSM bug: a silently-partitioned peer never reconnected.** All three FSM
  states that handle `HoldTimerExpired` (OpenSent, OpenConfirm, Established)
  omitted `FsmOutput::StartConnectRetryTimer` from their output list — present
  in the sibling `TcpFailed`/NOTIFICATION-received arms, but missing here. A
  `docker network disconnect` produces no TCP-level error (no RST, no read
  failure — packets just stop being delivered), so ironbgpd only notices
  via hold-timer expiry, not a socket error. That left the session stuck in
  `Idle` forever, with zero further connection attempts — confirmed directly
  via `ss -tn` inside the container showing no outbound activity at all,
  requiring a full daemon restart or peer removal/re-add to recover in
  production. The existing `test_hold_timer_expired_in_open_sent` /
  `_in_open_confirm` / `_in_established` unit tests never asserted on the
  retry timer, which is why this went unnoticed; all three now do, and the
  e2e `mid_session_tcp_reset_recovers_cleanly` test exercises the real-world
  path end-to-end.

See `ironbgp-session/RFC.md`'s new RFC 4271 §6.1 section and the updated
§8 FSM table for the exact requirements and verifying tests.

---

## 2026-07-06 (metrics: FIB write failures, originated-route count, import-policy rejects)

### [ironbgpd] Close three more Prometheus observability gaps surfaced by BlockingArbiter-RS

Reviewing the 2026-07-05 metrics work raised a broader question: does
ironbgpd's `/metrics` endpoint actually expose the daemon's inner
RIB/FIB/policy state, not just per-peer session status? A grep for every
`crate::metrics::` call site showed three whole subsystems had zero
instrumentation — confirmed against a real downstream consumer,
BlockingArbiter-RS, whose own TODO documents a live gap this closes: its
`desired_bgp_delta` health check has no way to cross-check ironbgpd's
actual reported state against its own internal bookkeeping.

- **No visibility into kernel FIB write outcomes.** `fib::process_batch`
  logged a `tracing::warn!` on a failed kernel write but exposed nothing to
  Prometheus — an operator had to grep daemon logs to notice the kernel was
  rejecting routes. Added `ironbgpd_bgp_fib_write_failures_total{afi, op}`
  (`op` ∈ `install`/`blackhole`/`withdraw`/`withdraw_blackhole`) and
  `ironbgpd_bgp_fib_routes_installed{afi}`, the ground-truth counterpart to
  `loc_rib_prefixes{afi}` — persistent divergence between the two is itself a
  signal that the kernel isn't converging with Loc-RIB. The gauge only moves
  on a successful write; a failure leaves it untouched and increments the
  counter instead, so the two never move together.
- **No visibility into self-originated route count.** Origination bypasses
  import policy by design, but ironbgpd never exposed how many routes it
  currently self-originates. Added `ironbgpd_bgp_originated_routes{afi}`,
  set from `rib.originated_routes.len()`/`originated_routes_v6.len()` after
  every origination/withdrawal batch, and pre-set to `(0, 0)` at startup.
- **No visibility into import-policy rejections.** Added
  `ironbgpd_bgp_import_policy_rejected_total{peer}`, incremented only for
  routes where `Policy::evaluate` returns `Decision::Reject`/`Decision::Next`.
  Deliberately excludes RFC 7999 BLACKHOLE-community routes (diverted to a
  kernel null route before policy ever runs) and RFC 4271 transport-level
  drops (invalid NEXT_HOP, AS-path loop) — both increment the existing
  `rejected`/`rejected_v6` counters used for the daemon's own log line, but
  counting them here would make policy look like it's rejecting routes it
  never even evaluated. `handle_update` tracks a separate
  `policy_rejected`/`policy_rejected_v6` counter to keep this distinction
  correct; a regression test sending an all-BLACKHOLE UPDATE guards against
  the two being conflated again. `reapply_import_policy`/`_v6` (full Adj-RIB-In
  re-evaluation on policy reload or RPKI ROA cache update) also feed this
  counter — a spike from that path means "this many routes are currently
  rejected under the re-evaluated policy," not "this many new rejections just
  happened," since the whole table is re-scored at once.

**Deferred:** export-side policy rejects (would need the same
wide-call-site + enum restructuring already deferred once for
`updates_sent_total`, plus `PrefixDecision`'s variants don't yet distinguish
"policy rejected" from other withdraw causes), a granular per-reason label for
import-policy rejects (blocked on `Decision` carrying no information about
which condition fired), and external reconciliation for
`fib_routes_installed` (a silent kernel-side failure that never surfaces as
an `Err` would drift the gauge with no self-correction — would need a
periodic netlink route-table diff pass).

---

# v0.1.0 (2026-07-05)

## 2026-07-05 (metrics: fix stale adj_rib_out, add updates_sent counter, pre-register peers)

### [ironbgpd] Close three Prometheus observability gaps surfaced by real downstream usage

Found using ironbgpd from BlockingArbiter-RS (a project consuming the daemon's
published Docker image): Grafana panels showed nothing for a peer until route churn
happened to touch it, and there was no way to graph outbound UPDATE activity at all.

- **`adj_rib_out_prefixes` could stay stale after Established.** `update_rib_sizes`
  previously only fired from route-update/flush call sites — a peer that reached
  Established but then saw no further route churn from *anyone* could sit with a
  stale or missing outbound gauge indefinitely. Fixed by calling `update_rib_sizes`
  immediately after `on_established` (`daemon/mod.rs`), which is safe because
  `on_established` already calls `sync_advertised(peer_ip)` synchronously after the
  full-table dump and EOR send completes.
- **No outbound UPDATE counter.** `ironbgpd_bgp_updates_received_total{peer}`
  existed but had no outbound counterpart — `adj_rib_out_prefixes` is a point-in-time
  gauge, so a withdraw immediately followed by a re-announce was invisible as churn.
  Added `ironbgpd_bgp_updates_sent_total{peer}`, incremented once per real UPDATE
  message (not once per `flush_updates`/`flush_updates_v6` call — a batch that splits
  into several wire messages increments once per message, verified by a dedicated
  test that counts actual channel sends and asserts the counter matches).
- **No metrics at all for a peer that never establishes.** Every peer-labeled gauge
  was created lazily on its first Established/Terminated/route-update event, so a
  misconfigured or unreachable peer — the case an operator most needs visibility
  into — had no series whatsoever, indistinguishable from an unconfigured peer on a
  dashboard. Added `register_peer`, which pre-creates `session_up`/
  `adj_rib_in_prefixes`/`adj_rib_out_prefixes` at zero; called for every
  statically-configured peer at startup (after the metrics endpoint installs) and
  from the dynamic-peer `AddPeer` handler, before that peer's session task is
  spawned.
- **No Loc-RIB size at all until the first peer event.** `ironbgpd_bgp_loc_rib_prefixes{afi}`
  (a global, non-per-peer gauge) is only set by `update_rib_sizes`, which is only
  called from event-driven sites (post-Established, post-flush) — a daemon with
  zero established peers showed no Loc-RIB size at all, not a real `0`. Fixed by
  calling `update_rib_sizes(0, 0, &HashMap::new())` right after the metrics
  endpoint installs at startup, alongside `register_peer`'s loop.

---

## 2026-07-05 (release: fix aarch64-unknown-linux-musl binary build)

### [ci] `cross`'s aarch64-musl release build was compiling against a stale `protoc`

The `v0.1.0` release run's `aarch64-unknown-linux-musl` job failed at
`ironbgpd`'s build script with `protoc failed: ... Explicit 'optional'
labels are disallowed in the Proto3 syntax` — not a defect in
`management.proto` (its `optional` fields are deliberate; prost maps them to
`Option<T>` for real presence-tracking on fields like `local_pref`/`med`/
`aggregator`, and proto3 `optional` support has been standard since protoc
3.15, 2021). The actual cause: `Cross.toml`'s `pre-build` hook installed
`protoc` via `apt-get install protobuf-compiler`, and the `cross` tool's
`aarch64-unknown-linux-musl` base image is old enough that its apt repo only
has a pre-3.15 protoc. The native `x86_64-unknown-linux-musl` release job
(no `cross`, runs directly on `ubuntu-latest`) was unaffected since that
runner's apt repo has a modern protoc.

Fixed by pinning a specific upstream protoc release (v35.1) downloaded
directly in the `pre-build` hook instead of relying on the container's apt
package. Verified the actual root cause directly: running protoc v35.1
against `management.proto` compiles cleanly with zero errors (confirmed
locally via `PROTOC=<v35.1 binary> cargo build --release -p ironbgpd`).
A full local `cross build --target aarch64-unknown-linux-musl` could not be
reproduced end-to-end on Apple Silicon — `cross`'s base image for that
target has no `arm64` manifest variant, an unrelated limitation of running
`cross` locally on an M-series Mac, not something that affects CI (which
runs on an x86_64 GitHub runner where that image resolves natively).

---

## 2026-07-05 (e2e CI: fix flaky port race, cut Docker build time ~4x)

### [ironbgp-e2e] [ci] Two CI reliability/speed fixes surfaced by the IPv6 migration's CI run

- **Flaky port allocation.** `alloc_free_port()` (used by every harness to
  pick a host port for ironbgpd's mapped gRPC port) asks the OS for a
  free ephemeral port, then releases it before Docker actually binds the
  same port number — a documented, accepted TOCTOU race. Under CI's 4-way
  test parallelism the gap between "OS says this port is free" and "Docker
  binds it" (which can span an entire peer container's startup + healthcheck
  wait) occasionally lets two tests get handed the same port, failing one
  with "port is already allocated". Added `.config/nextest.toml` with a
  `package(ironbgp-e2e)`-scoped retry override (2 retries) so this class
  of transient infra flake self-heals; every other crate stays at 0 retries
  so a real regression still fails immediately.
- **Redundant Docker compiles.** `Dockerfile.ironbgpd`,
  `Dockerfile.mock-rtr`, `Dockerfile.mock-bgp-peer`, and
  `Dockerfile.mock-bgp-dialer` each independently ran their own
  `cargo build -p X` against the full ~15-crate workspace from a cold
  `rust:1.88-slim-bookworm` base — up to 4x redundant compilation of the
  same dependency graph, since three of the four binaries live in
  `ironbgp-e2e` itself. Merged into one `Dockerfile.ironbgpd` with a
  shared `builder` stage that compiles all four binaries in a single
  `cargo build` invocation, plus four thin named final stages
  (`ironbgpd`, `mock-rtr`, `mock-bgp-peer`, `mock-bgp-dialer`) each
  copying their own binary out. `docker build` with no `--target` still
  resolves to the `ironbgpd` stage (used unchanged by
  `.github/workflows/publish.yml`'s release build); the three mock images
  now require an explicit `--target`. Local verification: first image
  (`ironbgpd`) built in ~45s (full compile); the three mock images that
  follow it built in ~1.3–1.5s each (reusing the cached builder layer)
  instead of a full recompile — confirmed all four resulting images are
  functionally correct by re-running `rpki.rs`, `role.rs`, and
  `ipv6_accept.rs` (the tests that exercise mock-rtr, mock-bgp-peer, and
  mock-bgp-dialer respectively) against the freshly-built images.

---

## 2026-07-05 (IPv6 migration: close remaining confidence gaps)

### [ironbgpd] [ironbgp-e2e] Prove the IPv6 peer-identity migration end to end, not just by absence of a `V4`/`V6` branch

The IPv6 BGP transport migration below shipped with every e2e test still
configuring the peer as passive (ironbgpd always dials), so the daemon's
listener had only ever accepted IPv4-sourced connections in practice, and no
test constructed a peer whose *identity* was a genuine `Ipv6Addr` rather than
an `Ipv4Addr`-shaped literal typed `IpAddr`. This closes both gaps, plus two
smaller ones surfaced by the same review.

- **Accept path**: new `ironbgp-e2e/src/bin/mock_bgp_dialer.rs` and
  `Ipv6AcceptHarness` configure ironbgpd's own outbound dial to an
  unreachable port while the dialer's inbound connection uses a
  `docker run --ip6`-assigned static address, so the only way the session in
  `ironbgp-e2e/tests/ipv6_accept.rs`
  (`session_establishes_over_ipv6_accept_path`) can reach Established is
  through ironbgpd's listener accepting a real inbound IPv6 connection —
  the dial path is structurally disabled, not just unused.
- **v6-identified peer**: `test_ipv6_peer_identity` in
  `ironbgpd/src/daemon/mod.rs` drives a peer keyed by a real `Ipv6Addr`
  through route acceptance/propagation, export-policy enforcement, and
  RFC 4724 GR stale-route retention on unclean termination — the combination
  no prior test exercised.
- **ORIGINATOR_ID fallback regression**: the migration changed the RR
  ORIGINATOR_ID-injection fallback from `peer_ip` to
  `self.rib.local_bgp_id` (`peer_ip` could now be IPv6, which isn't a valid
  4-byte BGP Identifier). `test_rr_originator_id_falls_back_to_local_bgp_id_when_peer_bgp_id_unknown`
  proves this directly.
- **Flakiness / regressions**: the full `ironbgp-e2e` suite (20 test
  files) re-run clean (0 failures), and both new IPv6 e2e tests were run 4
  times each with no failures, beyond the single pass each got when the
  gap analysis first landed.

All four new/extended tests were verified to have real teeth — each was
confirmed to fail against a deliberately broken version of the code under
test before the fix was restored and re-verified passing.

---

## 2026-07-05 (native IPv6 BGP transport)

### [ironbgpd] Peers can now be configured with an IPv6 transport address

Closes the `TODO.md` "IPv6 BGP transport" gap — distinct from IPv6 *NLRI*
(MP_REACH_NLRI over an IPv4 session), which already worked. `PeerConfig`,
`DaemonState`'s ~40 peer-identity-keyed collections (`RibSnapshot`,
`import_policies`/`export_policies`, capability/role maps, GR state,
stalled/pending-removal sets, prefix counters), `DaemonCommand::RemovePeer`,
and the gRPC `PeerService`/`PolicyService` handlers (`get_peer`, `add_peer`,
`remove_peer`, `soft_reset`, `set_import_default`, `set_export_default`,
the `list_routes`/`watch_routes` peer filter) all migrated from `Ipv4Addr` to
`IpAddr`. The BGP listener already binds both `0.0.0.0:<port>` and
`[::]:<port>` unconditionally (prior work); this closes the gap between that
listener and the rest of the daemon actually treating an IPv6 peer identity
correctly end to end.

`peer_bgp_ids`/`local_bgp_id`/ORIGINATOR_ID remain `Ipv4Addr` throughout —
the BGP Identifier is always 4 bytes regardless of transport family, per
RFC 4271/6286.

New e2e test `ironbgp-e2e/tests/ipv6_transport.rs`
(`session_establishes_over_ipv6_transport`): ironbgpd dials a GoBGP peer
at its routable (global-scope ULA) IPv6 address on a Docker `--ipv6` bridge
network and reaches Established over a real IPv6 TCP connection — the first
e2e test in this project where the BGP session's own transport is IPv6, not
just its NLRI payload. `get_peer`/`list_peers` correctly report the peer's
address back as IPv6.

Not in scope: MD5 authentication for IPv6 peers (`ironbgp-sys`'s
`TcpMd5Sig` is `sockaddr_in`-based; tracked separately in `TODO.md`).

---

## 2026-07-04 (ironbgpd event-loop proptest)

### [ironbgpd] Close the "event-loop transitions have no proptests" gap

`TODO.md`'s testing-strategy notes flagged that `ironbgpd`'s `DaemonState`
update/withdraw/originate methods had no property tests, unlike
`ironbgp-rib`/`ironbgp-session`/`ironbgp-policy`, which all do.

Added `rib_consistency_prop_tests::prop_adj_rib_out_always_subset_of_loc_rib`
(`daemon/mod.rs`): drives a random sequence of up to 30 operations (peer
announce/withdraw over both IPv4 and IPv6, local originate/withdraw) against a
3-peer `DaemonState`, asserting after every single operation that every prefix
each peer's `AdjRibOut` (v4 and v6) is currently advertising is also present in
`LocRib`. `AdjRibOut` only ever holds routes derived from `LocRib`'s best path,
so this invariant must hold continuously — a violation means a peer is being
told about a route ironbgpd itself no longer considers valid.

Verified the test has real teeth (not vacuously passing) by temporarily
disabling the `propagate_to_all_peers` call in `on_route_update` and
confirming the test fails and shrinks to a clean 3-operation minimal
reproduction, then restoring the real code and confirming it passes again.

---

## 2026-07-04 (mold linker in CI)

### [ci] Use mold as the linker in GitHub Actions to cut CI wall-clock time

CI runs (nextest + doctests + clippy + fmt + doc + MSRV + e2e Docker builds) were
taking 10-15+ minutes per push, driven mostly by the `Test`/`Lint`/`MSRV` jobs'
final link step and the e2e job's three Rust-compiling Docker image builds
(`ironbgpd`, `mock_rtr_server`, `mock_bgp_peer`). Added `mold` (installed via
apt) as the linker for those jobs and Docker builds — Linux-only, via a
job-scoped `RUSTFLAGS` env var in `ci.yml` and `ENV RUSTFLAGS` in each affected
Dockerfile's builder stage. No committed `.cargo/config.toml`, so this has zero
effect on local development, which stays on whatever linker macOS/the
contributor's own machine already uses.

Verified locally first in a container matching CI's exact base image
(`rust:1.88-slim-bookworm`): confirmed via the linked binary's `.comment`
section that mold actually performed the link, not a silent fallback to the
default linker.

Measured on two real GitHub Actions runs on this PR, compared against the last
pre-mold `main` CI run:
- `Lint` and `MSRV` jobs: ~25% faster once `Swatinem/rust-cache` warmed up for
  the new `RUSTFLAGS` fingerprint (first run after the change is a cold
  rebuild — expected, since changing `RUSTFLAGS` invalidates that cache).
- e2e job's three Docker image builds: ~15-17% faster, consistent across
  the cold-rebuild run (~83s saved combined).
- e2e job's own `ironbgp-e2e` compile (before the Docker-based tests run):
  reproduced consistently across both runs (193s, 195s) vs. 361s pre-mold —
  a real, repeatable win, not noise (testcontainers is a heavy compile-time
  dependency here per `CONTRIBUTING.md`).
- Total workflow wall-clock time: 16m15s (pre-mold baseline) → 4m52s on the
  second (cache-warm) run. Part of that drop is Docker's own layer cache
  reusing an unchanged image build (unrelated to mold — the second run was
  an empty commit, so nothing in the three Rust-compiling images actually
  needed rebuilding), so the honest, mold-attributable number is the
  Lint/MSRV/e2e-test-compile improvements above, not the full 3.3x headline
  figure.

## 2026-07-04 (IPv6 GR e2e coverage + two incidental fixes)

### [ironbgp-e2e] Add missing IPv6 e2e coverage for GR deadline expiry and export-policy reject

The previous entry's fix (`on_gr_deadline_expired` IPv6 re-propagation) and the
export-policy IPv6 gap fix (2026-07-02) both shipped without an e2e test proving
they work over a real BGP session. Added `GrIpv6ObserverHarness`
(`ironbgp-e2e/src/lib.rs`) — a three-container topology (GoBGP-source,
GoBGP-observer, ironbgpd) — and two new tests:
`gr_deadline_expiry_sends_v6_withdrawal_to_observer`
(`tests/graceful_restart_ipv6.rs`) and
`export_default_reject_blocks_ipv6_propagation_to_peer` (`tests/policy.rs`).

GoBGP-observer uses a distinct AS (65003) rather than reusing GoBGP-source's AS
65001 — sharing an AS was tried first and produced a confusing failure where
ironbgpd correctly re-advertised the route but GoBGP-observer's own AS_PATH
loop-prevention silently discarded it on receipt, since the AS_PATH already
contained 65001 from the originating hop (RFC 4271 §9.1.2 working as designed).

### [ironbgpd] Fix `prefixes_advertised` staleness after IPv6-only propagation

Found while instrumenting the above e2e test: `propagate_to_all_peers_v6` never
called `sync_advertised` itself, relying on `propagate_to_all_peers` (the v4
path) to do it. Since the v4 call runs first and reads `adj_ribs_out_v6` before
`propagate_to_all_peers_v6` has a chance to mutate it, an UPDATE that only
carried IPv6 NLRIs left `prefixes_advertised` stale until an unrelated v4 event
happened to resync it. Fixed by adding the same sync loop to
`propagate_to_all_peers_v6`; regression test
`test_v6_only_propagation_syncs_prefixes_advertised`.

### [ironbgp-e2e, ironbgp-stress] Fix `cargo test`/`cargo nextest run` hanging on non-test-harness binaries

`mock_rtr_server`, `mock_bgp_peer` (`ironbgp-e2e`), and `stress`
(`ironbgp-stress`) are long-lived servers / load generators, not test
harnesses. Without an explicit `test = false`, Cargo treats every `[[bin]]`
(including auto-discovered `src/bin/*.rs` targets) as testable by default and
invokes the compiled binary with `--list --format terse` during test discovery.
None of these three understand that flag — their real `main` just runs
unconditionally, hanging the whole `nextest run`/`nextest list` phase
indefinitely with no error output. `ironbgp` and `ironbgp-mrt`'s bin
targets were left untouched — both have real `#[test]`s compiled through the
same harness and correctly handle `--list` today.

---

## 2026-07-03 (GR deadline IPv6 re-propagation)

### [ironbgpd] `on_gr_deadline_expired` now re-propagates IPv6 withdrawals to other peers

Found while closing the IPv6 export-policy gap (previous entry): when a GR-capable
peer's restart window expires without re-establishment, `on_gr_deadline_expired`
(`src/daemon/gr.rs`) correctly withdrew both v4 and v6 routes from the kernel FIB
and this daemon's own Loc-RIB, but the loop that notifies *other* BGP peers of the
withdrawal only iterated IPv4 prefixes and called `propagate_prefix`. Other peers
never received a BGP WITHDRAW for IPv6 routes that were only reachable via the
expired peer — they kept believing those routes were still valid until their own
hold timer or a future full update corrected it, even though the kernel FIB and
Loc-RIB were already correct.

Fixed by capturing `prev_prefixes_v6` (mirroring the existing `prev_prefixes`
snapshot-before-withdraw pattern) and adding a second re-propagation loop over
IPv6-capable peers that calls `propagate_prefix_v6` with each peer's
`export_policies_v6` entry, mirroring `prune_stale_nlri_v6`'s existing shape
(the EOR-prune path, which already had this). New regression test
`deadline_expiry_propagates_v6_withdrawal_to_observer` mirrors the existing v4
test `deadline_expiry_propagates_withdrawal_to_observer`.

---

## 2026-07-02 (IPv6 export policy)

### [ironbgpd] Close the IPv6 export-policy gap — `propagate_prefix_v6` now evaluates export policy

Found during a follow-up bug/confidence pass on the RFC 9234 branch: `propagate_prefix_v6`
(`src/outbound.rs`) never consulted any export policy at all, unlike the IPv4 path
(`propagate_prefix`), which does. This meant every export policy an operator configured —
including RFC 9234's OTC egress block/attach terms, installed correctly into a policy that
was simply never evaluated — had zero effect on IPv6 UPDATEs. A dual-stack deployment would
correctly block a v4 route leak to a Provider while leaking the identical route over v6.
IPv6 route *attributes* already present (including OTC) were still correctly preserved and
re-emitted on egress; only policy *enforcement* was skipped.

Fixed by adding a new `export_policies_v6: HashMap<Ipv4Addr, Policy<Route<Ipv6Addr>>>` map
to `DaemonState` (built in `DaemonState::new()`, `add_peer`, and `remove_peer`, mirroring
`import_policies_v6`'s lifecycle — there is still no separate `export_default_v6` config
knob, so the single `export_default` value governs both families), giving
`propagate_prefix_v6` an `export_policy` parameter that it now evaluates exactly like
`propagate_prefix` does. Wired into all four call sites that build IPv6 UPDATEs:
`propagate_to_all_peers_v6` (incremental propagation), `on_established`'s IPv6 full-table
dump, and GR's `repropagate_after_stale_mark_v6`/`prune_stale_nlri_v6`. `set_export_default`
(gRPC `PolicyService`) now updates and re-evaluates both families instead of only IPv4.
Extended the existing `assert_consistent` proptest invariant (`daemon/mod.rs`) to also
check `export_policies_v6` key-set consistency across arbitrary add/remove sequences, to
catch a future maintainer forgetting to keep the two maps in sync.

---

## 2026-07-02 (RFC 9234 bug audit)

### [ironbgp-policy, ironbgpd] Fix two real bugs found during a dedicated bug/confidence audit

Prompted by "do you have high confidence this is correct, and what about performance" —
a deliberate audit pass looking specifically for bugs, not just missing test coverage.

**Bug 1 — policy replacement silently disabled leak protection.** The gRPC-triggered
`PolicyService::set_import_default`/`set_export_default` handlers did
`self.import_policies.insert(peer_ip, Policy::new(action))` — a full replacement of the
peer's `Policy`, discarding any installed terms. Proved with a throwaway reproduction
before fixing: an RFC 9234 OTC leak-detection term count dropped from 1 to 0 after a
single `set_import_default` call, no warning, no error. This also silently disabled the
pre-existing RFC 6811 ROV reject term via the same code path — not unique to RFC 9234.
Fixed by adding `Policy::set_default` (changes only the default action, in
`ironbgp-policy/src/term.rs`) and using it in both handlers instead of `Policy::new`.

**Bug 2 — no eBGP guard on Role/OTC.** RFC 9234 is eBGP-only by definition, and the
original implementation plan's own Non-goals section called for guarding Role/OTC
application on `PeerType::External` — but the guard was never actually implemented.
Confirmed via direct code inspection: no `is_ebgp` check existed anywhere near the
`role` handling. An operator who set `role` on an iBGP peer (even by mistake) would get
`Capability::Role` sent in OPEN to an internal router and OTC leak-detection applied to
iBGP-learned routes, which could incorrectly reject a route that legitimately carries
OTC from its original eBGP ingestion elsewhere in the network. Fixed with a new
`effective_role()` helper (`ironbgpd/src/daemon/mod.rs`) that returns `None` — with a
one-time `tracing::warn!` — when `role` is configured on a peer where
`remote_as == local_as`; wired into every call site that previously read `peer.role`
directly (`DaemonState::new`, `add_peer`, `build_daemon`'s static-peer spawn loop, and
the dynamic `AddPeer` command handler).

**Performance:** re-benchmarked `ironbgp-rib`'s full suite (`select_best`,
`loc_rib_insert`, `outbound_pipeline`) against a clean `main` checkout in an isolated
`git worktree` — all within ~1-2% of `main` (noise), no regression. Matches the
architectural expectation that OTC storage (lazily allocated on `RareAttrs`) adds only
O(1) checks on the hot path.

---

## 2026-07-02 (RFC 9234 correctness reflection)

### [ironbgpd] Close test-coverage gaps found during a post-implementation review

Prompted by a deliberate "did we actually prove this correct" pass on the RFC 9234
work above, rather than new feature scope. Independently re-checked the OTC
ingress/egress role mapping against the RFC 9234 datatracker text directly (not
from memory of the feature's own earlier development) — confirmed correct,
including the Peer role's simultaneous ingress-attach/egress-attach/egress-block
handling. Ran the grown `ironbgp-fuzz` targets (`session_framing`,
`session_message`) for 60s each, ~10M executions apiece, no crashes — called for
in the original plan but never actually executed until now.

Closed five real daemon-level test-coverage gaps: RouteServer and RsClient roles
had zero route-behavior tests (only a term-count assertion); Peer role's egress
interaction (simultaneous block-if-leaked and attach-if-absent) was untested;
Peer role's "OTC present and correct" accept path was untested; IPv6 ingress OTC
extraction was only proven to compile, never exercised by a real v6 UPDATE;
`build_local_capabilities`/`SpawnConfig::capabilities` had no test touching the
`role` parameter at all.

Also closed a real, larger gap: no test exercised the actual event-loop
reconnect capability-refresh path (`SessionEvent::Terminated` →
`SessionCommand::SetCapabilities`) — nothing in the suite referenced
`SetCapabilities` at all, meaning neither RFC 9234 Role nor the pre-existing
RFC 4724 R-bit reconnect fix had integration-level coverage, only unit tests on
the pure functions underneath. New test drives `run_event_loop` through
Established → Terminated (unclean) via the existing `MockSessionHandle`
infrastructure and asserts on the actual `Vec<Capability>` resent — proving both
survive a real reconnect, not just that the function that computes them is
correct in isolation.

---

## 2026-07-02 (RFC 9234)

### [ironbgp-types, ironbgp-session, ironbgp-rib, ironbgp-policy, ironbgpd] RFC 9234 — BGP Role + `ONLY_TO_CUSTOMER` route-leak prevention

Closes `TODO.md`'s last remaining Tier-1 ("blocks operating safely on the internet")
item. Route leaks — a customer re-advertising a provider's route to another
provider — are responsible for a large class of real-world BGP incidents (the 2019
Verizon/Allegheny/Cloudflare leak being the canonical example). RFC 9234 closes this
mechanically: each eBGP session gets an explicit configured role (Provider / Customer
/ Peer / Route-Server / RS-Client), and an `ONLY_TO_CUSTOMER` (OTC) path attribute
prevents a leaked route from ever being re-advertised somewhere it shouldn't go — no
manual filter-list maintenance required.

Added a shared `Role` enum to `ironbgp-types`. `ironbgp-session` gained the BGP
Role capability (code 9), role-pair correctness validation during OPEN exchange
(NOTIFICATION subcode 11 on an incompatible pair; RFC 9234's own non-strict default —
absence of Role on either side is not a mismatch), and the OTC path attribute (type
35, optional+transitive). `ironbgp-rib` gained lazily-allocated OTC storage on
`Route<A>`. `ironbgp-policy` gained `OtcLeakCondition` (ingress leak detection),
`OtcPropagationCondition` (egress block), and `SetOtc` (attach-if-absent, shared
between the ingress and egress call sites) — all keyed off `session_role`, the role
*we* play on a given session (RFC 9234's own rule text is phrased in terms of the
peer's role, which is easy to misapply directly; every doc comment translates it
explicitly, since getting this backwards silently inverts the whole mechanism — a bug
caught and fixed during this feature's own development, before it reached daemon
wiring).

`ironbgpd` gained `PeerConfig.role`, threaded the configured Role into each
session's OPEN capabilities (rebuilt per-session-spawn, including on reconnect — the
same lesson learned from the GR R-bit lifetime bug), and installs the OTC policy terms
into every peer's import/export policy for both static and dynamically-added peers.
Configured and negotiated Role are exposed via `PeerState.configured_role`/
`negotiated_role` over gRPC and in `ironbgp peer get`'s detail output.

**Real e2e proof, not just unit tests:** a new `ironbgp-e2e/tests/role.rs` proves
the full pipeline over an actual BGP session using a small custom mock BGP peer
(`ironbgp-e2e/src/bin/mock_bgp_peer.rs`) rather than a real router — FRR 8.4.4 (the
version pinned in `Dockerfile.frr`) does fully support RFC 9234, but a well-behaved,
RFC-9234-conformant router will never produce a genuine leak by construction: role-pair
validation at OPEN time makes it structurally impossible for two correctly configured
routers to leak between each other. Reproducing a real leak over the wire requires a
peer willing to send one on purpose.

**Two non-blocking follow-ups tracked in `TODO.md`:** strict mode (the RFC makes it
optional and non-default), and OTC egress *enforcement* for IPv6 routes — discovered
along the way that `propagate_prefix_v6` never consults `export_policies` at all, a
pre-existing gap unrelated to this feature. IPv6 OTC attributes are still correctly
preserved and re-emitted on egress; only the block/attach policy terms can't run for
IPv6 until that gap closes.

---

## 2026-07-02 (Phase 2)

### [ironbgp-policy, ironbgp-rpki, ironbgpd] RPKI Phase 2 — automatic route filtering on ROA validity

Phase 1 (see below) shipped a read-only RTR client and ROA cache; this closes the
`TODO.md`-tracked follow-up by making ironbgpd actually reject invalid routes,
matching RFC 7115 / BIRD / FRR default convention.

Added `RoaValidityCondition<A>` to `ironbgp-policy` — an RFC 6811 `Condition<R>` that
captures an `RtrHandle` at construction and matches routes whose ROA validity equals a
target state. Address-family dispatch (`validate_v4` vs `validate_v6`) is bridged
through a small sealed `RoaLookup` trait so the condition stays one generic `impl`
(mirroring `PrefixListCondition`'s existing style) rather than two impls that would risk
coherence-checker overlap.

`ironbgpd` wires a "reject `Invalid`" term into every configured peer's IPv4 and IPv6
import policy via a new `DaemonState::install_rpki_import_terms`, called once right
after the RTR client spawns (not threaded through `DaemonState::new`, to avoid touching
its ~30 existing test call sites). Gated by a new `[daemon.rpki].reject_invalid` config
field, default `true`; set to `false` for RPKI monitoring-only mode. `Valid` and
`NotFound` routes are unaffected — they fall through to each peer's existing default
action exactly as before this change.

Also added a `test-util` Cargo feature to `ironbgp-rpki` exposing
`RtrHandle::for_testing(v4, v6)` — builds a handle with deterministic pre-seeded ROA
data, so both `ironbgp-policy` and `ironbgpd` get fast, network-free ROV tests
instead of needing a mock RTR server.

## 2026-07-02

### [ironbgpd, ironbgp-rpki] Real-world RPKI smoke test against Routinator — found and fixed a wrong default port

Every RPKI test up to this point ran against a hand-rolled mock RTR server. Ran
`ironbgpd` against a real `nlnetlabs/routinator` Docker container with a fully-synced
live RPKI table (~970k VRPs, all five RIRs) to validate the whole stack end-to-end —
config → RTR client → ROA cache → gRPC → CLI — against real protocol behavior and real
data, not synthetic fixtures.

**Result:** connected, negotiated RTR v1 with the real server, synced 969,408 ROA
entries. Validated three real (prefix, origin AS) outcomes against live data and got all
three right: `1.0.0.0/24` origin `AS13335` (Cloudflare) → `VALID`; the same prefix with a
wrong origin AS → `INVALID`; `192.0.2.0/24` (RFC 5737 TEST-NET-1, deliberately
unallocated) → `NOTFOUND`. Also confirmed the IPv6 "exceeds ROA max-length" case
(`2001:200::/48` under a ROA whose max-length is `/32`) correctly returns `INVALID`, not
`NOTFOUND`. Zero warnings or errors logged during the session.

**Bug found:** `RpkiConfig::port`'s documented default of `8323` was wrong — that's
Routinator's *HTTP* status/metrics port, not its RTR port. The default `--rtr` port is
`3323`. Confirmed directly against the published Docker image's exposed ports and default
`CMD`. Fixed the default in both `ironbgpd::config::default_rtr_port` and
`ironbgp_rpki::RtrConfig::default()`, plus doc comments in both crates.

**Also added:** an "RPKI Route Origin Validation" section to `ironbgpd/README.md`
(previously undocumented — the feature had shipped without a README section), using the
real numbers from this smoke test as the worked example rather than placeholder values.

## 2026-07-01

### [ironbgp-rpki] RTR client hardening — three gaps found and closed via RFC re-review

After Phase 1 shipped, a deliberate re-verification pass against the actual RFC 8210 §5
text (not memory) confirmed every fixed-size PDU wire format byte-for-byte, and found
three real gaps in `client.rs`:

1. **Version fallback was too narrow.** The client only downgraded from v1 to v0 on an
   explicit `ErrorReport { error_code: 4, .. }`. RFC 8210 §5 documents a broader real-world
   case: a v0-only cache "responds with a version 0 response" directly, no error at all.
   `read_pdu` previously discarded the wire version byte it decoded, so `sync_once` had no
   way to notice a silent mismatch — every subsequent outbound query would keep encoding at
   v1 even after a v0 cache had already accepted the session. Fixed by threading the
   observed version out of `read_pdu` and adopting it on any `CacheResponse`, not just an
   explicit rejection.
2. **Unbounded allocation from an untrusted length field.** `read_pdu` allocated
   `vec![0u8; remaining]` directly from the PDU header's `u32` length field — a
   misbehaving or compromised RTR server could declare a length near `u32::MAX` and force
   a multi-gigabyte allocation attempt per PDU. Added `MAX_PDU_LEN` (64 KiB, generous for
   any legitimate PDU) checked before any allocation.
3. **Two protocol paths were implemented but only exercised indirectly.** `CacheReset`
   received mid-diff-stream (server can't serve an incremental update, client must restart
   with a fresh Reset Query on the same connection) and an unsolicited `SerialNotify`
   during the idle phase (must trigger immediate resync, not wait for the refresh timer)
   both had working code but no test that isolated them.

Three new tests close gap 3 directly (`cache_reset_mid_stream_triggers_full_resync_on_same_connection`,
`unsolicited_serial_notify_triggers_immediate_resync_not_timer_wait`), two more prove gap 1
is fixed (`server_silently_replies_at_v0_without_error_report`,
`adopted_version_is_used_for_subsequent_queries`), and one proves gap 2
(`oversized_pdu_length_is_rejected_without_allocating`). Every one of these six tests was
verified twice: once passing against the fix, once failing when the corresponding fix was
temporarily reverted — confirming each test actually exercises the behavior it claims to,
not a false-positive pass. 65 tests total (up from 60), zero clippy warnings.

### [ironbgp-rpki, ironbgpd, ironbgp-client, ironbgp] RPKI Route Origin Validation — Phase 1 (RTR client, read-only)

New `ironbgp-rpki` crate implementing the RTR (RPKI-to-Router) protocol client
per RFC 8210 (v1, primary) with RFC 6810 (v0) automatic fallback, and an RFC 6811 §2
ROA validity cache. Connects to an external validator (Routinator, rpki-client,
OctoRPKI, Cloudflare gortr) — no RPKI repository sync or certificate crypto
validation is done in-process.

Deliberately scoped narrow for this phase: no `ironbgp-policy` condition, no
`Route<A>` changes, no automatic route filtering. Proves out the hardest new
protocol code (RTR session handling, ROA table correctness) before wiring it into
route-acceptance decisions — see TODO.md for the tracked Phase 2 follow-up.

**`ironbgp-rpki` internals:**
- `pdu.rs` — RTR PDU codec (all RFC 8210 §5 PDU types), `Cursor`/`Writer`
  bounds-checked framing mirroring `ironbgp-session`'s BGP codec.
- `table.rs` — ROA cache built on `routemap::RouteMap` (an existing sibling-project
  crate). Composes `RouteMap`'s single-winner LPM primitives into RFC 6811's "any
  covering ROA" semantics via a fast `NotFound` short-circuit + ancestor-prefix walk.
  A differential proptest against a naive linear-scan reference model caught a real
  bug in the first draft (the short-circuit conflated "contains this address at any
  length" with "covers this prefix at length ≤ query length") — fixed and preserved
  as a regression case in `proptest-regressions/table.txt`.
- `client.rs` — session state machine (connect → version-negotiate → sync →
  idle-until-refresh-or-notify → reconnect-with-backoff), tested against a
  hand-rolled mock RTR server: full sync, v1→v0 fallback, disconnect mid-session
  (stale data survives — a blackhole operator's ROV decisions are better served by
  stale-but-recent data than no data), and session-ID-mismatch detection.
- `error.rs` — manual `Display`/`Error` impls (no `thiserror` — matches the
  workspace convention already set by `ironbgp-session`).

**`ironbgpd` wiring:** new `[daemon.rpki]` config table (`host`, `port`; defaults
to Routinator's conventional 8323) and `DaemonState.rpki: Option<RtrHandle>`. Spawned
in `run_with` right after the metrics-install block, following the same
graceful-degradation philosophy as the FIB writer and Prometheus exporter:
`RtrClient::spawn` is async-forever and never blocks startup — connection failures
surface later via `RtrStatus.connected == false`, which is why the gRPC/CLI status
surface matters.

**gRPC surface:** new read-only `RpkiService` (`GetRpkiStatus`, `ValidateRoa`) added
to `proto/ironbgp/v1/management.proto` (and its manually-synced copy in
`ironbgp-client/proto/` — no symlink exists between the two, confirmed before
editing). `ValidateRoa` reuses the existing `Nlri<Ipv4Addr>`/`Nlri<Ipv6Addr>` CIDR
parsing rather than introducing a new helper.

**`ironbgp-client` + CLI:** new `types::RoaValidity` / `types::RpkiStatus` domain
types, `DaemonClient::get_rpki_status()` / `validate_roa()` trait methods (implemented
for the real gRPC client and every test double), and new `ironbgp rpki status` /
`ironbgp rpki validate <prefix> <asn>` CLI subcommands.

**Test coverage:** 60 tests in `ironbgp-rpki` (PDU codec round-trips + proptests,
ROA table unit + differential proptest, mock-server client integration tests), 9 new
`ironbgpd` tests (2 daemon wiring, 7 gRPC handler), 9 new `ironbgp-client` tests
(conversion edge cases), 9 new `ironbgp` CLI tests (dispatch + output smoke tests).
Zero clippy warnings workspace-wide.

### [ironbgpd] Prometheus metrics endpoint

**`/metrics` HTTP endpoint** — new `metrics_port: Option<u16>` field in `[daemon]` config.
When set, ironbgpd serves Prometheus text-format metrics on `0.0.0.0:<metrics_port>`.
Omitted by default (no behavior change for existing deployments). New `ironbgpd/src/metrics.rs`
module owns all instrumentation.

**Metrics exposed:**
- Gauges: `ironbgpd_bgp_session_up{peer}`, `ironbgpd_bgp_session_established_timestamp_seconds{peer}`,
  `ironbgpd_bgp_adj_rib_in_prefixes{peer}`, `ironbgpd_bgp_adj_rib_out_prefixes{peer}`,
  `ironbgpd_bgp_loc_rib_prefixes{afi}`
- Counters: `ironbgpd_bgp_sessions_established_total{peer}`,
  `ironbgpd_bgp_sessions_terminated_total{peer,reason}`, `ironbgpd_bgp_updates_received_total{peer}`

Hooked into the real event loop at three sites in `daemon/mod.rs`: session established/terminated,
route update processing, and post-`flush_pending()` RIB size updates.

**Graceful degradation on bind failure** — `metrics::install()` returns `Result` rather than
panicking. A metrics port conflict (e.g. already in use) logs a warning and the daemon continues
running BGP sessions normally — matches the existing FIB-writer failure pattern in `main.rs`
rather than being a hard dependency.

**Test coverage:**
- 5 unit tests in `ironbgpd/src/metrics.rs` using `metrics-util`'s `DebuggingRecorder` +
  `metrics::with_local_recorder` to assert on emitted values/labels in isolation.
- 4 e2e tests in `ironbgp-e2e/tests/metrics.rs` (new `MetricsHarness`) that stand up a real
  ironbgpd + GoBGP session and scrape the actual HTTP endpoint — proving the event-loop hooks
  are correctly wired, not just correct in isolation.

  Running these against real containers caught two real issues in the first drafts, both in the
  test's assumptions rather than the daemon: (1) the `metrics` crate does not materialize a gauge
  series until its first `.set()` call, so an initial "must equal 0 before any route arrives"
  assertion was wrong; (2) a follow-up "series must not exist at all before any route arrives"
  assertion — meant to fix (1) — was itself a race: GoBGP's e2e config
  (`write_gobgp_config`) always enables RFC 4724 graceful-restart, so it sends an End-of-RIB
  marker (an empty UPDATE) immediately after `Established`, independent of whether ironbgpd
  negotiates GR. That EOR flows through `on_route_update` in the real event loop and
  unconditionally materializes `adj_rib_in_prefixes{peer}` at `0` — before the test's real route
  announcement. This raced against the test's baseline check and flaked under GitHub Actions'
  scheduling while passing locally. Fixed by dropping the pre-announce assertion entirely and
  keeping only the deterministic invariant: the gauge reaches `1` after the real announce.

**Known limitation (tracked in TODO.md):** metric series are labeled by peer IP and are zeroed
but never removed on `RemovePeer`. Non-issue for static peer sets; unbounded growth for
deployments with frequent dynamic peer churn via the gRPC API.

**Documentation** — full metrics reference, sample scrape output, Prometheus scrape config,
and PromQL query examples added to `ironbgpd/README.md` Observability section.

---

## 2026-06-24

### [ironbgp-session, ironbgpd] RFC 8538 — NOTIFICATION support for BGP Graceful Restart

Full implementation of RFC 8538 (extends RFC 4724 GR with NOTIFICATION-triggered restarts).
N-bit set in the GracefulRestart capability when GR is enabled locally; peer's N-bit tracked
on `Established`. A non-HardReset CEASE received from a peer with both sides' N-bit set opens
the GR window (routes held, stale-marked, subject to the deadline timer) instead of flushing
immediately. `CEASE/HardReset` (subcode 9) always flushes immediately regardless of N-bit
state, per §5.

11 unit tests cover the N-bit negotiation and eligibility logic. 2 e2e tests: one against
GoBGP (validates the §5 Hard Reset bypass path — GoBGP 4.6.0 sends `CEASE/HardReset` on all
shutdowns) and one against FRR (validates the §4 positive path — FRR sends non-HardReset
`CEASE/AdministrativeShutdown` on `docker stop`, confirming the GR window opens and expires
correctly). See `ironbgpd/RFC.md` for the full clause-by-clause status.

---

## 2026-06-22

### [ironbgp-session, ironbgp-rib, ironbgpd] RFC 4724 Graceful Restart — Phase 1 (Helper) + Phase 2 (Speaker)

**Phase 1 — Helper role:** ironbgpd advertises `restart_time` and marks IPv4/IPv6 unicast
families `forwarding_preserved` in its GracefulRestart capability when `graceful_restart_time`
is configured, so upstream peers hold ironbgpd's routes across a restart.

**Phase 2 — Speaker role:** ironbgpd holds a peer's routes as stale (not withdrawn) when
that peer's session terminates uncleanly and the peer had advertised GracefulRestart with
`restart_time > 0`. A deadline timer (wired into the main event loop's `tokio::select!`) flushes
stale routes if the peer does not re-establish within the window; routes not re-announced by
the time the peer sends its End-of-RIB marker on re-establishment are pruned.

**`daemon.rs` restructured into 8 submodules** (`daemon/mod.rs`, `capabilities.rs`, `fib.rs`,
`gr.rs`, `origination.rs`, `peer.rs`, `policy.rs`, `route.rs`). The four previously-scattered GR
fields on `DaemonState` consolidated into a `GracefulRestartState` struct with
`earliest_deadline()`, `drain_expired()`, and `remove_peer()` helpers. An O(n²) `Vec::contains`
in `repropagate_after_stale_mark_v4` fixed to a `HashSet` lookup. A double write-lock bug in the
GR deadline branch corrected.

**e2e coverage:** `gr_phase2_eor_prunes_stale_routes_not_refreshed_by_peer` uses
`docker network disconnect/connect --ip` to simulate a partial-RIB restart without changing the
GoBGP container IP; `connect_retry_time` made configurable (default 120s, 2s in the test harness)
to keep the test fast.

**Unit coverage:** `gr_re_termination_during_window_resets_deadline_and_holds_routes` confirms
the deadline is refreshed and routes are not double-flushed on a second unclean disconnect;
`gr_clean_termination_during_window_flushes_immediately` confirms a NOTIFICATION received inside
a GR window overrides the window and flushes immediately.

See `ironbgpd/RFC.md` for clause-by-clause RFC 4724 status.

---

## 2026-06-21

### [ironbgpd] End-of-RIB marker — full RFC 4724 §2/§3 implementation (send + receive)

**Send side** — after each full-table dump on session establishment, `on_established` now sends:
- An **IPv4 EOR** — a minimum-length UPDATE (empty withdrawn, empty attributes, empty announced) — to all peers
- An **IPv6 EOR** — an UPDATE carrying an empty `MP_UNREACH_NLRI` for IPv6 unicast — to peers that negotiated the IPv6 Multiprotocol capability

EOR is skipped (and the session is stalled) if the channel is full during the dump.

**Receive side** — `on_route_update` detects EOR markers from peers before any route processing:
- IPv4 EOR: all-empty UPDATE (no withdrawn, no attributes, no announced NLRIs)
- IPv6 EOR: UPDATE with a single empty `MP_UNREACH_NLRI { afi_safi: IPV6_UNICAST }`

Detected EOR markers are recorded per-peer in `RibSnapshot` (`eor_received` / `eor_received_v6` `HashSet`s) and exposed via two new `PeerState` fields in the management API: `eor_ipv4_received` and `eor_ipv6_received`. State is cleared on session termination and re-establishment.

**GracefulRestart capability (RFC 4724 §3)** — ironbgpd now advertises `Capability::GracefulRestart { restart_flags: 0, restart_time: 0, families: [] }` in OPEN messages. Without this, peers such as GoBGP 4.6.0 withhold EOR markers (they only send EOR when graceful restart is bilaterally negotiated). `build_local_capabilities(local_as)` was extracted to consolidate the two previously divergent capability lists (static-config peers and gRPC `AddPeer` peers) into a single source of truth; this also fixed a pre-existing bug where the dynamic-peer path was missing `RouteRefresh`.

**Wire encoding** — confirmed: IPv4 EOR encodes to exactly 23 bytes (RFC 4271 §4.3 minimum UPDATE length); IPv6 EOR survives codec roundtrip. Four wire-level tests added to `ironbgp-session`.

**Test coverage:**
- 9 unit tests in `ironbgpd`: `test_ipv4_eor_received_is_recorded`, `test_ipv6_eor_received_is_recorded`, `test_ipv4_eor_does_not_insert_route`, `test_eor_state_cleared_on_termination`, `test_update_with_attributes_is_not_eor`, `test_eor_state_cleared_on_re_establish`, plus 3 stall-path tests
- 4 e2e tests against GoBGP 4.6.0: `eor_on_empty_rib_does_not_cause_session_reset`, `eor_after_full_table_dump_does_not_cause_session_reset`, `eor_ipv4_received_from_gobgp_is_recorded`, `eor_ipv4_received_persists_after_route_churn`

**Deferred:** Stale-route timer (RFC 4724 §4.2) and FSM-level graceful restart restart-state signaling.

---

## 2026-06-20

### [ironbgpd] Cross-UPDATE NLRI coalescing in outbound pipeline

Implements RFC 4271 §9.2: "the speaker SHOULD try to combine as many feasible routes as
possible in the UPDATE messages."

**Mechanism** — `DaemonState` now accumulates outbound `PrefixDecision`s in per-peer
`pending_decisions` / `pending_decisions_v6` buffers instead of calling `flush_updates`
immediately on each `on_route_update`. The event loop drains all immediately-available
events via `try_recv` after each initial `recv`, then calls `flush_pending` once when the
channel goes quiet. `flush_updates` sees the combined set of decisions across all buffered
route updates and packs NLRIs sharing the same attribute set into single UPDATE messages.

**Correctness fixes applied during review:**
- gRPC-facing mutation methods (`originate_routes`, `withdraw_originated_routes`,
  `set_import_default`) self-flush via `flush_pending()` at the end of each method, so
  routes originated or policies changed via gRPC are sent immediately without waiting for
  the next BGP event.
- The MRAI timer arm now calls `flush_pending()` after `flush_mrai_pending()` because
  `flush_mrai_pending` calls `propagate_to_all_peers` which buffers; without the second
  flush, MRAI-released routes would be delayed until the next event loop iteration.
- `on_fib_change` propagation is flushed in the `fib_changed` event loop arm.
- Mandatory attribute errors detected in the batch-drain loop (RFC 4271 §6.3) are now
  handled correctly: `flush_pending` is called for other peers, then `SessionCommand::Notification`
  is sent to the erroring peer before resuming the outer event loop.
- Peer termination (`on_terminated` and `remove_peer`) clears both `pending_decisions` and
  `pending_decisions_v6` so terminated sessions never receive stale decisions.

**Tests added:**
- `flush_pending_coalesces_multi_update_burst` — two `on_route_update` calls with identical
  attributes produce a single outbound UPDATE message for the receiving peer (not two).
- `flush_pending_clears_on_terminated` — buffered decisions for a terminated peer are
  discarded and not sent.

All 443 existing tests updated to call `flush_pending()` where they previously relied on
immediate channel writes.

### [ironbgp-mrt] Convergence detection via snapshot polling instead of watch_routes quiescence

`ironbgp-mrt` now polls snapshots every 50ms and declares convergence based on
time-since-last-change rather than two identical consecutive counts. The `watch_routes`
delta-stream approach was attempted first but the broadcast channel drops slow consumers at
1M+ event/s flood rates during MRT replay. The 50ms-interval snapshot approach gives adequate
accuracy (~200ms window) without the reconnect-on-lag problem.

---

## 2026-06-19 (continued, 3)

### [ironbgpd, ironbgp-e2e] `next_hop_self` e2e test + `peer_bgp_ids` race window fix

**`next_hop_self` e2e test** — `rr_next_hop_self_rewrites_reflected_next_hop` added to
`ironbgp-e2e/tests/route_reflector.rs`. Spins up the three-container RR topology with
`next_hop_self = true` on both peers, announces a route from the client with an
unreachable next-hop (`192.0.2.1`), then verifies via `gobgp global rib` that the
non-client received ironbgpd's bridge address as NEXT_HOP — confirming the rewrite
happened at the wire level. `get_gobgp_next_hop` added to `ironbgp-e2e/src/lib.rs`.
`RrHarness::new_with_next_hop_self` added for the NHS topology.
`RrHarness.ironbgpd_addr` exposed so tests can assert the exact expected NEXT_HOP.

**`peer_bgp_ids` race window closed** — `on_established` now accepts
`peer_bgp_id: Ipv4Addr` as an explicit parameter and inserts it into
`rib.peer_bgp_ids` atomically with `rib.peer_types`. The caller (`run_event_loop`)
no longer inserts it separately. This eliminates a latent window where the ORIGINATOR_ID
injection code (which falls back to `peer_ip`) could have observed an absent entry.

---

## 2026-06-19 (continued, 2)

### [ironbgpd, ironbgp-rib] `next_hop_self` + `best_peer()` double-call fix

**`next_hop_self`** — forces NEXT_HOP to the local router address on iBGP
re-advertisements. Required when the route reflector is an eBGP border router and
clients can't reach the original eBGP next-hop directly.

- `PeerConfig::next_hop_self: bool` field added (`ironbgpd/src/config.rs`)
- `RibSnapshot::next_hop_self_peers: HashSet<Ipv4Addr>` populated at startup and
  maintained through `add_peer` / `remove_peer`
- `prepare_outbound` and `prepare_outbound_v6` now accept `next_hop_self: bool`; for
  iBGP peers with the flag set, NEXT_HOP is rewritten to `local_next_hop`/`local_ipv6`
  (has no effect on eBGP peers — their NEXT_HOP is always rewritten)
- All propagation paths (`propagate_to_all_peers`, `propagate_to_all_peers_v6`,
  `on_established`, `on_terminated`, `set_export_default`) look up `next_hop_self` per
  peer and pass it through
- Unit test: `test_propagate_to_all_peers_next_hop_self_rewrites_ibgp_next_hop`
  (builds a full `DaemonState`, inserts an eBGP-learned route, and verifies the iBGP
  UPDATE carries the session local address rather than the original next-hop)
- 4 lower-level tests in `ironbgp-rib/src/outbound.rs` covering all four cases
  (IPv4/IPv6 × `next_hop_self` true/false)

**`best_peer()` double-call eliminated** — `propagate_prefix` and `propagate_prefix_v6`
previously called `loc_rib.best_peer(&nlri)` internally for split-horizon checking, and
the daemon's RR split-horizon closure called it again for the same nlri. Both are O(1)
HashMap lookups so no measurable overhead, but the two calls could theoretically observe
inconsistent state in a concurrent design. The internal call is now computed once at the
top of each function and reused, eliminating the duplication.

---

## 2026-06-19 (continued)

### [ironbgpd, ironbgp-e2e] Route reflector gap fixes and e2e validation

**`reapply_import_policy_v6`** — `set_import_default` previously only re-evaluated
the IPv4 Adj-RIB-In on policy reload. IPv6 routes were silently left under the old
policy until the session was torn down. `reapply_import_policy_v6` added (parallel to
the IPv4 function); `set_import_default` now calls both. Two new unit tests:
`test_reapply_v6_accepts_previously_rejected_route`,
`test_reapply_v6_rejects_previously_accepted_route`.

**`RrHarness` — e2e route reflection tests** — `ironbgp-e2e` gains a three-container
RR topology: GoBGP-client (`is_rr_client = true`, AS 65002 iBGP), ironbgpd (RR,
AS 65002), GoBGP-non-client (plain iBGP, AS 65002). Three tests in
`ironbgp-e2e/tests/route_reflector.rs`, all confirmed passing against Docker:
- `rr_client_route_reflected_to_non_client` — client route crosses iBGP split-horizon
  via reflection (the core RFC 4456 §8 invariant)
- `rr_non_client_route_reflected_to_client` — non-client → client path
- `rr_client_route_visible_in_ironbgpd_rib` — reflected route appears in
  ironbgpd's own Loc-RIB via gRPC

**`cluster_id` documentation** — `DaemonConfig::cluster_id` doc comment expanded with
an explicit multi-cluster warning: distinct `cluster_id` values required per cluster;
sharing a `cluster_id` across independent clusters causes CLUSTER_LIST loop detection
to fire incorrectly.

---

## 2026-06-19

### [ironbgpd, ironbgp-rib] RFC 4456 §8 — BGP Route Reflection (full compliance)

Full implementation of RFC 4456 §8 route reflector semantics, covering inbound
attribute injection, loop detection, split-horizon enforcement, and IPv4/IPv6 parity.

**Inbound attribute injection** — `on_route_update` now processes RFC 4456 attributes
for all iBGP peers (clients and non-clients) when acting as an RR. Previously the
guard was `rr_clients.contains(&peer_ip)` (clients only). The correct scope is
`is_rr && peer_type == PeerType::Internal` — any iBGP peer can reflect routes.

**ORIGINATOR_ID loop detection** — discards UPDATE if `ORIGINATOR_ID` equals the
local BGP ID. Detects routes that have looped back through the cluster.

**CLUSTER_LIST loop detection — extended scope** — previously only fired for routes
from configured clients. Now fires for all iBGP peers, including non-client peers
that carry a `CLUSTER_LIST` set by another RR.

**Architecture fix** — all RFC 4456 processing (detection + injection) happens on
the original wire message in `on_route_update`, before `handle_update` stores the
route. This ordering is required: detecting loops on an already-enriched message
would produce false positives.

**IPv6 parity** — four IPv6 code paths were missing route-reflector semantics:
- `add_peer`: `adj_ribs_out_v6` always used `AdjRibOut::new`; fixed to use
  `new_reflecting` for iBGP peers when acting as an RR.
- `on_established` early reset: same bug; fixed.
- `on_established` full-table dump: no split-horizon check for v6; added.
- `propagate_to_all_peers_v6`: no split-horizon check; added, matching IPv4 path.

**Structural enforcement — `make_adj_ribs_out_pair`** — private helper that creates
both `adj_ribs_out` and `adj_ribs_out_v6` for a peer in a single call, ensuring
they can never have divergent `reflects()` state. All four construction sites use it.
`AdjRibOut::reflects()` accessor added for testability.

**Test coverage** — 13 new unit tests across the RR test block:
- 3 regression tests for ORIGINATOR_ID loop detection and non-client → client
  attribute injection (IPv4)
- 4 regression tests for IPv6 parity (reflecting mode, split-horizon in propagation
  and full-table dump)
- 4 invariant tests asserting `adj_ribs_out[p].reflects() == adj_ribs_out_v6[p].reflects()`
  after every mutation point (`new`, `add_peer`, `on_established`, `on_terminated`)
- Audit confirmed `reapply_import_policy` is not a bypass: RFC 4456 attributes are
  stored on the `Route` struct in `AdjRibIn` (set during `handle_update`) and survive
  the policy-reload cycle intact.

**RFC_REQUIREMENTS.md** — RFC 4456 updated from `⚠️` to `✅`; owner updated to
include `ironbgpd` alongside `ironbgp-rib`.

---

## 2026-06-18 (continued)

### [ironbgp-session / ironbgpd] Per-peer hold timer, RFC 9003 shutdown message, RFC 7313 codec, ROUTE-REFRESH trigger

Four small-to-medium protocol features added across `ironbgp-session` and `ironbgpd`.

**Per-peer hold timer** — `PeerConfig.hold_time: Option<u16>` added. `build_daemon` and the `AddPeer`
command processor fall back to `DaemonConfig.hold_time` when the per-peer value is absent, preserving
existing behaviour for all peers that do not override it.

**RFC 9003 — Extended admin shutdown communication** — `encode_shutdown_message` /
`decode_shutdown_message` added to `ironbgp-session::message::notification`. Wire format: 1-byte
length prefix + UTF-8 string, max 128 bytes, in the CEASE NOTIFICATION `data` field. `ironbgpd`
reads `shutdown_message: Option<String>` from `PeerConfig`; `RemovePeer` sends
`Cease/AdministrativeShutdown` with the encoded payload instead of a bare `Stop` command when a
reason is configured. 6 new unit tests (round-trip, truncation, empty-data, length-overrun,
NOTIFICATION integration).

**RFC 7313 — Enhanced Route Refresh codec** — `RouteRefreshSubtype` enum added to
`ironbgp-session::message::route_refresh`. The previously reserved byte in the 4-byte ROUTE-REFRESH
wire format is now decoded as `Refresh` (0), `BeginRefresh` (1), `EndRefresh` (2), or `Unknown(u8)`.
`RouteRefreshMessage::new(afi_safi)` constructor added (subtype defaults to `Refresh`). Encode/decode
updated; all existing callers migrated; 4 new codec tests added.

**Outbound ROUTE-REFRESH trigger / `SoftReset` gRPC RPC** — `SessionCommand::RouteRefresh(RouteRefreshMessage)`
variant added to `ironbgp-session::transport`. `SessionHandle::send_route_refresh` trait method
wired through `SpawnedSessionHandle` → command channel → session actor. `SoftReset` RPC added to
`PeerService` proto; `PeerServiceImpl::soft_reset` resolves the peer's session actor by IP, parses the
AFI/SAFI from the request, and sends a `RouteRefresh` command. `ironbgp-client/tests/integration.rs`
updated with the new trait method on all mock implementations.

### [ironbgpd] Dynamic peer loose-end fixes — broadcast safety, race-safety tests, restart persistence

Three correctness and operational gaps closed after the initial audit pass.

**`peer_tx` broadcast capacity comment:** Added an inline comment at the
`broadcast::channel(1024)` creation site explaining the bounded capacity,
`RecvError::Lagged` behavior, and the self-healing guarantee: the `watch_peers`
stream handler re-reads the full peer snapshot on any `Changed(peer: None)` signal,
so a lagging receiver catches up without permanent event loss.

**`incoming_senders` race-safety tests (2 new unit tests):**
- `remove_peer_clears_incoming_senders` — drives `RemovePeer` through the real
  `run_command_processor` and asserts the peer's entry is gone from `incoming_senders`
  before `Terminated` fires, proving the reconnect race window is closed at the
  command-handler level.
- `bgp_listener_drops_unlisted_peer` — starts the real TCP listener with an empty
  `incoming_senders` map, connects via loopback, and asserts EOF — the connection is
  RST'd immediately with no data sent.

**Restart persistence — `DynamicPeerStore` (6 unit tests + 2 integration tests):**
`config::DynamicPeerStore` writes a TOML sidecar (`dynamic_peers.toml`, same directory
as the static config) on every `add_peer` and `remove_peer` using atomic
write-then-rename. `main.rs` loads the sidecar at startup, merges its peers into
`cfg.peers` (skipping any address already in the static config), and passes the sidecar
path into `run_command_processor` for write-through. Six unit tests cover: load-absent
returns empty, upsert persists, upsert is idempotent by address, remove deletes,
remove-unknown is a no-op, full-field round-trip. Two `run_with_tests` integration
tests prove the restart path: sidecar peer gets a spawned session; static-config
duplicate is not spawned twice.

### [ironbgp-rib] Criterion benchmark baseline — M2 Max

Three benchmark targets added to `ironbgp-rib/benches/`, establishing the
performance baseline for the RIB and outbound pipeline on Apple M2 Max, 96 GB RAM.

**`select_best`** — RFC 4271 §9.1 best-path decision across N candidates:
- 2 candidates: **158 ns** (typical iBGP mesh)
- 10 candidates: **504 ns** (realistic eBGP fan-out)
- 100 candidates: **2.6 µs** (pathological; O(N) as expected)

**`loc_rib_insert`** — one insert into a pre-populated RIB triggering best-path
recompute:
- 10k prefixes: **614 ns** (full internet table range)
- 100k prefixes: **582 ns** (flat — HashMap lookup dominates, not table size)
- 500k prefixes: **2.1 µs** (mild L3 cache pressure; still sub-3 µs)

**`outbound_pipeline`** — `prepare_outbound` + `AdjRibOut::insert` per peer for
one prefix change, measured for minimal (2-hop path, no communities) and dense
(15-hop, 8 communities) routes:
- minimal/1 peer: **313 ns** | minimal/10: **1.4 µs** | minimal/50: **6.8 µs**
- dense/1 peer: **468 ns** | dense/10: **2.8 µs** | dense/50: **13.7 µs**

Per-peer amortised cost is constant (~136 ns/peer minimal, ~274 ns/peer dense);
community vec allocation accounts for the ~2× dense overhead.

---

## 2026-06-18

### [ironbgpd, ironbgp-client, ironbgp] Dynamic peer robustness — correctness audit fixes

Six issues identified in a post-implementation audit of the `AddPeer`/`RemovePeer`
feature. All protocol-observable issues are resolved; two operational limitations
remain documented in `ironbgpd/README.md`.

**`FAILED_PRECONDITION` guard for mid-teardown AddPeer (gap 1):** `grpc.rs` `add_peer`
handler now reads `pending_removal` before sending the `DaemonCommand`. Returns
`FAILED_PRECONDITION("peer removal in progress; retry after peer disappears from
list_peers")` rather than returning `OK` for an add that will be silently dropped.
The command processor also logs `warn!` and drops the add if the race is lost after
the pre-check passes.

**Correct `Removed` events on `WatchPeers` (gap 4):** Previously, `watch_peers`
subscribers received `Removed` events with zeroed `remote_as`/`local_as` because the
peer state was already erased before the stream handler could read it. Fixed by
capturing `remote_as` and `local_as` from the RIB *before* `on_terminated` and
`remove_peer` run, then broadcasting an explicit `proto::PeerEvent { type: Removed,
peer: Some(PeerState { address, remote_as, local_as, .. }) }` directly from the event
loop. `on_terminated` now accepts a `notify: bool` parameter — it suppresses its
intermediate `Changed(None)` broadcast during removal so the stream receives exactly
one `Removed` event, not a `Changed` followed by a `Removed`. The stream handler
forwards explicit `Removed` events directly rather than re-deriving them via snapshot
diffing. `dashboard.rs` `apply_peer_event` handles `Removed` with `retain`. Three new
unit tests cover `Removed`/partial-removal/unknown-address-no-op cases.

**Propagation stall observability (gap 5):** `on_terminated`'s re-propagation loop
now wraps its body with `Instant::now()` and emits `tracing::warn!` if the loop holds
the state write lock for more than 100 ms, including peer address, prefix count, and
elapsed milliseconds. Operators can now detect large-table removal stalls in production
before they cause cascading hold-timer failures.

**Command processor panic watchdog (gap 6):** `run()` now wraps the
`run_command_processor` join handle in a second `tokio::spawn` that logs
`tracing::error!` if the task exits with a panic, making the failure visible in
structured logs rather than silently breaking `AddPeer`/`RemovePeer`.

**`DynamicPeerHarness` + `wait_for_peer_absent` (gap 4 verification):** New e2e test
harness starts `ironbgpd` with zero static peers. Four e2e tests: dynamic add
establishes session, idempotent add is a no-op, remove withdraws routes and removes
peer, add/remove cycle. `wait_for_peer_absent` polls `list_peers` until the target IP
disappears.

**Remaining open gaps:** dynamic peers don't survive daemon restart (gap 2); MD5
passwords on dynamically-added peers don't protect inbound connections because the
listener socket is bound once at startup (gap 3). Both are documented in
`ironbgpd/README.md`.

---

## 2026-06-17

### [ironbgpd, ironbgp-client] Dynamic peer reconfiguration — AddPeer / RemovePeer gRPC RPCs

Runtime peer management without daemon restart. Operators can now add and remove BGP
peers over the gRPC management API while other sessions remain unaffected.

**Proto:** `AddPeer` and `RemovePeer` RPCs on `PeerService`; `AddPeerRequest` carries
address, remote AS, port, import/export default policy (`PolicyAction`), and optional
RFC 2385 MD5 password. AS 0 and AS 23456 (AS_TRANS, RFC 7607) rejected with
`INVALID_ARGUMENT`.

**Architecture:** `DaemonCommand` enum bridges the gRPC layer to the event loop without
leaking generics. A separate `run_command_processor` task handles commands so the event
loop signature stays stable. `incoming_senders` and `md5_passwords` are
`Arc<RwLock<HashMap>>` so the BGP listener picks up newly added peers immediately.
`stop_senders` is `Arc<Mutex<HashMap>>` with a lock-clone-await pattern so the sender
is never held across an `await`.

**Teardown sequencing:** `pending_removal: HashSet<Ipv4Addr>` in `DaemonState` signals
the `Terminated` handler to run a full state purge (`remove_peer` — clears all
per-peer RIB/policy maps) instead of a reconnect-ready reset (`on_terminated`). This
guarantees routes are withdrawn from the Loc-RIB before peer state is destroyed.

**Liveness fix:** if the session actor has already exited between reconnects (stop sender
dropped), the command processor synthesizes `SessionEvent::Terminated` directly via
`event_tx` so the `pending_removal` cleanup still runs.

**`AddPeer` is idempotent** — re-adding an existing peer is a no-op. `RemovePeer` on
an unknown peer returns `NOT_FOUND`.

**Client:** `AddPeerParams` type + `add_peer` / `remove_peer` on the `DaemonClient`
trait; `IronbgpClient` implementation; `MockDaemonClient` stubs.

Tests added: `add_peer_inserts_all_state_maps`, `add_peer_is_idempotent`,
`remove_peer_clears_all_state_maps`, `remove_peer_returns_false_when_not_found`,
`terminated_with_pending_removal_calls_remove_peer`,
`terminated_without_pending_removal_keeps_peer_state`,
`remove_peer_synthesizes_terminated_when_no_stop_sender`,
`test_add_peer_invalid_address`, `test_add_peer_rejects_as_zero`,
`test_add_peer_rejects_as_trans`, `test_add_peer_sends_command_on_valid_request`,
`test_remove_peer_invalid_address`, `test_remove_peer_not_found`,
`test_remove_peer_sends_command_when_peer_exists`.

### [ironbgp-rib] RFC-correct same-AS MED comparison in best-path selection

RFC 4271 §9.1.2.2 requires MED to be compared only between routes from the same neighboring
AS. The prior implementation compared MED globally, and a partial pairwise fix was
non-transitive for 3+ routes across multiple ASes — `max_by` produces unspecified results on
a non-total order.

Correct algorithm (`select_best_with_oracle`):
1. Group candidates by `AsPath::neighboring_as()` (first ASN in first Sequence segment).
2. Select the best within each group — all routes share the same `neighboring_as()`, so
   `prefer()` applies MED correctly.
3. Compare group winners — different neighboring ASes, so `prefer()` skips MED, guaranteeing
   a total order.

`AsPath::neighboring_as()` added to `ironbgp-types`. Tests: `test_med_ignored_for_different_neighboring_as`,
`test_med_compared_within_same_neighboring_as`. Proptest: `prop_med_winner_is_insertion_order_independent`
tries all six insertion orders of a 3-route cross-AS scenario and verifies the same peer
wins every time — this test would have directly caught the non-transitivity bug.

### [ironbgp-rib, ironbgpd] RIB memory optimisation — 57% reduction at 500k routes

Six-commit series reducing per-route memory from ~2.6 KB to ~0.57 KB at 500k routes:

1. **`LocRib` structural rewrite** — `best: RouteMap<A, PeerId>` stores the winning peer ID
   only (route always accessible via candidates lookup); flat `CandidateMap` +
   `PeerIndex<SmallVec<[PeerId; 4]>>` eliminates ~320 B per-prefix nested HashMap
   allocation. 500k routes: 1.4 GB → 605 MB.

2. **`AsPath` interning via `Arc<AsPath>`** — routes from the same BGP UPDATE share one
   `Arc<AsPath>` allocation. `RouteBuilder::with_shared_as_path` used in the UPDATE decode
   loop. CoW via `Arc::make_mut` in `prepare_outbound` when eBGP prepend is needed.
   Saves 16 bytes/route struct layout (Vec 24 B → Arc 8 B).

3. **Rare attribute boxing** — 7 attributes present in <5% of routes (`communities`,
   `large_communities`, `extended_communities`, `cluster_list`, `atomic_aggregate`,
   `aggregator`, `originator_id`) moved behind `Option<Box<RareAttrs>>`. Absent fields cost
   8 bytes (null pointer) instead of 96+ bytes of empty Vecs. 500k: 605 MB → 481 MB.

4. **AHash, SmallVec, `u32` timestamp** — `AHashMap`/`AHashSet` replaces `std::HashMap` in
   `LocRib` (eliminates SipHash overhead on internal keys). `PeerIndex` inner collection
   changed to `SmallVec<[PeerId; 4]>` (up to 4 peers inline, no heap). `Route::received_at`
   shrunk from `Instant` (16 B) to `u32` Unix seconds (4 B), saving 12 B/route.

5. **Empty `AsPath` static intern** — `RouteBuilder::new` returns a clone of a
   process-wide `Arc<AsPath>` for empty paths (originated routes). Eliminates 500k ×
   40 B heap allocations at scale. 500k: 486 MB → 461 MB.

6. **Extended phases** — stress harness extended from 3 phases (10k/100k/500k) to 6
   (10k/100k/250k/500k/750k/900k). At 900k routes: ironbgpd 515 MB vs GoBGP 792 MB
   (35% less); convergence 0.26 s vs 0.56 s (2.2× faster). Per-route cost: 0.57 KB
   (ironbgpd) vs 0.88 KB (GoBGP).

### [ironbgp-stress] GoBGP 1:1 synthetic benchmark harness

New `ironbgp-stress` workspace crate runs both daemons on the same host with identical
workloads and prints side-by-side convergence time and peak RSS. GoBGP bench phase spawns
`gobgpd`, calls `StartBgp`, injects routes via `AddPathStream` gRPC, then reads RSS via
`ps`. `just stress` (debug) / `just stress-release` (optimised, numbers worth recording).
Includes `ironbgp-stress/README.md` with prerequisites, port assignments, and baseline
numbers.

### [ironbgp-mrt] MRT TABLE_DUMP_V2 replay against live ironbgpd

New `ironbgp-mrt` binary replays real internet routing table dumps:
- Parses MRT TABLE_DUMP_V2 format (RFC 6396); handles `.mrt` and `.mrt.gz` via `flate2`.
- Opens a real TCP BGP session to ironbgpd (OPEN → KEEPALIVE → Established).
- Batches NLRIs with identical attribute bytes into single UPDATE messages up to the
  RFC 4271 4096-byte limit — matching real peer behaviour.
- Polls `watch_routes` gRPC stream until prefix count stabilises; reports convergence time
  and final RIB count. `list_all_routes` helper added to `DaemonClient` for paginated reads.
- Benchmark on M2 Max against RIPE RIS full table (1,133,510 IPv4 prefixes): 343,920
  prefixes/sec announcement throughput; 3.70 s RIB convergence; 7.00 s end-to-end.

`just mrt ./latest-bview.gz` recipe added. Parser and speaker have 7 unit tests.

### [ironbgpd, ironbgp-client] Cursor-based pagination for `ListRoutes`

`ListRoutesRequest` gains `page_size` and `page_token` fields. `page_size=0` (default)
returns all routes for backward compatibility; non-zero enables cursor-based pagination
sorted by prefix string. `DaemonClient::list_all_routes` issues paginated requests in a
loop (`PAGE_SIZE=5000`) to work around the 4 MB tonic limit. Test:
`test_list_routes_pagination_returns_all_routes_across_pages`.

### [ironbgpd] gRPC correctness — `originate_route` validation and upsert semantics

`parse_originate_request` now rejects `next_hop = 0.0.0.0` with `INVALID_ARGUMENT` — an
unspecified address is never a valid BGP forwarding next-hop (RFC 4271 §5.1.3). Test:
`test_parse_originate_request_rejects_unspecified_next_hop`.

Upsert semantics documented in proto: re-originating the same prefix silently replaces the
previous route (HashMap::insert). Test: `test_originate_route_upsert_replaces_previous_route`.

### [ironbgpd] Documentation — per-crate READMEs overhaul

Full documentation pass producing first-class per-crate READMEs for all 9 crates.
`ironbgpd/README.md` absorbs `DAEMON.md` + `LOCAL_INTEROP.md` with field-by-field config
explanations and GoBGP/BIRD interop guide. Adds "Behavior on restart" section documenting
`RTPROT_BGP` stale-route cleanup. `docs/` mdBook and `CLI.md`, `DAEMON.md`, `PERFORMANCE.md`,
`LOCAL_INTEROP.md` removed; `book.toml` removed. `CONTRIBUTING.md` gains "Which crate do I
edit?" routing table. `e2e/` renamed to `ironbgp-e2e/`, `fuzz/` to `ironbgp-fuzz/`.

### [ironbgp-rib] Memory optimization — `rib-memory-opt` branch

Stress benchmark (release profile, Apple M2 Max, synthetic uniform routes):

| Table size | ironbgpd RSS | GoBGP RSS | Ratio |
|---|---|---|---|
| 10k  | 11.8 MB  | 51.7 MB  | ironbgp 4.4× less |
| 100k | 66.8 MB  | 133.2 MB | ironbgp 2.0× less |
| 500k | 461.2 MB | 465.4 MB | ~equal |
| 900k | 515.2 MB | 792.4 MB | ironbgp 35% less |

Per-route at 900k: **0.57 KB/route** (ironbgpd) vs **0.88 KB/route** (GoBGP). The RSS
plateau between 500k–900k (+54 MB for 400k additional routes) confirms attribute interning /
Arc-sharing is effective — real internet routes converge onto a small set of shared
attribute sets as the table grows. No further memory audit planned unless profiling on a
real multi-peer internet table (not synthetic) reveals a regression.

## 2026-06-16

### [ironbgpd] RFC 4271 correctness audit — fixes (A, B, H, J)

**A — AS_PATH loop detection** (`ironbgpd/src/daemon.rs`)
`handle_update` checks `as_path.contains(local_as)` and silently drops announcements
(not withdrawals), matching RFC 4271 §6.3 SHOULD. Tests: `test_as_path_loop_detection_*` (4 tests).

**B — Mandatory attribute presence** (`ironbgpd/src/daemon.rs`)
`handle_update` now detects absent ORIGIN/AS_PATH/NEXT_HOP and returns a `NotificationMessage`
with `error = UpdateMessage(MissingWellKnownAttribute)` and `data = [attr_type]` (RFC 4271
§6.3 MUST). The full message is threaded through the event loop →
`SessionCommand::Notification` → FSM → wire. Tests: `missing_origin_returns_notification_*`,
`missing_as_path_returns_notification_*`, `missing_next_hop_*`,
`withdraw_only_update_no_notification_for_missing_attrs`,
`all_mandatory_attributes_present_no_notification`,
`malformed_update_missing_origin_sends_notification_to_session`.

**H — MRAI** (`ironbgpd/src/daemon.rs`)
eBGP MRAI (30 s window) implemented via per-NLRI per-peer `mrai_last_sent` / `mrai_pending`
maps in `DaemonState`. Suppression converts `PrefixDecision::Announce` → `NoChange` after
`propagate_prefix` updates AdjRibOut (RIB is always correct; only wire transmission is
deferred). A half-MRAI flush timer calls `flush_mrai_pending` on elapsed NLRIs using
`partition()` — avoids the `max()` bug. Tests: `mrai_suppresses_ebgp_announcement_within_window`,
`mrai_passes_after_window_elapsed`, `has_mrai_pending_*` (2), `flush_mrai_pending_clears_elapsed_pending`,
`mrai_withdrawal_bypasses_suppression`. iBGP MRAI (RFC 4271 SHOULD ≥5 s) deferred.

**J — AS_TRANS / AS4_PATH for 2-byte-only peers (RFC 6793)** (`ironbgpd/src/outbound.rs`)
`route_to_attributes` accepts `peer_four_byte: bool`. When `false`,
`AsPath::downgrade_for_two_byte_peer()` substitutes 4-byte ASNs with AS_TRANS (23456) in the
wire AS_PATH and appends AS4_PATH (type 17, flags 0xC0 optional+transitive) last per RFC 6793
§4. Tests: `two_byte_asns_to_two_byte_peer_no_trans_no_as4_path`,
`four_byte_asn_to_two_byte_peer_inserts_trans_and_as4_path`,
`four_byte_asn_to_four_byte_peer_no_trans_no_as4_path`,
`as4_path_is_last_attribute_for_two_byte_peer`,
`all_four_byte_asns_to_two_byte_peer_full_trans_substitution`.

### [ironbgpd] RFC 4271 correctness audit — fixes (C, D, F, G, K)

**C — NEXT_HOP validation** (`ironbgpd/src/daemon.rs`)
`is_valid_next_hop_v4` rejects 0.0.0.0, loopback, multicast (224.0.0.0/4), and broadcast.
Own-address check deferred (FIB oracle reachability gates this anyway).
Tests: `test_invalid_next_hop_*` (3) + `test_valid_next_hop_is_accepted`.

**D — BGP Identifier validation** (`ironbgp-session/src/fsm/mod.rs`)
`validate_open` rejects loopback, multicast, and broadcast BGP IDs in addition to 0.0.0.0.
Tests: `test_multicast_bgp_id_rejected`, `test_broadcast_bgp_id_rejected`.

**F — ORIGINATOR_ID and CLUSTER_LIST stripping for eBGP** (`ironbgpd/src/outbound.rs`)
`route_to_attributes` strips both when `peer_type == External` (RFC 4456 §8 MUST).
Tests: `test_route_to_attributes_ebgp_strips_originator_id_and_cluster_list`,
`test_route_to_attributes_ibgp_preserves_rr_attributes`.

**G — MED stripping for eBGP** (`ironbgpd/src/outbound.rs`)
`route_to_attributes` strips MED when `peer_type == External` (RFC 4271 §5.1.4 SHOULD NOT).
Tests: `test_route_to_attributes_ebgp_strips_med`, `test_route_to_attributes_ibgp_preserves_med`.

**K — IPv6 routes gated on Multi-Protocol capability** (`ironbgpd/src/daemon.rs`)
`on_established` gates IPv6 full-table dump and `propagate_to_all_peers_v6` on
`peer_capabilities.contains(MultiProtocol(IPV6_UNICAST))`.
Tests: `test_ipv6_route_not_propagated_to_non_ipv6_capable_peer`,
`test_ipv6_full_table_dump_not_sent_to_non_ipv6_capable_peer`.

**O — Panic/unwrap audit: clean pass**
No crash vectors reachable from peer input, gRPC clients, or config files. All `expect()`
calls in production code are true invariants protected by prior validation guards.

### [cross-cutting] Test coverage expansion (98.0% workspace)

Workspace unit test count increased from ~320 to 376. Key additions:
- `ironbgpd/src/fib.rs`: `FibWrite` trait + `MockFibWriter`, `FibManager::new()` spawn
  loop, `DaemonOracle` V6WithLinkLocal branch, V6 error path via `failing_v6()`
- `ironbgpd/src/grpc.rs`: `route_v6_to_proto` V4/V6WithLinkLocal/aggregator branches,
  `parse_nlri_v6` error, `originate_route_v6` Incomplete origin, peer-filter mismatch branches
- `ironbgpd/src/outbound.rs`: `propagate_prefix`/`_v6` split-horizon and iBGP filtered
  paths, batch-overflow flush tests (fixed 1 000 → 1 500 NLRI threshold), `AtomicAggregate`
  and `AS4_PATH` v6 attr tests
- `ironbgp-sys/src/fib/stub.rs`: UFCS tests for all four `FibWrite` trait impl bodies

### [ironbgpd] macOS interop fix — DaemonOracle gated on Linux

`KernelFib` on macOS is a no-op stub with an always-empty `FibSnapshot`. Without this fix
`DaemonOracle` marked every peer-learned next-hop unreachable, so `select_best_with_oracle`
excluded all routes from `LocRib.best` — routes were accepted and counted but never selected,
making them invisible in `ironbgp route list` and the dashboard.

Fix: gate oracle construction and `set_oracles()` on `#[cfg(target_os = "linux")]`. On
non-Linux the default `AlwaysReachable` oracle remains in place. No behavioural change on Linux.

---

## 2026-06-15

### [ironbgp-rib, ironbgpd] DaemonOracle wired into best-path selection (Gap 2)
`DaemonOracle` (wrapping `KernelOracle` → live `FibSnapshot`) is now the oracle used for
all LocRib operations. `DaemonState` holds `oracle_v4/v6: Arc<dyn NextHopOracle + Send + Sync>`,
initialized to `AlwaysReachable` and replaced by `set_oracles()` in `run_with()` before the
event loop starts. All LocRib methods (`insert`, `withdraw`, `withdraw_peer`, `recompute_all`)
receive `Arc::clone(&self.oracle_v4/v6)`. `select_best_with_oracle` filters unreachable
next-hops (step 1) and uses `igp_metric` for the step-8 tiebreaker. RFC 4271 §9.1 steps 1
and 8 are fully live at runtime.

### [ironbgp-sys, ironbgpd] Stale BGP route cleanup on restart (Gap 4)
`KernelFib::stale_bgp_routes()` dumps all `RTPROT_BGP` routes from the kernel table at daemon
startup. `withdraw_stale_bgp_routes` (extracted `pub(crate) async fn` in `daemon.rs`) iterates
the results and issues `RTM_DELROUTE` via `FibWriter` before the BGP event loop begins. At
startup the Loc-RIB is empty so every kernel BGP route is stale from a previous run; no
convergence signaling is needed. Matches BIRD's `krt` protocol startup behaviour. Two portable
unit tests cover the empty-list no-op and absent-route (ESRCH-suppressed) paths; full
integration coverage deferred to Gap 8 e2e test.

### [ironbgp-sys, ironbgpd] BGP route feedback loop fix (Gaps 3 & 7 follow-up)
`RTPROT_BGP` routes excluded from `FibSnapshot` (`parse_v4`/`parse_v6` return `None` for BGP
protocol). `apply_new`/`apply_del` return `bool`; `change_tx` fires only on actual snapshot
changes. `fib_change_rx` wired into `run_event_loop` via `watch::Receiver<()>`. `on_fib_change`
on `DaemonState` calls `recompute_all` over both RIBs, pushes diffs to `FibManager`, propagates
changed prefixes to peers. Completes the IGP-change → BGP-reconvergence path.

### [ironbgp-rib, ironbgpd] LocRib pure data structure + recompute_all (Gaps 2 & 3)
`LocRib` oracle parameter removed from construction; `recompute_best` now takes
`oracle: &dyn NextHopOracle` directly. `recompute_all` iterates all candidates, snapshots
before/after, returns only actual `BestPathChange` entries. `rib_recompute_all_v4/v6` wrappers
on `DaemonState` handle the `Arc::clone` indirection.

## 2026-06-14

### [e2e] BIRD 2 interoperability
BIRD 2 interoperability is fully implemented. `e2e/Dockerfile.bird`, `e2e/fixtures/bird.conf`,
and `BirdHarness` in `e2e/src/lib.rs` are all in place. Eight e2e tests pass against BIRD:

- `bird_static_route_appears_in_ironbgpd_rib`
- `bird_multiple_static_routes_appear_in_ironbgpd_rib`
- `ironbgpd_originated_route_reaches_bird`
- `ironbgpd_ebgp_next_hop_is_session_local_addr_not_router_id`
- `bird_route_has_correct_peer_address`
- (additional session + route lifecycle tests)

This work also surfaced and fixed RFC 4271 §5.1.3 bug: ironbgpd was advertising the
BGP router ID (`bgp_id`) as the eBGP NEXT_HOP instead of the TCP session's local interface
address. BIRD rejected the routes; GoBGP silently accepted them. Fix: the TCP
`local_addr()` is now threaded through `Session<T>` → `SessionInfo` → `on_established`
→ `RibSnapshot::local_addrs` and used as the NEXT_HOP in `prepare_outbound`.

### [e2e] FRR (FRRouting) interoperability
FRR interoperability is fully implemented. 8 tests pass across `frr_session.rs` and
`frr_routes.rs` (session, peer state, list_peers, route inbound, multiple routes,
route outbound, NEXT_HOP §5.1.3, peer address attribution). FRR confirmed that
ironbgpd's NEXT_HOP rewrite is correct end-to-end with a second strict peer.

**FRR config gotchas (recorded for future test work):**
- `no bgp network import-check`: FRR 8.x will not advertise `network` statements
  unless the prefix is present in the kernel FIB. This flag bypasses that check,
  which is required in a container where no kernel routes are installed.
- `no bgp ebgp-requires-policy`: FRR 8.x enforces explicit import/export policy
  on eBGP sessions by default (similar to RFC 8212). Must be disabled for simple
  test configs that don't configure per-session policy.
- `--privileged` Docker flag required: `bgpd` calls `cap_set_proc` for
  `CAP_SYS_ADMIN` during startup for netlink access. `--cap-add=NET_ADMIN` alone
  is insufficient on Docker Desktop (macOS); `--privileged` is needed.
- `frrinit.sh start` exits immediately (starts daemons in background). The
  container CMD must keep PID 1 alive (`|| sleep infinity`) to prevent Docker
  from killing the daemons when the init script exits.

### [ironbgp-rib] Criterion benchmark suite
`ironbgp-rib` has three criterion benchmark groups (`select_best`, `loc_rib_insert`,
`outbound_pipeline`). Baseline on M2 Max:

| Benchmark | Small | Medium | Large |
|---|---|---|---|
| `select_best` | 4.9 ns (2 candidates) | 35 ns (10) | 526 ns (100) |
| `loc_rib_insert` | 309 ns (10k prefixes) | 293 ns (100k) | 802 ns (500k) |
| `outbound_pipeline` (minimal) | 242 ns (1 peer) | 1.61 µs (10) | 8.59 µs (50) |
| `outbound_pipeline` (dense) | 387 ns (1 peer) | 2.64 µs (10) | 14.4 µs (50) |

Run with `cargo bench -p ironbgp-rib`. HTML reports in `target/criterion/`.

### [ironbgp-rib] Route reflector support (RFC 4456)
Full RFC 4456 route reflector implementation:
- `ORIGINATOR_ID` (type 9) and `CLUSTER_LIST` (type 10) codec in `ironbgp-session`
- `Route<A>` carries both fields through the RIB
- `is_rr_client = true` in peer config + optional `cluster_id` in daemon config
- Inbound: loop detection, ORIGINATOR_ID set on first reflection, CLUSTER_LIST prepend
- Outbound: ORIGINATOR_ID / CLUSTER_LIST included in reflected UPDATE attributes
- Split-horizon: client→client, client↔non-client reflect; non-client→non-client blocked
- 6 new unit tests covering all split-horizon cases and attribute encoding

### [ironbgpd / ironbgp-sys] FIB integration — IPv6 write path
`FibWriter` has `install_v6` / `withdraw_v6`. `FibManager` has `apply_v6`.
`handle_update` returns `(Vec<BestPathChange<Ipv4Addr>>, Vec<BestPathChange<Ipv6Addr>>)`
and dispatches both families; `on_terminated` and `originate_routes_v6` likewise.

### [ironbgpd / ironbgp-sys] FIB — RTM_DELROUTE ESRCH silenced
`withdraw_route_v4` and `withdraw_route_v6` both treat `NetlinkError` with code `-3`
(ESRCH) as `Ok(())`.

### [ironbgpd / ironbgp-sys] FIB — fib_table and fib_metric configurable
`DaemonConfig` has `fib_table: u32` (default 254) and `fib_metric: u32` (default 20);
both are threaded through to `FibWriter::new` and `KernelFib::new`.

### [ironbgpd] FIB integration — unit tests for FibManager
10 unit tests cover `apply_v4` (announced/withdrawn/unchanged/no-next-hop), `apply_v6`
(announced/withdrawn/unchanged), and all three `DaemonOracle` `NextHop` variants.
Tests use `FibManager::from_sender` (module-private) to construct without spawning.

---

## 2026-06-13

### [ironbgp-session] MD5 authentication (RFC 2385)
`md5_password: Option<String>` TOML field → `SessionConfig` → `apply_tcp_md5sig`
(Linux `setsockopt TCP_MD5SIG`) on the outbound `TcpSocket` before `connect()` and on
the BGP listener socket after `bind()`. No-op with `warn!` on non-Linux (macOS dev).
IPv6 peer MD5 deferred.

### [docs] MD5 interop and testing documentation
Added MD5 interop recipe to `LOCAL_INTEROP.md` and refreshed `TESTING.md` with MD5
safety section, `ironbgp-sys` proptest table, and full 41-test e2e scenario table.

### [ironbgpd] on_route_update / set_import_default RouteEvents emission
Routes that change best-path during `on_route_update` or `set_import_default` now emit
`RouteEvent`s to the broadcast channel so the dashboard and watch subscribers see live
updates without a reconnect.

---

## 2026-06-12

### [ironbgpd] IPv6 RIB — dual-stack
Full dual-stack BGP. Inbound: parallel `LocRib<Ipv6Addr>` / `AdjRibIn<Ipv6Addr>`
tables in `DaemonState`; `handle_update` routes `AfiSafi::IPV6_UNICAST`
MP_REACH_NLRI and MP_UNREACH_NLRI to them; `sync_received` counts both AFIs;
`on_established` resets v6 AdjRibIn; `on_terminated` withdraws v6 routes.
Outbound: parallel `AdjRibOut<Ipv6Addr>` per peer; `propagate_prefix_v6` applies
`prepare_outbound_v6` (AS_PATH prepend + NEXT_HOP rewrite for eBGP);
`flush_updates_v6` packs MP_UNREACH_NLRI and MP_REACH_NLRI UPDATE messages;
`propagate_to_all_peers_v6` wires the full pipeline; `on_established` sends a
v6 full-table dump; `on_route_update` propagates affected v6 NLRIs.
Config: `local_ipv6: Option<Ipv6Addr>` in `DaemonConfig` — required for eBGP
next-hop rewrite (iBGP is pass-through and works without it).
Capability: `MultiProtocol(IPV6_UNICAST)` advertised in OPEN.
gRPC: `list_routes` and `watch_routes` include v6 routes via `route_v6_to_proto`.
IPv6 import policy is accept-all; per-AFI policy config is deferred.
Tests: 10 new unit tests covering announce, withdraw, AdjRibIn storage, mixed
v4+v6 UPDATE, eBGP next-hop rewrite, eBGP suppression without `local_ipv6`,
withdraw-on-disappear, full-table dump on Established, end-to-end propagation.

### [ironbgpd] IPv6 import policy (RFC 8212 parity)
`import_policies_v6: HashMap<Ipv4Addr, Policy<Route<Ipv6Addr>>>` added to
`DaemonState`, initialized with the same `DefaultAction` as `import_policies`
(Reject for eBGP, Accept for iBGP per RFC 8212). `handle_update` applies BLACKHOLE
check + `policy_v6.evaluate()` to all IPv6 announcements.
Test: `test_rfc8212_ebgp_ipv6_reject_without_policy` verifies eBGP routes are
rejected and stored in AdjRibIn for soft-reconfig.

### [e2e] IPv6 interoperability (GoBGP)
Three new e2e tests confirm the full IPv6 wire path against GoBGP 4.6.0:
- `routes.rs::announced_v6_route_appears_in_rib` — GoBGP announces `2001:db8::/32` via
  MP_REACH_NLRI; ironbgpd installs it; `get_best_route` returns it with correct attributes
- `routes.rs::withdrawn_v6_route_removed_from_rib` — GoBGP withdraws via MP_UNREACH_NLRI;
  ironbgpd removes it from LocRib_v6
- `outbound.rs::originated_v6_route_propagates_to_gobgp` — ironbgpd originates
  `2001:db8:1::/48`; GoBGP receives it via MP_REACH_NLRI with NEXT_HOP = `2001:db8::2`
  (eBGP rewrite from `local_ipv6`)
Also fixed: `get_best_route` gRPC handler now queries `loc_rib_v6` for IPv6 prefixes;
`originate_route`/`originate_routes` dispatch to `originate_route_v6` for IPv6 prefixes.

### [ironbgpd] Split main.rs into daemon.rs + outbound.rs
The 5865-line file was split into three modules:
- `src/main.rs` (31 lines) — binary entry point only
- `src/daemon.rs` (5240 lines) — `DaemonState`, `RibSnapshot`, `handle_update`,
  `reapply_import_policy`, `run`, `run_bgp_listener`, and all daemon/event/prop tests
- `src/outbound.rs` (605 lines) — all outbound pipeline functions (`propagate_prefix*`,
  `flush_updates*`, `route_*_to_attributes*`) + their unit and property tests
All 214 unit tests pass; `cargo clippy -D warnings` is clean.

### [ironbgp-rib / ironbgpd] RibView seam
`ironbgp-rib` now exports a `RibView<A>` trait with a single
`best(&self, nlri) -> Option<&Route<A>>` method. `LocRib<A>` implements it.
`propagate_prefix` in `ironbgpd` is now generic over `impl RibView<Ipv4Addr>` instead
of taking `&LocRib<Ipv4Addr>` directly. A `StubRibView(Option<Route<Ipv4Addr>>)` test
double in `ironbgpd`'s test module (3 tests) demonstrates that the Update-Send Process
can be driven with injected best routes — no RIB construction or peer setup required.

### [ironbgp-rib / ironbgpd] Outbound NLRI batching proptest coverage
Four proptests covering `flush_updates` (IPv4) and `flush_updates_v6` (IPv6) in
`outbound::prop_tests`:
`prop_flush_updates_no_message_exceeds_max_len`, `prop_flush_updates_all_announces_sent`,
`prop_flush_updates_all_withdrawals_sent`, `prop_flush_updates_v6_no_message_exceeds_max_len`.

### [ironbgp-client] Streaming mock clients
`MockDaemonClient::peer/route_events` queues implemented; `watch_routes` and `watch_peers`
return configurable event streams for test use. `BoxStream<T>` type alias exported from
`ironbgp-client`.

---

## 2026-06-11

### [ironbgp] Dashboard — replace polling with streaming
`run_dashboard` now subscribes to `WatchPeers` and `WatchRoutes` streaming RPCs before
entering raw mode. A `spawn_blocking` thread bridges crossterm's blocking keyboard poll
into the async `tokio::select!` loop alongside `peer_stream.next()` and
`route_stream.next()`. `DashboardState::apply_peer_event` and `apply_route_event` are
pure state-mutation methods that upsert / remove entries in-place. The status bar shows
`● Live` (green) instead of a stale timestamp; connection errors replace the live
indicator with the error string. `MockDaemonClient` grows `watch_routes`/`watch_peers`
impls returning empty streams. 15 unit tests cover all event variants and error paths.
`BoxStream<T>` type alias exported from `ironbgp-client` allows naming the stream type
in bindings, struct fields, and `dyn` contexts. `DaemonClient` trait extended with
`watch_routes` and `watch_peers`.

**Remaining dashboard gap:** `last_error` is a single `Option<String>` so two simultaneous
failures (one from each stream) overwrites the first error. In practice both streams fail
together ("daemon down") so the second message is equally informative. Fix requires UI
layout decision; deferred.

### [ironbgpd] Connection collision detection
`FsmInput::CollisionDetected` resets the FSM to Active without emitting
`SessionTerminated` (no RIB churn). The transport layer compares `local_bgp_id` vs
`peer_bgp_id` (from the stored peer OPEN) and either adopts the incoming stream or drops
it. `ironbgpd` spawns a `TcpListener` on `bgp_port` (default 179, configurable) and
routes accepted connections to per-peer sessions via `SessionCommand::IncomingConnection`.
Tests: `test_collision_detected_in_open_sent/open_confirm_resets_to_active`,
`test_collision_local_wins_adopts_incoming`, `test_collision_peer_wins_keeps_outbound`.

### [ironbgpd] RibSnapshot split — eliminate gRPC/event-loop read contention
`DaemonState` now holds `rib: Arc<RibSnapshot>`. gRPC handlers call `snapshot()` to clone
the `Arc` (O(1) atomic increment) and release the outer lock before iterating. The event
loop mutates via `Arc::make_mut` — zero-cost when refcount is 1, copy-on-write only when
a gRPC call is in-flight. See `DECISIONS.md` for full rationale.

**Known concern — CoW under long-lived gRPC streams**: `Arc::make_mut` is zero-cost
when refcount == 1 (the common case). The O(N) clone only fires when a snapshot `Arc`
is held while the event loop mutates state. Streaming handlers must never hold a snapshot
`Arc` across `await` points.

### [e2e] Origination e2e test suite
12 tests in `e2e/tests/origination.rs` covering originated route propagation to GoBGP,
batch origination, withdrawal, idempotent re-origination, attribute preservation
(communities, local_pref, med), blackhole community (RFC 7999), coexistence with
peer-learned routes, and no-op withdrawal of unknown prefix.

---

## 2026-06-10

### [ironbgp-session] RFC 7606 — Revised UPDATE error handling
`UpdateDecodeOutcome::Partial` replaces the flat `Err(CodecError)` path for
per-attribute errors. `BgpMessage::MalformedUpdate` carries the cleaned UPDATE
plus per-attribute `AttributeDecodeError` entries. The transport layer applies
the RFC 7606 §5 policy table: treat-as-withdraw (ORIGIN, AS_PATH, NEXT_HOP,
LOCAL_PREF, MP_REACH_NLRI) or attribute-discard (all optional non-mandatory
attributes). Duplicate type codes in a single UPDATE are detected and treated as
withdraw (RFC 7606 §7.3). Good attributes in the same UPDATE survive alongside a
discarded attribute. `make_treat_as_withdraw` converts announced NLRIs and any
decoded MP_REACH_NLRI prefixes into proper withdrawals. The session stays up in
all cases; malformed-attribute events are `tracing::warn!`-logged with type code,
detail, and RFC 7606 policy. See RFC_REQUIREMENTS.md §RFC 7606 for full coverage.

### [ironbgp-session] ROUTE-REFRESH receive guard
ROUTE-REFRESH received in `Established` is now gated on capability negotiation.
If both sides advertised `RouteRefresh` during OPEN, the message is accepted
(session stays up; full re-advertisement is deferred as a future item).
If not negotiated, the FSM sends FSM Error subcode 3 and tears down the
session. The send direction is a no-op because ironbgp never initiates
ROUTE-REFRESH today.
Tests: `test_route_refresh_with_capability_is_accepted`,
`test_route_refresh_without_capability_sends_fsm_error_subcode_3`.

### [ironbgp-session] FSM error subcodes 1/2/3
Added `FsmErrorOpenSent`, `FsmErrorOpenConfirm`, `FsmErrorEstablished` variants
to `NotificationError` (wire: code 5, subcodes 1/2/3). The three `_ => vec![]`
wildcards in `on_open_sent`, `on_open_confirm`, and `on_established` now each
send the correct NOTIFICATION and tear down the session when an unexpected
message type arrives.
Tests: `test_unexpected_message_in_open_sent_sends_fsm_error_subcode_1`,
`test_unexpected_message_in_open_confirm_sends_fsm_error_subcode_2`,
`test_unexpected_message_in_established_sends_fsm_error_subcode_3`.

### [ironbgp-session] RFC 8654 Extended Message
`BgpCodec` is now stateful; `set_extended_message(true)` raises the frame limit to
65535 bytes after both peers negotiate `Capability::ExtendedMessage` (code 6).
`MAX_LEN`/`MAX_LEN_EXTENDED` are the single source of truth shared between the
framing and message layers. `BgpMessage::decode_with_limit` added for explicit
limit control. Two proptests cover large-message roundtrip and rejection without
negotiation. The transport `execute` loop calls `set_extended_message` in the
`SessionEstablished` arm.

### [ironbgp-session] RFC 6286 AS-wide unique BGP ID
`validate_open` rejects iBGP peers that present the same BGP ID as the local speaker
with `NOTIFICATION(BadBgpIdentifier)`; eBGP peers are exempt per the RFC. Two unit
tests cover the accept/reject paths.

### [ironbgp-session] RFC 5492 Unsupported Capability
`required_capabilities: Vec<Capability>` added to `FsmConfig`/`SessionConfig`.
`validate_open` emits `NOTIFICATION(UnsupportedCapability)` with capability codes
encoded in the data field when a required capability is absent. Retry after stripping
rejected capabilities is deferred.

### [ironbgpd] BLACKHOLE community discard action (RFC 7999)
`handle_update` now checks `raw.communities.iter().any(|c| c.is_blackhole())` before
the import-policy step. BLACKHOLE-tagged routes are stored in `AdjRibIn`
(soft-reconfig visibility) but never installed in `LocRib` or advertised outbound.
Three unit tests cover: not-installed, stored-in-AdjRibIn, and non-BLACKHOLE routes
unaffected.

### [ironbgp-client] Route origination API
`originate_route`, `originate_routes`, `withdraw_originated_route`,
`withdraw_originated_routes`, `list_originated_routes` added to `DaemonClient` trait
and implemented on `IronbgpClient`. `OriginateRouteParams` domain type in
`types.rs`; `From` impl in `convert.rs`.

### [ironbgp-client] Streaming watch RPCs
`watch_routes(peer: Option<&str>)` and `watch_peers()` as methods on `IronbgpClient`
returning `impl Stream<Item = Result<RouteEvent/PeerEvent, ClientError>>`. Not included
in `DaemonClient` trait (stream types are too complex to mock generically).
`RouteEvent`, `RouteEventType`, `PeerEvent`, `PeerEventType` domain types added.

### [ironbgp-client] Route.peer_address Optional
Changed from `IpAddr` to `Option<IpAddr>`; `None` means locally originated route.
`convert.rs` maps proto `"local"` string → `None`; output rendering shows `"local"` for
CLI/dashboard.

### [cross-cutting] Test coverage 97%+ workspace-wide
Comprehensive unit and integration tests added across all crates. Key gaps closed:
grpc origination handlers, watch stream deadlock fix (drop sender before polling),
lib.rs watch conversion closures, transport retry/ExtendedMessage/MpReachNlri paths.
All clippy `-D warnings` errors resolved.

### [ironbgpd] Route origination gRPC service and streaming RPCs
`OriginationService` is live on `ironbgpd` with five RPCs: `OriginateRoute`,
`OriginateRoutes` (batch), `WithdrawOriginatedRoute`, `WithdrawOriginatedRoutes` (batch),
and `ListOriginatedRoutes`. Routes are injected directly into `LocRib` under the synthetic
`LOCAL_ORIGIN_PEER` (`0.0.0.0`) key, bypassing import policy; export policy still applies
per peer. A single `propagate_to_all_peers` call after the batch completes means N routes
produce ~2 BGP UPDATE messages per peer regardless of N.

`WatchRoutes` and `WatchPeers` streaming RPCs are live on `RibService` and `PeerService`.
Snapshot-then-stream: subscribe to broadcast channel first (no race), send current state as
`CURRENT` events, send `END_INITIAL` sentinel, then stream live deltas. `broadcast::channel`
capacity 1024; slow subscribers receive `RecvError::Lagged` and must reconnect.

---

## 2026-06-09

### [ironbgpd] Advertise MultiProtocol(IPv4_UNICAST) capability
Added `Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)` to the session config.
Brings the OPEN into RFC 4760 compliance and causes GoBGP to send IPv4 routes via
MP_REACH_NLRI, exercising the MP code path against a real peer for the first time.
Also the mandatory first step before advertising IPv6 capability.

### [ironbgpd] Soft reconfiguration → export propagation
Added `DaemonState::set_import_default` and `set_export_default` methods that update the
relevant policy, call `reapply_import_policy`, and immediately propagate any Loc-RIB
changes to all established peers via `propagate_prefix`. Exposed as `SetImportDefault` /
`SetExportDefault` gRPC RPCs in the new `PolicyService`. Two soft-reconfig e2e tests
confirm the full chain (`e2e/tests/policy.rs`:
`soft_reconfig_import_accept_installs_route`,
`soft_reconfig_export_accept_propagates_to_sink`).

### [ironbgp] CLI tool (ironbgp crate)
Implemented as `ironbgp/` workspace member. Subcommands: `peer list`, `peer get`,
`route list [--peer]`, `route best`, `route candidates`, `policy set-import`,
`policy set-export`, `route originate`, `route withdraw`, `route list-originated`,
`watch routes [--peer]`, `watch peers`, and `dashboard` (live ratatui TUI). Global
`--address` flag + `IRONBGP_ADDRESS` env var select the daemon endpoint. `watch routes`
and `watch peers` stream events to stdout until Ctrl-C using `tokio::select!` on the
stream and `tokio::signal::ctrl_c()`.

### [ironbgpd] gRPC management API
`PeerService`, `RibService`, and `PolicyService` are live. Proto schema at
`proto/ironbgp/v1/management.proto`. See DAEMON.md for the full operational guide
and `grpcurl` examples; see CLI.md for the `ironbgp` CLI reference.

### [e2e] End-to-end test suite (Phase 5)
Both gobgpd and ironbgpd run as Linux containers on an isolated Docker bridge network
per test. BGP (port 179) is container-to-container — the macOS Docker Desktop TCP proxy
never touches it. Only ironbgpd's gRPC port is mapped to the host for
`IronbgpClient`.

20 tests passing across 4 files:
- `routes.rs` (6), `session.rs` (6), `outbound.rs` (4), `policy.rs` (4)

Outbound advertisement tests: `TwoPeerHarness` in `e2e/src/lib.rs`; four tests in
`e2e/tests/outbound.rs` cover: single prefix propagation, multi-prefix, withdrawal,
and management-API visibility.

Import/export-policy reject tests (RFC 8212): `Harness::new_rfc8212()` configures
ironbgpd with no policy on the peer; `TwoPeerHarness::new_no_export_policy()`
configures import-accept + no export. Four tests in `e2e/tests/policy.rs` prove both
directions.

### [e2e] GitHub Actions e2e workflow
Separate `e2e` job in `.github/workflows/ci.yml` on `ubuntu-latest` (Docker
pre-installed). Uses `docker/setup-buildx-action` + `docker/build-push-action` with
`type=gha` layer caching (separate scopes for `gobgpd` and `ironbgpd` images).
GoBGP image is a cache hit on repeat runs. `test` and `msrv` jobs now pass
`--exclude ironbgp-e2e` so the crate is not exercised without its required images.
A `.githooks/pre-push` hook (installed via `just install-hooks`) runs `just e2e`
locally before each push.

### [cross-cutting] try_send stall detection fixed
`propagate_prefix` now returns `bool`; a `false` return means the channel was full.
The three `DaemonState` event methods collect stalled peers into `self.stalled_peers`.
After each event, `run()` sends `SessionCommand::Stop` to each stalled session via a
retained `stop_senders` map (populated from a new `SessionHandle::stop_sender()`
method). The session re-establishes and `on_established` performs a fresh full-table
dump from a clean `AdjRibOut`, restoring a consistent peer view. Overflow is logged
at `ERROR`.

### [ironbgpd] Docker image
`e2e/Dockerfile.ironbgpd` is a multi-stage build: `rust:1.88-slim-bookworm` builder
(with `protobuf-compiler`), `debian:bookworm-slim` runtime (with `netcat-openbsd` for
HEALTHCHECK). Config file is bind-mounted at container start. gRPC port 51200 is
exposed and mapped dynamically by testcontainers. Built via `just e2e-images`.

### [ironbgp-rib] best-path proptests (Phase 2)
Step-by-step isolation proptests in `ironbgp-rib/src/best_path.rs::prop_tests`:
- `prop_select_best_winner_has_highest_local_pref` — winner LP ≥ all others (step 2)
- `prop_select_best_missing_local_pref_treated_as_100` — None → 100 default (step 2)
- `prop_select_best_winner_has_shortest_as_path` — winner len ≤ all others (step 4)
- `prop_select_best_winner_has_lowest_origin` — winner origin ≤ all others (step 5)
- `prop_select_best_winner_has_lowest_med` — winner MED ≤ all others, None=0 (step 6)
- `prop_select_best_ebgp_beats_ibgp` — eBGP beats iBGP even with lower peer IP (step 7)
- `prop_select_best_lower_peer_ip_wins_on_full_tie` — full-tie tiebreaker (step 10)
- `prop_select_best_non_empty_returns_some`, `prop_select_best_winner_is_in_candidates`
  (structural invariants)
- LocRib, AdjRibIn, and AdjRibOut structural proptests (insert/withdraw/consistency)

---

## 2026-06-08

### [ironbgpd] gRPC server reflection
`tonic-reflection` registered at startup. `grpcurl` now works without `--proto` flags;
`grpcurl -plaintext localhost:50051 list` discovers all services at runtime.

### [ironbgpd] IPv4 MP_REACH_NLRI / MP_UNREACH_NLRI handling
`handle_update` now processes `MP_UNREACH_NLRI` and `MP_REACH_NLRI` attributes for
AFI/SAFI=IPv4 unicast. Peers that send IPv4 withdrawals or announcements via the
multiprotocol attributes instead of the traditional fields are handled correctly.
Non-IPv4 AFI/SAFIs are logged at DEBUG and skipped.

### [ironbgp-client] Self-contained gRPC client library
`IronbgpClient::connect(addr)` — lazy channel construction; no async required.
`list_peers()`, `get_peer(addr)`, `get_best_route(prefix)`, `list_routes(peer_filter)`,
`list_candidates(prefix)`. `TryFrom` conversion layer with explicit error variants:
`InvalidAddress`, `UnknownEnumValue`, `BadExtendedCommunityLen`. Three error types:
`ConnectError`, `ClientError`, `ConvertError`. Optional `serde` feature flag on all
domain types.

---

## Earlier (undated / pre-2026-06-08)

### [cross-cutting] RFC_REQUIREMENTS.md
Download of relevant RFCs, requirement extraction, and compliance checking against each
module. `RFC_REQUIREMENTS.md` tracks every implemented RFC, its requirements, owning
module, implementation status, and verified-by test citations.

### [ironbgp-session] Message codec and FSM
- Message codec: OPEN, UPDATE, KEEPALIVE, NOTIFICATION, ROUTE-REFRESH
- NLRI parser: variable-length prefix encoding for IPv4 and IPv6
- MP_REACH_NLRI / MP_UNREACH_NLRI for multiprotocol routes
- 4-byte ASN capability — codec encoding/decoding, `AS_TRANS` substitution in FSM,
  `AS4_PATH` / `AS4_AGGREGATOR` handling
- Graceful Restart and Route Refresh capability — codec parsing and encoding
- BGP FSM: Idle → Connect → Active → OpenSent → OpenConfirm → Established
- Codec error logging in transport — `recv_message` errors surfaced via `tracing::warn!`
- **GoBGP interoperability validated (2026-05-31)** — full session lifecycle confirmed:
  OPEN negotiation, KEEPALIVE exchange, UPDATE announce and withdraw, session teardown
- **Outbound UPDATE send path (2026-06-01)** — `SessionHandle::update_sender()` returns
  a cloneable `mpsc::Sender<UpdateMessage>`. `wait_for_input()` wraps its `select!` in a
  `loop` with a lowest-priority arm that writes outbound UPDATEs directly to the TCP
  framer inline; write failures return `TcpFailed` to the FSM for clean recovery.

### [ironbgp-session] Panic safety in build_session_info
`build_session_info` now returns `Option<SessionInfo>`. The `on_open_confirm`
Keepalive arm uses `let...else`: on `None` it logs `tracing::error!`, resets the FSM
to Idle, and returns `[StopHoldTimer, StopKeepaliveTimer, CloseTcpConnection]` — the
same clean teardown as a normal failure, without panicking or leaving stale routes.
Covered by `test_keepalive_in_open_confirm_with_missing_peer_open_resets_to_idle`.

### [ironbgp-session] Transport layer mocking via BgpTransport trait
`BgpTransport` is a public trait (RPITIT + `+ Send` bounds) in `transport/mod.rs`.
`FramedBgpTransport` is the production impl wrapping `FramedRead`/`FramedWrite` over
TCP. `Session<T: BgpTransport>` is generic; `spawn()` stays non-generic.
`spawn_with<T: BgpTransport>` injects a pre-built transport (ungated — no
`#[cfg(test)]`) so production integrations can supply their own I/O layer.

### [ironbgp-session] Hold timer expiry — active FSM enforcement
The hold timer is fully implemented and wired. `wait_for_input` fires
`HoldTimerExpired` when `hold_deadline` elapses; `on_established` sends
`NOTIFICATION(HoldTimerExpired)`, stops timers, closes TCP, and emits
`SessionTerminated`. KEEPALIVE and UPDATE receipt call `reset_hold_if_active()`.

### [ironbgp-session] Codec proptests (Phase 1)
All four message types (OPEN, UPDATE, NOTIFICATION, KEEPALIVE, ROUTE-REFRESH) have
round-trip proptests at both the `BgpMessage::encode/decode` layer and the `BgpCodec`
framing layer. Full capabilities, path attributes, and all `NotificationError`
sub-families are exercised. `prop_decode_never_panics` covers both layers.

### [ironbgp-policy] Policy semantics proptests (Phase 3)
- `prop_policy_evaluation_is_deterministic`: same route state evaluated twice always
  produces the same decision.
- `prop_first_match_wins_accept_blocks_later_reject`: a route matched by term N
  (Accept) is never passed to term N+1 (catch-all Reject).
Also covers 8 action invariants (PrependAsPath, Add/Remove/SetCommunities,
SetLocalPref, AnyCondition, ActionSequence).

### [ironbgpd] TOML config, session spawning, RIB integration, structured logging
- TOML configuration: `local_as`, `bgp_id`, `hold_time`, per-peer `address`/`port`/`remote_as`
- Session spawning: one `transport::spawn()` task per configured peer, events multiplexed
  into a single channel
- RIB integration: `UpdateMessage` → `Route<Ipv4Addr>` conversion, `LocRib`
  insert/withdraw/peer-teardown
- Structured logging via `tracing` with `RUST_LOG` env-filter support
- **GoBGP interoperability validated (2026-05-31)**
- **Outbound advertisement path (2026-06-01)**

### [ironbgpd] Import policy + AdjRibIn + RFC 8212 defaults
`handle_update` evaluates a `Policy<Route<Ipv4Addr>>` per route before `LocRib::insert`;
routes that return `Reject` are dropped. Per-peer default action (`import_default =
"accept"` / `"reject"`) is configurable in TOML; eBGP peers default to `"reject"` (RFC
8212) when omitted, iBGP peers default to `"accept"`. `AdjRibIn` per-peer tables built
at startup and wired through `handle_update`. `reapply_import_policy` re-evaluates all
stored raw routes against a new policy.

### [ironbgpd] Panic safety in main event loop
All `expect()` calls in `run()` replaced with `let...else` + `tracing::error!` +
`continue`. Unknown peer IPs now log an error and skip the event rather than panicking
the daemon.

### [ironbgp-rib] Longest-prefix-match queries
`LocRib::best` now uses `RouteMap<A, (PeerId, Route<A>)>` (routemap 0.1.2) instead of
`HashMap`. `LocRib::longest_match(addr: A)` exposes O(log n) LPM for forwarding lookups.
Exact-prefix queries (`best`, `best_peer`) use the new `RouteMap::get` added in
routemap 0.1.2.

### [ironbgpd] Outbound advertisement path (full BGP speaker)
- `ExportDefault` config enum and per-peer `export_default` field
- Per-peer export policies evaluated via `propagate_prefix` before `AdjRibOut` insertion
- `prepare_outbound` applies eBGP attribute transforms: prepend local AS to `AS_PATH`,
  rewrite `NEXT_HOP` to local BGP ID, strip `LOCAL_PREF`
- `route_to_update` / `withdraw_msg` serialise `AdjRibOut` changes to wire-format
  `UpdateMessage`
- On `Established`: `AdjRibOut` reset, full-table dump to new peer
- On `RouteUpdate`: affected NLRIs propagated to all established peers
- On `Terminated`: snapshot-before-withdraw pattern propagates best-path changes;
  `AdjRibOut` reset for clean reconnect
- Idempotent: `propagate_prefix` compares new route against `AdjRibOut` and sends
  UPDATE/WITHDRAW only when advertised state actually changes

### [cross-cutting] Architecture overview document
`ARCHITECTURE.md` at the workspace root covers crate dependency graph, full inbound and
outbound route paths, session lifecycle events table, management plane lock split
rationale, BgpTransport trait seam, and key design invariants.

### [cross-cutting] CI pipeline
`.github/workflows/ci.yml` has five jobs: `test` (stable), `lint` (clippy + rustfmt,
stable), `msrv` (1.88), `docs` (stable, `-D warnings`), and `fuzz` (nightly, `just
fuzz-smoke`). A `Justfile` at the workspace root provides matching local recipes. All
jobs install `protoc`.

### [cross-cutting] cargo fuzz targets (Phase 4)
Two fuzz targets in `fuzz/fuzz_targets/`:
- `session_framing` — feeds raw `&[u8]` into `BgpCodec::decode`; if the framing layer
  accepts a frame, the round-trip encode/decode is also exercised.
- `session_message` — patches the 2-byte length field so `BgpMessage::decode` receives
  a self-consistent buffer, driving body-parsing for all five message types.

Seed corpus pre-populates valid KEEPALIVE, OPEN, NOTIFICATION, UPDATE, and ROUTE-REFRESH
examples. Both targets compile clean under nightly and ran ~3M executions / 16 seconds
with zero panics on first smoke run.

### [ironbgpd] FIB integration — partial (KernelFib, FibWriter, FibManager, DaemonOracle)
`KernelFib` (passive FIB tracker), `KernelOracle`, `FibWriter`
(`RTM_NEWROUTE` / `RTM_DELROUTE`), `DaemonOracle` (`NextHopOracle` impl),
`FibManager` (async write queue). `BestPathChange<Ipv4Addr>` is dispatched from
`on_route_update`, `set_import_default`, `on_terminated`, and
`withdraw_originated_routes`. IPv4 routes are installed into the kernel FIB on
best-path change.
