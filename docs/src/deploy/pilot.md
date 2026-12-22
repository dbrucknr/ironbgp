# Pilot: route origination beside an existing daemon

> **You'll need to know:** the [Operator's guide](../operator-guide.md), which installs,
> configures and runs the daemon, and [Set up Graceful Restart](graceful-restart.md).
> This page adds only what a pilot needs on top of them.

A **controller** pushes block and unblock routes to `ironbgpd` over the management API, and
one or more **receiving routers** discard the traffic. The pilot runs beside, and can be
rolled back to, an **incumbent daemon** (GoBGP). The steps: [describe the
deployment](#describe-the-deployment), pass [go/no-go](#gono-go), [configure](#configure-for-the-pilot),
[roll out](#roll-out) in phases, and know how to [roll back](#roll-back) first.

**This is not a qualification, and the rollback has not been rehearsed** ([#288]). Gates and their
status live in [PRODUCTION_READINESS.md][readiness], which wins where the two disagree.

Words used below:

- **verified**: a named test exercises that behaviour of `ironbgpd`, not the whole step and
  not against your router. **Not rehearsed**: nobody has run the step as written.
  **Unverified**: nothing in this repository backs the statement.
- **Block**: a route the controller wants enforced. It is judged per (router, prefix): the router
  holds the route *and* discards the traffic. Redundant speakers feeding one router don't stand
  in for a second router on another traffic path.
- **Missing block**: wanted, but not enforced at one router, even if the others have it.
  **Obsolete block**: still enforced at a router, but no longer wanted or past its expiry.
- **Recovery window**: from the failed part being healthy again to every router enforcing exactly
  the controller's desired set.

## Describe the deployment

Pass/fail limits can't be set until the deployment is described. Copy the two tables **outside
this repository**, answer every row, and keep the result private: real names, addresses, AS
numbers, router models and route counts don't belong here.

**Write `unknown` rather than a guess.** A test that needs an unknown value reports what it
measured, not a verdict. The parameter names are keys that issues and the lab use. A lab value is
where a test starts, not a recommendation.

### Parameters

| Parameter | Answer | Worth knowing |
|---|---|---|
| `families` | IPv4, IPv6 or both? | IPv6 over an IPv4 session needs `local_ipv6`, or `"preserve"` and an explicit next hop ([Services][services]) |
| `prefix_lengths` | Shortest, longest and distribution? | [RFC 7999] §3.3: longer than `/24` or `/48` is usually refused across AS boundaries. Lab: host routes and one covering `/24` |
| `direction` | Block by destination, by source, or both? | Source blocks need uRPF at the router, and a community and policy **of their own** ([RFC 5635] §4.1). Both uRPF modes can drop legitimate traffic (§4); check whether yours rejects a source whose route points at the discard. They must not leave the AS and should carry `NO_EXPORT` |
| `recognition` | By community, next hop, or both? If by next hop, is the discard address on the shared subnet ([RFC 4271] §5.1.3)? | An agreed community is preferred ([ADR-018]). The next hop the controller gives reaches an eBGP router only with `"preserve"`, and the subnet isn't checked ([#351]) |
| `well_known_communities` | `NO_EXPORT`, `NO_ADVERTISE`, `BLACKHOLE`? | A route the controller originates is **sent with them**, to eBGP and iBGP routers alike, and the router applies them ([RFC 1997] restricts routes *received* with one; *test* `an_originated_route_is_sent_with_its_well_known_community`). At the router, `NO_EXPORT` keeps the block inside its AS (or confederation), and `NO_ADVERTISE` also stops it passing the block to its own iBGP neighbours, so only that router uses it. A route ironbgpd *learned* with one stays contained, whatever its export policy removes. A receiver honours `65535:666` only if it agreed to on that session ([RFC 7999] §3.3) |
| `session_type`, `hop_count` | iBGP or eBGP? How many hops? GTSM? | eBGP sends at TTL 1 unless `ebgp_multihop` is set |
| `tcp_md5` | Authentication? | IPv4 sessions on Linux only ([#188]) |
| `timers` | Hold, keepalive and reconnect times the router uses? A required keepalive? What detection time for silent loss is acceptable? | Keepalive is a third of the negotiated hold time and can't be set apart |
| `graceful_restart` | Is the router a helper for each family? Does it accept our Restart Time, or cap it? Its stale timer, and when does each start? The "N" bit? Does it flush at reconnection when the Forwarding State bit is clear? | [The router side](graceful-restart.md#the-router-side) |
| `replay_hold` | How long does a full replay take at peak? Can the controller call `CompleteReplay`? | [The time budget](graceful-restart.md#the-time-budget) |
| `receivers` | Routers per speaker? | One slow router isn't to delay the others; not shown yet at real routers ([#285]) |
| `speakers` | How many? How does a withdrawal reach all of them? | Speakers don't coordinate: a block stays while **any** of them announces it |
| `routes` | Blocks in steady state and at peak? | No supported maximum is established. Measured so far: [PR-1] |
| `update_rate`, `burst_size` | Changes a second, sustained? The largest batch? | [PR-1] has measured loads |
| `attribute_sets_per_batch` | Can blocks share one next hop and community set? Does the router negotiate Extended Messages ([RFC 8654])? | UPDATEs are packed per attribute set, so sharing makes a full table much smaller on the wire. Lab: one set |
| `expiry` | Who ends a block, how precisely, and what if the controller is down then? | The API has no lifetime field: a block stays until withdrawn or the process ends |
| `reconciliation` | What does the controller read back, from the router too? How often? | [The reconcile loop][reconcile] |
| `block_latency`, `unblock_latency` | Targets, and at which percentile? Does changing a block in place count? | From the RPC being sent to the probes stopping (or returning). **Provisional** lab value: 5 s each. The latencies in [PR-1] end at the wire or the peer and have their own provisional targets |
| `management_exposure` | Is the controller on the speaker host, or remote? Who may write, who only read? Who reaches `/metrics` and `/readyz`? | [Secure it](../operator-guide.md#4-secure-it) |
| `router_software` | Software, version, discard mechanism? | Vendor software has been run as virtual routers only ([#287]) |
| `router_limits` | The maximum-prefix limit for this session, whether it counts other sources, and its action? | It must be above ours ([the limits](../operator-guide.md#the-api-driven-origination-profile)) |
| `speaker_host` | Does the host forward traffic? What resolves the blocks' next hop on it? Do those next hops forward, or discard, without this host? | Decides `fib_install`, and whether the Forwarding State bit is a true claim |

Lab-only values, all provisional: probes at 50 a second (so a latency resolves to 20 ms), headroom
of 2x each load figure, and memory growth under 5 % after warm-up in a 24-hour run.

### Failure policy

For each failure, `keep` or `remove` the blocks while it lasts, and three times in seconds. This is
`failure_policy`; its last column is `recovery_window` (the lab's provisional value is 30 s).

| Failure | Policy | Longest obsolete block | Longest missing block | Recovery window |
|---|---|---|---|---|
| Controller down | unknown | unknown | unknown | unknown |
| Speaker restart (planned) | unknown | unknown | unknown | unknown |
| Speaker crash or host loss | unknown | unknown | unknown | unknown |
| Router restart | unknown | unknown | unknown | unknown |
| Link failure | unknown | unknown | unknown | unknown |
| Management channel failure | unknown | unknown | unknown | unknown |

What happens today:

- **Controller down**: blocks stay, with no limit on how long an obsolete one does. A restarted
  controller converges through the reconcile loop (*test* `crates/ironbgpd/tests/reconcile.rs`).
- **Speaker restart, crash or host loss**: originated routes aren't restored. What the router
  keeps depends on both sides' settings:
  [What do you want to survive?](graceful-restart.md#what-do-you-want-to-survive).
- **Router restart**: it loses its table. The speaker dials again after `idle_hold_time` and sends
  everything.
- **Link failure, silent** (packets dropped, no event): the session survives only if a message
  arrives before the Hold Timer ends, and that timer may already be part-run. After it expires the
  router keeps the routes only where both sides set "N" ([RFC 8538] §4).
- **Link failure, visible** (interface down, TCP reset): the session can end at once. A Graceful
  Restart helper keeps the routes as stale, but may drop them early ([RFC 4724] §4.2);
  [FRR did when its interface went down](graceful-restart.md#the-router-side).
- **After either**, the session must return within the Restart Time **we** advertised. That doesn't
  limit how long the routes stay stale: our process didn't restart, so it sets the Forwarding State
  bit, and a block withdrawn during the outage can stay until End-of-RIB or the router's stale
  timer. Record how the loss was detected, whether "N" was exchanged, and the router's settings.
- **Management channel failure**: blocks stay but can't be changed. A call cut off may or may not
  have been applied, so reconcile.

Blocks that must survive a speaker restart without a gap need more than one speaker with the same
state: [ADR-019] claims no uninterrupted blocking.

## Go/no-go

Read each gate's current state at the link, not here.

| Gate | Why the pilot depends on it |
|---|---|
| [PR-1], full-table outbound | A large table works but isn't qualified |
| [PR-2], management plane | Certificates and client lists are read only at startup, so rotating one is a restart |
| [PR-3], shutdown | How long the router takes to read a Cease at full table isn't measured. A lost required task sends no NOTIFICATION ([#343]); kernel routes at a stop are proved only in-process ([#342]) |
| [PR-5], supervision | A dead session task is replaced, but some background tasks aren't watched yet, and failure injection on a deployed daemon is outstanding |
| [PR-6] and [#286], soak | The 24-hour run is outstanding |
| [PR-7], restart | Originated routes are lost, and no hardware router has been observed |
| [PR-8], compatibility | None is promised between versions. This page doesn't meet that gate |
| [PR-12], kernel routes | Only with `fib_install = true` |
| [PR-13], limit on originated routes | Off until set. Not shown at the pilot's router |
| Next hop at the router ([ADR-018]) | Shown at receiving FRR and BIRD, [not at your router][interop]. `GetExportStatus` shows what each peer was sent, not what it installed |
| [#277], block and unblock | Shown on a virtual FRR router, judged by traffic. Not at your router: that is #287 |
| [#287], the router | The critical scenarios have not run on its hardware |
| [#285], two speakers | [Rollback beside the incumbent](#beside-the-incumbent) relies on a block staying while either announces it |
| [#284], comparison with the incumbent | The shadow phase is a manual version of it |

Go only when each box is ticked; record who ticked it and when.

- [ ] Every row of the private description is answered, by the network team where it is about the
      router. A remaining `unknown` is accepted in writing, and there is none in `speakers`,
      `failure_policy` (speaker and router rows), `block_latency`, `unblock_latency`,
      `management_exposure`, `router_software` or `routes`.
- [ ] Every open gate above is closed, or accepted in writing with an owner and an expiry date
      ([evidence checklist][checklist]).
- [ ] Peak blocks < `max_originated_routes_v4`/`_v6` < the router's maximum-prefix limit, with
      headroom you chose, and memory **measured** at that count fits the host.
- [ ] At the pilot's router, or the same software, traffic to a test address has been seen to stop on a
      block and return on the unblock. If not, accept it in writing as part of [#287].
- [ ] The rollback has been rehearsed in a lab, under load, and the [record](#rehearsal-record)
      kept. **Not done.**
- [ ] With `forwarding_state_after_crash = "replay"`: the router's stale-route timer is finite, the
      crash-to-`CompleteReplay` time measured at peak fits inside it, and the controller orders its
      replay against live changes ([conditions](#crash-replay-conditions)). **Not done.**
- [ ] `ironbgpd check <config>` exits `0` on the pilot host, as the daemon's user.

## Configure for the pilot

Start from the [operator's guide's configuration](../operator-guide.md#the-api-driven-origination-profile),
which explains each setting, and add [mutual TLS](../operator-guide.md#the-management-api) if the
controller is remote. Review these even where you keep the value:

| Setting | For the pilot | Why |
|---|---|---|
| `shutdown_mode` | `"retain"` (owner decision, 2026-12-15) | Lifting blocks is the costly error, and `"withdraw"` lifts them all for every planned restart. The cost: a block withdrawn while the daemon is down stays until End-of-RIB, or until the Restart Time if it never returns |
| `forwarding_state_after_crash` | `"replay"` (owner decision, 2026-12-21). The default stays off | Off, the router drops the blocks as soon as the session returns after a crash, and they lapse until the controller's first update. `"replay"` keeps them through that, and its gate has passed on a virtual router ([#569]). It stores nothing itself: it is safe only because the controller replays, so it needs both [conditions below](#crash-replay-conditions) |
| `restarting` | `false` | `true` sets the Restart State bit on a first start too, which [RFC 4724] §4.2 forbids |
| `automatic_retry_limit` | `0`, **with a session-down alert** | [Below](#reconnecting) |
| `connect_retry_time` | 5 to 10 s | [Below](#reconnecting) |
| `advertisement_interval` | unset | A value delays a changed block by up to that long ([ADR-091]) |
| `selection_deferral_time` | `0` | It lengthens the gap after a restart |
| `shutdown_deadline` | above the time the router takes to read a Cease at full table | Not measured yet; the unit's `TimeoutStopSec` goes above it |
| `stale_route_time` | any | It covers routes learned **from** that peer, so it does nothing if the router sends none |
| Peers | in the file, not `AddPeer` | `AddPeer` can't set the hold time, reconnect timers, prefix limits, stale timer or multihop, and it answers before the peer is saved ([#182]) |

The Send Hold Timer closes a session to a router that stops reading after 8 minutes, or twice the
hold time if longer, and can't be set ([#205]). Decide whether that is acceptable.

On the router: a maximum-prefix limit whose action keeps the session, and an
[import filter](../operator-guide.md#on-the-router) for the agreed scope, lengths and community.

### Crash replay conditions

`"replay"` is used in the pilot only when both hold. Both are one box in the [go/no-go](#gono-go) list.

1. **A measured recovery budget inside the router's stale-route timer.** The timer must be finite:
   if ironbgpd never completes its replay, a router that never ends the timer keeps every stale block,
   withdrawn ones included, indefinitely. Measure the crash-to-`CompleteReplay` time at peak and check it against
   [the time budget](graceful-restart.md#the-time-budget).
2. **The controller orders its replay against live changes.** A replay that started before a
   withdrawal must not announce the withdrawn block again after it. ironbgpd can't tell an old
   replay's announcement from a new one, so this is the controller's job.

### Reconnecting

After a loss the daemon waits `idle_hold_time` (1 s, doubling to `max_idle_hold_time`, 60 s, for a
session that keeps failing), refuses the router's connections meanwhile, then dials ([ADR-023];
*test* `crates/ironbgp-session/tests/reconnect_timing.rs`).

**`automatic_retry_limit = 0`.** By default the daemon stops after the router has refused the
session ten times in a row with a Cease, for example during maintenance, and stays down until
`StartPeer`. With one router, that stops every block. `0` keeps trying, at most once every 60 s.
It departs from [RFC 4486] §4, which says an implementation "SHOULD impose an upper bound", so
**alert on the session being down**. The alternative is to keep `10` and alert on
`increase(ironbgp_session_automatic_restarts_stopped_total[10m]) > 0`: apart from the error log,
nothing else shows a stopped peer ([#667]).

**`connect_retry_time` of 5 to 10 s.** It paces only dials that fail. At the default, 120 s, one
dial into a rebooting router can leave blocks missing for two more minutes. It is also how long one
TCP handshake may take: 5 s leaves room for the SYN and two retransmissions (at about 1 s and 3 s,
[RFC 6298]), 10 s for a third. Timers have no jitter ([#206]), so two daemons restarted together
dial in step.

## Roll out

### Beside or in place

| | Beside (recommended) | In place |
|---|---|---|
| Router | A second neighbour for `ironbgpd`; the incumbent's stays. That the router accepts both from one AS is **unverified** | The incumbent's neighbour, address and AS are reused |
| Two speakers announce at once | Yes: the router selects among the routes it holds ([RFC 4271] §9.1), so a block stays while either announces it | No |
| Needs | The controller writes **and withdraws** at both | Nothing extra |
| Risk | A block withdrawn at only one stays enforced. Different next hops or communities make the router's choice matter | The switch, and the rollback, leave a gap |

### Phases

You set the owner, the duration and the limits of each phase from the private description.

| Phase | What runs | Move on when | Stop when |
|---|---|---|---|
| 0. Lab | The full rollback against a lab router, under your `routes` and `update_rate` | The record is kept, and the router enforced the desired set throughout, apart from windows within `recovery_window` | A longer window, or a missing block nobody can explain |
| 1. Shadow | `ironbgpd` beside the incumbent, the controller writing both. The router holds `ironbgpd`'s routes **without enforcing** them (how, on yours, is **unverified**) | Inventories match for the whole period, through at least one controller restart and one planned `ironbgpd` restart | A difference nobody can explain, or an alert |
| 2. Limited | `ironbgpd`'s routes enforced on one router or a limited scope; the incumbent still announces everything | Blocks and unblocks stay within their latency targets | A missing or obsolete block beyond `failure_policy`, or latency over target |
| 3. Wider | All routers, all blocks; the incumbent kept ready | You decide | As phase 2 |

### Check in each phase

- **Session**: `Established`, with a rising uptime. Compare uptime or
  `ironbgpd_bgp_sessions_established_total`, not just the state: a poll misses a short outage.
- **Inventory**, by prefix, next hop and every community: the controller's desired set against
  (1) `ListOriginatedRoutes`, through the [reconcile loop][reconcile]; (2) the incumbent's table;
  (3) what the router holds from each neighbour. **Only the third shows delivery.**
- **Health**: `/readyz` 200 without `degraded`. It doesn't wait for sessions or the replay.
- **Outbound**: `ironbgpd_bgp_outbound_pending_prefixes` and
  `ironbgpd_bgp_outbound_oldest_pending_seconds` return to 0 after each change.

Alerts: those of the [operator's guide](../operator-guide.md#metrics-and-alerts), and

- session state at the router, for both neighbours;
- any difference in the three-way inventory;
- enforcement latency, from probes: `ironbgpd` has no metric for it;
- `ironbgpd_sessions_held == 1` for longer than a replay takes;
- the event loop: `ironbgpd_state_lock_hold_seconds`, `ironbgpd_event_loop_batch_events`,
  `ironbgp_session_keepalive_lateness_seconds`;
- with `fib_install = true`, the kernel alerts of [Health and monitoring](health.md#alerts-to-start-from).

## Roll back

**Neither sequence has been rehearsed.** What `ironbgpd` does at each step is tested; the sequence,
the incumbent and the router are not.

**To stop blocking for good, call `RemovePeer` for the router first.** `shutdown_mode` is read only
at startup, so a daemon started with `"retain"` leaves its blocks at the router when it stops, and
editing the file doesn't change that. `RemovePeer` sends Cease / Peer De-configured, inside a Hard
Reset where "N" was exchanged, so the router flushes our routes ([ADR-024], [RFC 8538] §3.1). It
lasts until the next start: a peer in the file comes back, so disable the unit too.

### Beside the incumbent

Complete the incumbent **first**, then remove `ironbgpd`.

1. Freeze changes in the controller, or make sure it writes the incumbent too.
2. Replay the whole desired set to the incumbent and read its table back. They must be equal: a
   block only `ironbgpd` announces **goes missing** at step 5.
3. At the router, confirm the incumbent's neighbour holds every block, with the right next hop and
   communities, and that those routes are enforced or would be without `ironbgpd`'s.
4. Stop the controller writing to `ironbgpd`.
5. Call `RemovePeer` for the router. Check there that `ironbgpd`'s neighbour is down and holds
   nothing, and that every block is still enforced. If routes stay, clear the neighbour there, or
   wait for its restart timer.
6. Stop and disable the unit. Remove the neighbour at the router, or leave it down.
7. Verify: a probe to a blocked address is dropped, one to a control address isn't, and the
   controller's next pass against the incumbent finds nothing to do.

No block should go missing, because the router selects from the routes it still holds. Whether its
forwarding changes briefly as it switches is **unverified**. If you skip `RemovePeer` after a
`"retain"` start, the router keeps `ironbgpd`'s copies as stale, and a block withdrawn from both
speakers meanwhile stays enforced.

### In place

There is a gap. Prefer running beside.

1. Have the incumbent's configuration and the controller's replay ready.
2. Stop `ironbgpd`. With `"retain"`, a Graceful Restart router keeps the blocks as stale. With
   `"withdraw"`, or after `RemovePeer`, it drops them at once.
3. Start the incumbent on the same address, and replay the desired set to it.
4. Verify as above.

After a flush, every block is **missing** until the incumbent has started, connected and replayed;
nothing bounds that but your rehearsal. With `"retain"` they stay until the session returns, our
Restart Time ends or the stale timer fires. Whether the router flushes them when the incumbent
connects depends on the Forwarding State bit **it** sends, which is **unverified**.

### Rehearsal record

Keep: the `ironbgpd` commit and configuration; the incumbent's; the router's software and
configuration; block count and update rate; each step's start and end; for each (router, prefix),
the first and last time a block was missing or obsolete, **from probe and router timestamps**, not
from when someone looked; whether "N" was exchanged; and the exit status and log. It passes when
every window is within `recovery_window`.

## Planned restart and upgrade

Follow [Set up Graceful Restart](graceful-restart.md) and
[Upgrades and rollback](../operator-guide.md#upgrades-and-rollback). For the pilot, also:

1. Confirm the controller can replay and call `CompleteReplay` within the
   [time budget](graceful-restart.md#the-time-budget), and run `ironbgpd check` with the new binary.
2. Stop and start. The controller reconciles against the new `daemon_instance_id`, then calls
   `CompleteReplay` (verified: `crates/ironbgpd/tests/replay_gate.rs`, `restart.rs`,
   `shutdown.rs`).
3. At the router, compare what is enforced with the desired set. The gap at your router hasn't been
   measured: record it.

Where no gap is acceptable, restart one speaker while another announces the same blocks. How long a
block can be missing or linger in each mode: [PERSISTENCE.md][f-bit]. If `/readyz` gives a
`planned_restart_record_*` reason, [act on it](troubleshooting.md#degraded-start-after-a-planned-restart)
**before the next start**: a record that is "NOT tainted" can make that start blackhole traffic.

## Accepted for the pilot: recovery gaps

Owner decision, 2026-12-15. Reconnect damping isn't bounded to the time the router keeps our routes.
With one router nothing else carries the blocks, so they lapse whenever it flushes: a partition
longer than the hold time (the router doesn't send "N"), a crash or host loss it detects only when
the hold time ends, or a flapping link whose retries outlast the advertised Restart Time.

Each drill records the timeline at the router, with every delay labelled by its cause (damping,
ConnectRetry, handshake, replay, router installation): loss detected → retained or flushed → path
back → next dial → Established → desired table installed. A bounded retry policy is built only if a
drill shows that retry scheduling caused, or much lengthened, a lapse. The longest acceptable
restoration time comes from the drills: _not yet set_.

## What this page doesn't prove

It limits the cost of being wrong. It doesn't replace the gates' evidence, and a quiet pilot says
nothing about faults that didn't occur. Still owed by [#288]: the rehearsal under load, windows
measured at a real router, and each router behaviour marked **unverified**. Keep pilot results
private.

[readiness]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md
[checklist]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#production-candidate-evidence-checklist
[PR-1]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-1-bound-control-plane-stalls-under-production-load
[PR-2]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-2-secure-the-management-plane
[PR-3]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-3-implement-coordinated-startup-and-graceful-shutdown
[PR-5]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-5-supervise-required-background-tasks-and-expose-meaningful-readiness
[interop]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#interoperability-evidence-on-record
[PR-6]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-6-produce-sustained-churn-and-soak-evidence
[PR-7]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-7-define-persistence-and-restart-semantics-for-operator-mutations
[PR-8]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-8-define-compatibility-upgrade-and-rollback-contracts
[PR-12]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-12-do-not-advertise-what-the-host-does-not-forward
[PR-13]: https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#pr-13-refuse-originations-past-a-configured-limit-before-any-limit-removes-every-route
[services]: https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#services
[reconcile]: https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes
[f-bit]: https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#setting-the-f-bit-after-a-planned-restart-opt-in
[ADR-018]: https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit
[ADR-019]: https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-019--restart-of-the-speaker-a-replay-hold-and-a-bounded-measured-gap
[ADR-023]: https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-023--automatic-restarts-a-damped-idleholdtimer-bounded-per-rfc-4486-4
[ADR-024]: https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-024--removepeer-sends-cease--peer-de-configured-without-the-shutdown-message
[ADR-091]: https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends
[RFC 1997]: https://www.rfc-editor.org/rfc/rfc1997.html
[RFC 4271]: https://www.rfc-editor.org/rfc/rfc4271.html
[RFC 4486]: https://www.rfc-editor.org/rfc/rfc4486.html#section-4
[RFC 4724]: https://www.rfc-editor.org/rfc/rfc4724.html#section-4.2
[RFC 5635]: https://www.rfc-editor.org/rfc/rfc5635.html#section-4
[RFC 6298]: https://www.rfc-editor.org/rfc/rfc6298.html
[RFC 7999]: https://www.rfc-editor.org/rfc/rfc7999.html#section-3.3
[RFC 8538]: https://www.rfc-editor.org/rfc/rfc8538.html
[RFC 8654]: https://www.rfc-editor.org/rfc/rfc8654.html
[#182]: https://github.com/dbrucknr/ironbgp/issues/182
[#188]: https://github.com/dbrucknr/ironbgp/issues/188
[#205]: https://github.com/dbrucknr/ironbgp/issues/205
[#206]: https://github.com/dbrucknr/ironbgp/issues/206
[#277]: https://github.com/dbrucknr/ironbgp/issues/277
[#284]: https://github.com/dbrucknr/ironbgp/issues/284
[#285]: https://github.com/dbrucknr/ironbgp/issues/285
[#286]: https://github.com/dbrucknr/ironbgp/issues/286
[#287]: https://github.com/dbrucknr/ironbgp/issues/287
[#288]: https://github.com/dbrucknr/ironbgp/issues/288
[#342]: https://github.com/dbrucknr/ironbgp/issues/342
[#343]: https://github.com/dbrucknr/ironbgp/issues/343
[#351]: https://github.com/dbrucknr/ironbgp/issues/351
[#569]: https://github.com/dbrucknr/ironbgp/issues/569
[#667]: https://github.com/dbrucknr/ironbgp/issues/667
