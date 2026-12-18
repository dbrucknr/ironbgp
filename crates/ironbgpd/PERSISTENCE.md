# What survives an ironbgpd restart

The config file is the source of truth at startup, except for what a sidecar next to it records:

- **dynamic peers** (`AddPeer`, `RemovePeer`), and
- **policy changes** (`SetImportDefault`, `SetExportDefault`).

Everything else is lost when the process ends, however it ends. **Originated routes are not
preserved across a restart**, neither by ironbgpd nor, as far as ironbgpd can promise, by
its peers.

- [Persistence matrix](#persistence-matrix)
- [Stored policy changes](#stored-policy-changes)
- [Why it is this way](#why-it-is-this-way)
- [Reconciling originated routes](#reconciling-originated-routes)
- [Graceful Restart does not preserve originated routes](#graceful-restart-does-not-preserve-originated-routes)
- [Holding sessions until the controller has replayed](#holding-sessions-until-the-controller-has-replayed)
- [The sidecar](#the-sidecar)
- [Back up and restore](#back-up-and-restore)

## Persistence matrix

Every mutating RPC, what its response reports in `persistence`, and what the next start does.
"Restart tests" run the real binary, kill it with SIGKILL and start it again
([`tests/restart.rs`](tests/restart.rs)).

| RPC | Reports | After a restart | Restart test |
|---|---|---|---|
| `AddPeer`, address not in the config file | `DURABLE` (not confirmed) | the peer is back, with the settings `AddPeer` gave | `dynamic_peer_changes_survive_a_restart` |
| `AddPeer`, address in the config file | `EPHEMERAL` | the config file's settings apply | same |
| `RemovePeer`, dynamic peer | `DURABLE` (not confirmed) | stays removed, and its stored policy changes are gone | same |
| `RemovePeer`, peer in the config file | `EPHEMERAL` | **the peer returns**, with its stored policy changes | same, and `removing_a_static_peer_keeps_its_stored_restriction` |
| `SetImportDefault` | `DURABLE` (saved before the reply) | the change is in force from the start | `an_acknowledged_restriction_survives_a_restart` |
| `SetExportDefault` | `DURABLE` (saved before the reply) | the same | same, and `a_config_file_restriction_added_later_wins_over_a_stored_permission` |
| `ClearStoredPolicy` | `DURABLE` (saved before the reply) | stays cleared | `an_acknowledged_restriction_survives_a_restart` |
| `SoftReset` | `NONE` | nothing to keep | |
| `StartPeer` | `EPHEMERAL` | the release of a held-down session | A restarted daemon starts every session anyway |
| `CompleteReplay` | `EPHEMERAL` | sessions are held again (with `replay_timeout`) | `a_replay_completed_for_an_earlier_process_releases_nothing` ([`tests/replay_gate.rs`](tests/replay_gate.rs)) |
| `OriginateRoute` | `EPHEMERAL` | **not originated** (with `forwarding_state_after_crash`, written to the originated-route store first, as evidence for the F bit only: see below) | `originated_routes_are_lost_and_the_instance_id_changes` |
| `OriginateRoutes` | `EPHEMERAL` | **not originated** | same |
| `WithdrawOriginatedRoute` | `EPHEMERAL` | nothing is originated either way | same |
| `WithdrawOriginatedRoutes` | `EPHEMERAL` | nothing is originated either way | same |

Not RPCs, but runtime state an operator may rely on: a peer held down by a maximum-prefix limit is
**not** held after a restart (`a_max_prefix_latch_is_cleared_by_a_restart`). Received routes,
counters and sessions are rebuilt from the peers.

**`AddPeer` and `RemovePeer` are not confirmed.** They answer before the daemon has applied them
([#182](https://github.com/dbrucknr/ironbgp/issues/182)). If the sidecar then cannot be
written, the change is in effect but will be undone by a restart. The only signs are an `ERROR`
log line naming the peer and the counter `ironbgpd_sidecar_write_failures_total`. Alert on that
counter. Policy changes are different: the call fails if they cannot be saved.

**Removing a peer the config file names does not last, by design.** The config file remains the
record of those peers. The response says `EPHEMERAL` and the daemon logs a warning. To remove such
a peer for good, take it out of the config file.

## Stored policy changes

`SetImportDefault` and `SetExportDefault` are written to the sidecar **before the call succeeds**,
and are in force before any session starts.

- **A write that fails, fails the call** with `INTERNAL`, and neither the running policy nor the
  file changes. If the directory is read-only, policy cannot be changed at runtime at all, not
  even to tighten it.
- **A client that gives up does not stop a change half way.** A call abandoned before the write
  starts (a deadline passed while it waited for an earlier change, say) changes nothing. Once the
  write has started, the daemon saves and applies the whole change, and later changes wait for it.
  The client cannot tell which happened: read `ListStoredPolicies` before assuming either.
- **The listing never shows half a change.** `ListStoredPolicies` waits for a write in progress,
  then lists what the sidecar holds and the daemon uses; a write that fails changes neither. It can
  therefore take as long as the writes ahead of it. `RemovePeer` answers before it is applied
  ([#182](https://github.com/dbrucknr/ironbgp/issues/182)), so a dynamic peer's entries leave
  the listing only once its removal has been saved, which can be after `ListPeers` has stopped
  showing the peer: poll the listing itself.
- **A stored change overrides the peer's definition**: its entry in the config file or, for a peer
  the file does not name, what `AddPeer` gave.
- **If the definition has changed since the change was stored, reject wins** over accept. The
  daemon warns at startup, and `ListStoredPolicies` marks it. The comparison is with the value at
  the time of storing, after RFC 8212's rule for an unset value, so a config edit that is later
  taken back leaves the stored change in force again. Call the RPC again to record a new
  baseline, or clear it.
- **Per address family.** `SetImportDefault` sets IPv4 and IPv6 together, while the config file
  can set them apart (`import_default_v6`). The rule above is applied to each family, so one
  stored change can be in force as accept for IPv4 and reject for IPv6. `export_default` is one
  setting for both.
- **Inspect and clear** with `ListStoredPolicies` and `ClearStoredPolicy`
  (`ironbgp policy list`, `ironbgp policy clear <ADDRESS> import|export`). Clearing returns
  the peer to its definition.
- **Removing a dynamic peer removes its stored policy**, in the same write. A peer the config
  file names **keeps** it when removed at runtime, because that removal does not last and the
  peer must not come back without its restriction. `AddPeer` for an address with a stored change
  applies it, by the same rule, and logs it.
- A stored change for a peer that nothing defines any more (deleted from the config file) is kept,
  warned about at startup, and applies if the peer is defined again.

Only the default action is stored. RFC 9234 role terms and RPKI rejection come before it, and an
authorized RFC 7999 blackhole is honored instead of import policy, as before.

## Why it is this way

- **Policy changes are saved** because a restart must not silently undo a restriction an operator
  was told had been made. The cost: runtime policy can now differ from the config file. The
  startup warnings and `policy list` show where.
- **Originated routes are not saved.** A saved route would be advertised again at startup even if
  whoever asked for it has since stopped wanting it, and a stale originated route can do harm
  (a blackhole for traffic that should now flow, for example). The cost is that after a restart
  nothing is originated until a controller sends it again.
- **Dynamic peers are saved**, because a session that silently disappears at restart is hard to
  notice.
- **The config file wins** over a saved *peer* with the same address. Such an entry stays in the
  sidecar, is logged at startup, and takes effect again if the peer is later deleted from the
  config file.
- **The saved peers are validated with the file's**, by the same rules, before anything is
  started (`ironbgpd check` shows the verdict without starting). A saved peer that
  breaks a rule stops the start, and the error says it came from the sidecar.
  A peer named in both is not an error: see the first point.
- **A sidecar that cannot be used stops the start.** Running without it would silently drop peers
  and restrictions. The cost is availability: a damaged file needs an operator.

## Reconciling originated routes

For a controller that keeps a desired set of originated routes. The loop is level-triggered: it
compares what the daemon holds with what is wanted, so it recovers from a restart, from changes it
did not see and from calls whose outcome it never learned. It assumes **it is the only writer** of
originated routes: another writer's routes are withdrawn as extras.

Run a pass periodically and after any error:

1. Read the whole inventory with `ListOriginatedRoutes`, and note `daemon_instance_id`.
2. Compare it with the desired set (below). Originate what is missing or different, withdraw what
   is extra. If there is nothing to do, the pass is complete.
3. Read the inventory again. The pass is complete only if it matches the desired set **and**
   `daemon_instance_id` is the one from step 1. Otherwise start again.
4. If the daemon may be [holding its sessions](#holding-sessions-until-the-controller-has-replayed),
   call `CompleteReplay` with that `daemon_instance_id`. It is safe after every completed pass.
   `FAILED_PRECONDITION` means the daemon has restarted since: start again.

Send the `daemon_instance_id` from step 1 with every change as `expect_daemon_instance_id`
(ADR-100). A daemon that has restarted since then refuses it, with `FAILED_PRECONDITION` and the
detail `WrongDaemonInstance`, and applies nothing: start again at once. Without it the change
succeeds on the new process, and the loss of every other route shows only in step 3 or in the
next pass.

After a timeout or a lost connection, **assume nothing**: the change may or may not have been made,
and a late request may still be applied. Read again; convergence comes from repeating the loop.

**What to compare.** The prefix in the daemon's spelling, with host bits cleared
(`10.1.2.3/8` is `10.0.0.0/8`), and every attribute a request can set:

| Attribute | Note |
|---|---|
| `next_hop` | compare as addresses. For IPv6, `""` and `::` mean this speaker and the inventory returns none |
| `origin` | |
| `communities`, `large_communities`, `extended_communities` | returned in the order given |
| `local_pref`, `med` | absent and 0 are different |

**The inventory** holds both address families and returns each route as originated, whether or not
it is the best path for its prefix. Read it a page at a time (`page_size`, `next_page_token`) for
large tables; `ironbgp-client`'s `originated_routes()` does, and starts again if the daemon
restarts between pages. With a page size, the daemon also ends a page before its routes pass 3 MiB
encoded, so large attribute sets do not push a page over a client's message limit: follow
`next_page_token` rather than counting routes. A route larger than 3 MiB is returned alone. One
accepted close to the daemon's 4 MiB request limit lists as slightly more than 4 MiB, gRPC's
default receive limit; `ironbgp-client` accepts 8 MiB, and other clients need to raise theirs to
read it. Tested with 30,000 routes carrying 40 communities each, with 2,500 carrying 600 each, and
with single routes near the request limit. No supported maximum has been established.

**`daemon_instance_id`** is constant while a daemon process lives and different after every
restart. Compare it for equality only. It detects a restart; it is not enough on its own, which is
why the loop compares the inventory.

**The inventory and a successful call are not evidence that a peer has the routes.** On Linux a
route whose next hop does not resolve in
[`next_hop_table`](README.md#kernel-routing-tables) is held and listed, but not advertised.
Check at the peers, and allow for the daemon's pacing: a *replacement* of a route already advertised to an
external peer can wait up to 30 seconds (MinRouteAdvertisementInterval, RFC 4271 §9.2.1.1).
Withdrawals are not delayed. ironbgpd also sends no `MULTI_EXIT_DISC` to external peers,
whatever was set.

**At the limit** (`max_originated_routes_v4`/`_v6`, ADR-093) an origination that would pass it
is refused whole with `RESOURCE_EXHAUSTED`, and nothing of it is applied; withdrawals are always
accepted, so withdraw before originating. The limit is compared with what this process has
originated, which is nothing at a start: the originated-route store is never put back in the
table, so a limit lowered below the previous table does not stop a start, but the part of a replay
that passes it is refused. Those blocks are not in place. Don't call `CompleteReplay` while part
of the set is refused, unless the peers are meant to drop it: End-of-RIB removes what was not
replayed.

**Also replay what else is not saved**, and check `ListPeers` for dynamic peers you added, since a
failed write for those is not reported to the caller.

[`tests/reconcile.rs`](tests/reconcile.rs) runs this loop against the real daemon and checks a
peer's received routes: replacement, withdrawal, changes made behind its back, a lost response,
and a restart in the middle of a pass.

## Graceful Restart does not preserve originated routes

**Do not rely on Graceful Restart to carry originated routes across a daemon restart.** With
`graceful_restart_time > 0` a peer holds them as stale while the daemon is down, for at most that
long, and what happens when the session returns depends on the peer:

1. The new process's first OPEN to each peer has the Forwarding State (F) bit **clear**, because
   startup removes the kernel routes of the previous run, and a stop on SIGTERM removed them
   already unless `shutdown_mode = "retain"`. The exception is opt-in:
   [`forwarding_state_after_restart`](#setting-the-f-bit-after-a-planned-restart-opt-in), after a
   planned restart, and [`forwarding_state_after_crash`](#setting-the-f-bit-after-a-crash-opt-in),
   after any restart with an intact originated-route store (`"store"`) or whose controller
   completed its replay before any session (`"replay"`).
2. [RFC 4724 §4.2](https://www.rfc-editor.org/rfc/rfc4724#section-4.2) then has the peer
   "immediately remove all the stale routes" as soon as the session is re-established. RFC 8538 §4
   relies on the same rule: with the bit clear "the relevant routes will be flushed".
3. ironbgpd sends its initial update, which holds no originated routes yet, and End-of-RIB
   (required even when there is nothing to send).
4. The controller replays, and the peers learn the routes again.

Observed:

| Peer | Session re-established, End-of-RIB held back | How |
|---|---|---|
| BIRD 2.0.12 | routes removed **at once** | by hand, one run, `selection_deferral_time = 15` |
| GoBGP 4.5.0 | routes **kept** until End-of-RIB; it does not read the F bit | `gobgp_keeps_retained_routes_until_end_of_rib` |

FRR and hardware routers were not observed. In both runs the peer retained the routes while the
daemon was down.

So **holding End-of-RIB back does not preserve routes** with a peer that follows RFC 4724, though
it happens to with GoBGP 4.5.0. `selection_deferral_time` is not a way to wait for a controller: it
delays the initial update, not the F bit, and ends as soon as the peers' own End-of-RIB markers
arrive.

At a GoBGP peer, [`tests/gr_restart_gobgp.rs`](tests/gr_restart_gobgp.rs) shows: with no
controller the routes are gone after reconnection; a partial replay leaves exactly the replayed
routes; a full replay restores them; and if the daemon is away longer than the restart time the
routes go without waiting for it.

## Holding sessions until the controller has replayed

Optional, and **off by default**. Without it, everything above is unchanged.

```toml
[daemon]
graceful_restart_time = 300
restart_marker        = "/var/lib/ironbgpd/restart-marker"
replay_timeout        = 60
```

With `replay_timeout` above zero, ironbgpd starts as usual (management API, BGP listeners,
metrics) but **dials no peer and accepts no BGP session** until a controller calls
`CompleteReplay`, or the timeout passes:

1. The daemon logs `holding BGP sessions` with its `daemon_instance_id`. Peers show as idle. A
   connection from a peer is closed without an OPEN (RFC 4271 §8.2.2: in Idle the state machine
   "refuses all incoming BGP connections for this peer").
2. The controller reads the instance ID, originates its whole set and checks it, as in the
   [reconcile loop](#reconciling-originated-routes).
3. It calls `CompleteReplay(daemon_instance_id)`. The sessions start, and each first update
   already holds what was replayed.

| `CompleteReplay` outcome | Meaning |
|---|---|
| `RELEASED` | this call started the sessions |
| `ALREADY_RELEASED` | an earlier call had |
| `TIMED_OUT` | the timeout had: the sessions carry what was replayed, without End-of-RIB; the first such call sends End-of-RIB |
| `NOT_ENABLED` | `replay_timeout` is 0 |

An ID from another process is refused with `FAILED_PRECONDITION`, and an empty one with
`INVALID_ARGUMENT`; neither releases anything. It changes state: with mutual TLS it needs
[write access](README.md#securing-the-management-api), like any other mutating call.

**On timeout** the sessions start with whatever has been originated by then, possibly nothing,
**but without End-of-RIB**. The rest of the replay is advertised as it arrives. End-of-RIB is
sent on every session only once the controller calls `CompleteReplay`, however late (ADR-062 in
[`DECISIONS.md`](../../DECISIONS.md)): End-of-RIB tells a Graceful Restart peer the initial update
is complete, and the peer then removes every route still stale (RFC 4724 §4.2), so sent early it
would remove every block the controller had yet to replay. It follows every route accepted before
the call, however far behind a slow peer is, so the controller may call `CompleteReplay` as soon as
its last `OriginateRoutes` returns; changes made after the call may go after End-of-RIB. The timeout is an alert and a deadline
for starting the sessions within the peers' Restart Time, not a signal that the table is complete.

The daemon logs a warning and counts `ironbgpd_replay_timeouts_total`. The gauge
`ironbgpd_sessions_held` is 1 while holding; `ironbgpd_replay_incomplete` is 1 from the start
until `CompleteReplay` (End-of-RIB is withheld while it is), and
`ironbgpd_replay_incomplete_seconds` says for how long. After the timeout `/readyz` reports
`replay_incomplete` as degraded until the call. The timeout does not depend on the management
server.

**If no controller ever calls `CompleteReplay`** (a legacy or misconfigured one), the process never
sends End-of-RIB. That is the defined, safe behaviour: a peer that retained our routes keeps them
stale until its own stale timer (RFC 8538 §4.1: mandatory, suggested default 180 s, may be
disabled) or the session ends, so this speaker lifts no block; a block withdrawn while the daemon
was down can linger as long. It is visible in the metrics and on `/readyz` as above. To end it,
call `CompleteReplay` (any gRPC client can, with the `daemon_instance_id` from
`ListOriginatedRoutes`), or, for a deployment with no controller, run with `replay_timeout = 0`,
which waits for no replay and sends End-of-RIB after the initial update of whatever is there.

Details:

- The timeout starts when the daemon is ready to take `CompleteReplay`, and happens once per
  process. Nothing holds sessions again until the next start.
- Peers added while holding are held too. Peer changes made before `CompleteReplay` are applied
  before it. A peer removed while holding is not started.
- `/readyz` answers 200 while sessions are held. Do not make readiness or health wait for the
  release elsewhere: a controller that waits for a ready daemon would then never replay.
- `selection_deferral_time`, if set, starts counting when the sessions start, not when the daemon
  does. It delays the first update after the session is up, and so lengthens the gap in step 2 of
  the next list.
- A release before this setting existed ignores it and starts sessions at once.

### What it does for a Graceful Restart peer

It **preserves no forwarding state and claims none**: the Graceful Restart capability is the same
as without it, with the F bit clear on the first OPEN, unless
[`forwarding_state_after_restart`](#setting-the-f-bit-after-a-planned-restart-opt-in) is on and
the restart was planned. What changes is the order of events at a
peer that retained the routes:

1. While the daemon is down **and while it holds**, there is no session, so the peer keeps what it
   retained.
2. The session returns. A peer following RFC 4724 §4.2 removes the stale routes, and the first
   update, which follows at once, brings back what was replayed. **There is still a removal**; it
   is as short as the first update takes, not as long as the replay. If the timeout started the
   session, what was not yet replayed stays missing until the controller sends it.
3. With F set (a planned restart with the setting below), the peer instead keeps the stale routes
   until our End-of-RIB, which waits for `CompleteReplay` even after a timeout, so a slow replay
   lifts no block the controller then replays.

**The Restart Time still runs while the daemon holds.** RFC 4724 §4.2: "If the session does not get
re-established within the "Restart Time" that the peer advertised previously, the Receiving Speaker
MUST delete all the stale routes from the peer that it is retaining." That value is the
`graceful_restart_time` of the process that stopped. So the routes are retained only if

> time down + time held + time to establish < `graceful_restart_time`

where time held is at most `replay_timeout`. Choose `replay_timeout` well below
`graceful_restart_time` less the longest downtime you expect. ironbgpd warns at startup if
`replay_timeout` is not even less than `graceful_restart_time`; it cannot know the downtime.
`graceful_restart_time` is at most 4095. A peer may bound retention further with its own timers.
With `graceful_restart_time = 0` nothing is retained, and holding only avoids advertising a
partial set.

### What it costs

- Until the release, **nothing is routed through this daemon's sessions**: no routes are sent or
  received, so none learned from a peer is installed in the kernel.
- **The host is without its learned kernel routes for the whole hold.** The routes the previous
  run installed stay while the daemon is down, but on Linux startup removes those its journal
  records (see [Routes the daemon did not add](README.md#routes-the-daemon-did-not-add))
  **before** it holds any session. The routes learned from peers are therefore missing from
  startup until the sessions are up and have been received again: up to `replay_timeout` longer
  than without holding. Meanwhile traffic for those destinations follows another route the host
  has, or has none. `selection_deferral_time`, if set, lengthens this: the learned routes are
  not selected or installed until it releases (RFC 4724 §4.1, ADR-089). The removal and the gap are read from the code; no test restarts a daemon that has
  installed routes. What the hold does with kernel installs from a first start is covered by
  [`replay_fib.rs`](../../tools/ironbgp-e2e/tests/replay_fib.rs).
- If a peer did **not** see the old session close (power loss, a partition), RFC 4724 §4.2 has it
  learn of the restart from the new connection, which holding delays. Its Hold Timer may expire
  first. It then keeps the routes only if both sides set the RFC 8538 "N" bit, which ironbgpd
  does when `graceful_restart_time > 0` (RFC 8538 §4).
- A peer removed while holding is not started, also after release, and gets no NOTIFICATION:
  there is no session, and none is opened to notify it. If it retained our routes, the peer may
  keep them until the Restart Time ironbgpd advertised before the restart expires, or an
  applicable receiver-side retention limit removes them earlier. `RemovePeer` does not confirm
  that the receiving router flushed them; where earlier revocation is required, remove or
  disable the neighbour at that router and check its RIB and FIB there. See ADR-019 in
  [`DECISIONS.md`](../../DECISIONS.md).

### What was observed

| Peer | While held | After `CompleteReplay` | How |
|---|---|---|---|
| GoBGP 4.5.0, called by ironbgpd | routes retained, still marked stale, also after a partial replay | holds exactly what was replayed | `held_sessions_leave_retained_routes_until_the_replay` |
| GoBGP 4.5.0, also dialling in | the same; its connections closed without an OPEN | the same | `held_sessions_refuse_a_dialling_peer_which_keeps_its_routes` |
| BIRD 2.0.12, both ways | routes retained, its graceful restart still active, while its own connections were refused | removed at once and the two replayed routes added 41 ms later; the third stayed gone | by hand on Linux, one run, three routes on loopback |

At GoBGP, [`tests/gr_restart_gobgp.rs`](tests/gr_restart_gobgp.rs) also shows the timeout with no
controller (the session back, no End-of-RIB until `CompleteReplay`, then the retained routes
gone) and a hold outlasting the Restart Time (routes gone while still held).
[`tests/replay_gate.rs`](tests/replay_gate.rs) checks what a peer is sent, including a replay paced
to outlast the timeout and no End-of-RIB without `CompleteReplay`;
[`tests/forwarding_state_after_restart.rs`](tests/forwarding_state_after_restart.rs) checks it
with F set after a planned restart. FRR and hardware routers were not observed. GoBGP 4.12.0
(the version the e2e image pins) removes retained routes at the OPEN when F is clear, as RFC 4724
§4.2 says, unlike the 4.5.0 recorded above.

### Setting the F bit after a planned restart (opt-in)

Off by default. ADR-027 in [`DECISIONS.md`](../../DECISIONS.md) has the RFC reasoning, its
weaknesses, and the open questions.

```toml
[daemon]
fib_install                    = false
graceful_restart_time          = 300
restart_marker                 = "/var/lib/ironbgpd/restart-marker"
replay_timeout                 = 60
shutdown_mode                  = "retain"
forwarding_state_after_restart = true
```

With it, the first OPEN to each peer after a **planned restart** sets the Forwarding State bit for
IPv4 and IPv6 unicast. A router following RFC 4724 §4.2 then keeps the blocks it retained until
our End-of-RIB, instead of removing them as the session returns, and the replay hold makes
End-of-RIB follow the replayed set:

1. SIGTERM with `shutdown_mode = "retain"`: the router keeps our blocks stale (with "N" exchanged,
   through the Cease; without, because no NOTIFICATION is sent). The stop writes the record:
   `[daemon] planned_restart_record`, by default `<config file>.planned-restart`.
2. The next start removes that file before any session exists, and holds the sessions.
3. The controller replays and calls `CompleteReplay`. The session's first OPEN has F set; the
   router keeps the stale blocks, replaces each as its UPDATE arrives, and at End-of-RIB removes
   those still stale: the blocks the controller did not replay. If the replay outlasts
   `replay_timeout`, the session starts at the timeout with what was replayed, and End-of-RIB
   still waits for `CompleteReplay` (ADR-062): the router keeps the rest stale meanwhile, up to
   its stale timer.

**What counts as planned.** Only a stop on SIGTERM or SIGINT that ran its shutdown with
`retain` and the setting on. After a crash, a kill, a second signal, a `withdraw` stop or a stop
with the setting off there is no record, F is clear, and the router flushes at reconnection as
before (RFC 4724 §4.1: "set the Forwarding State bit to 1 after a planned restart, and to 0 in all
other cases"). A record is used by one start only; every start removes it, the setting on or off.
If it cannot be written, the next start counts as unplanned.

**A record that cannot be removed** does not stop the daemon. The start clears F before any
OPEN, runs as a cold start, and reports `planned_restart_record_stuck` as degraded on `/readyz`
and in `ironbgpd_health_degraded` for as long as it runs. The detail names the path, the error
and what was done to the record. A record that a start could not remove is evidence for no later
start, so that start taints it without needing the directory: it rewrites the file in place to
`state = untrusted`, or failing that sets its modification time to the epoch. Reuse is
prevented when either the removal or the taint succeeds. Only a record
holding `state = planned` (written only by the stop) and no older than the advertised Restart Time
is believed. Past that time the router has deleted the stale routes anyway (RFC 4724 §4.2).

**Nothing at the record's path is followed, and its removal is flushed.** A symlink (or a
directory, or anything that is not a regular file) at the record's path is not a record: it is
left untouched, the start clears F and reports `planned_restart_record_not_a_file`, and
`ironbgpd check` warns. The taint opens the file with `O_NOFOLLOW` and acts only through a
descriptor confirmed to be a regular file, so a symlink's target is never truncated or backdated.
After removing a record, the start flushes its directory before believing it, so a power loss
cannot bring it back. If that flush fails, F is cleared and `planned_restart_record_not_durable`
is reported.

**The accepted limitation** (ADR-027). Suppose neither removal nor taint works: a read-only
filesystem, or a file the daemon neither owns nor can write. The detail then says "NOT tainted",
and a later start that can remove the record within the Restart Time believes it and sets F = 1
wrongly. That can cause a **temporary forwarding blackhole**: the router keeps the routes of the
process in between as if forwarding had been preserved. The Restart Time bounds only how long the
record is accepted. The disruption lasts until our updates replace the stale routes, until
End-of-RIB, or until the router's stale-route timer, which RFC 4724 makes optional and RFC 8538
lets an operator disable. An operator must act: delete the record before the next start. F = 0
makes the router remove the routes it kept (RFC 4724 §4.2), so blocking can lapse until the
replay arrives, as in any restart without the setting.

**Where the record goes.** The daemon's user must be able to create and remove files in the
record's directory. A configuration directory owned by root (often `/etc/ironbgpd/`) does not
allow that for a daemon running as another user, so set `planned_restart_record` to a path in a
directory the daemon owns, such as `/var/lib/ironbgpd/planned-restart`. If the directory cannot
be written while the setting is on, the setting cannot work, and the daemon says so when it
starts rather than after a restart:

- `ironbgpd check` and startup print a warning on the record's path;
- startup tries the directory (it creates and removes the record's temporary file), logs a WARN
  if that fails, and reports `planned_restart_record_unwritable` as degraded on `/readyz` and in
  `ironbgpd_health_degraded{reason="planned_restart_record_unwritable"}`.

The daemon still starts and stays ready, and behaves as with the setting off. This is a warning
and not a refusal on purpose. Failing to record only costs the restart gap the setting exists to
remove: F is cleared, which is RFC 4724's default. Refusing to start would instead withdraw
everything the daemon originates. A record path that is also the configuration file, the
sidecar or the FIB journal, or whose temporary file is one of them or theirs, **is** refused,
whatever the setting, since every start removes the record. Paths are compared resolved, so
`..`, a relative path or a symlinked directory does not hide a collision.

**Refused** at startup and by `ironbgpd check`, one error each, unless: `graceful_restart_time
> 0`; `replay_timeout > 0` and below the advertised Restart Time; `fib_install = false`;
`shutdown_mode = "retain"`. Also check what no validation can: that the advertised next hops
forward without this host, and that the router is a Graceful Restart helper that reads the bit.

**This assumes the router flushes when F is clear**, as RFC 4724 §4.2 requires. GoBGP 4.5.0
keeping routes until End-of-RIB with F clear (above) is not relied on.

**The cost:** a block the controller withdrew while the daemon was down stays at the router,
stale, until End-of-RIB, instead of until the session returns. Bounds, with `R` the time until the
session is back (downtime, startup, the hold, connect and establishment), `E` the time from
Established to End-of-RIB, `U` to a block's UPDATE, `RT` the Restart Time the stopped process
advertised (or the router's lower cap) and `ST` the router's stale timer:

| | Planned, setting on | Setting off, or a crash | `withdraw` |
|---|---|---|---|
| Longest a wanted block is missing | 0 if `R < RT` and `R + E < ST`; else from `min(RT, ST)` to `R + U` | about `U`, from `R` (from `RT` if `R ≥ RT`) | from the stop to `R + U` |
| Longest a withdrawn block lingers | `min(R + E, ST)` if `R < RT`, else `min(RT, ST)` | `min(R, RT, ST)` | 0 |

Measured on 2026-12-04, BIRD 3.4.1 as the router, under the shared bench lock (load average
0.4–4.4):

| Run | Setting, stop | Wanted blocks missing | Withdrawn block gone after the stop |
|---|---|---|---|
| e2e, 3 blocks, 2 s down (`forwarding_state_bird`) | on, planned | never: BIRD logged no removal | 2.50 s (End-of-RIB) |
| | off, planned | removed at reconnection, back after 0.21 ms (BIRD's log) | 2.48 s (the flush) |
| | on, crash | removed at reconnection, back after 0.25 ms | 2.48 s (the flush) |
| Same, 20 runs each, load average 32–42, daemon image built from `main` | on, planned | never: F received set in 20 of 20 runs, no removal logged | 2.90–3.33 s, median 3.12 s |
| | off, planned | F received clear in 20 of 20 runs; removed and back within 5.5 ms by BIRD's log in 18; no removal logged in 2 (the updates arrived before BIRD's prune) | 2.85–3.15 s, median 3.03 s |
| | on, crash | F received clear in 20 of 20 runs; removed and back within 1.9 ms in 17; no removal logged in 3 | 2.83–3.16 s, median 2.98 s |
| `capacity`, 3M, 1 receiver, 2 runs each | on, planned | never: minimum 3,000,000 | not measured (bounded by `R + E`; process start to full was 9.7 and 10.3 s) |
| | off, planned (`retain`) | to 0, short of 3M for 6.63 and 8.25 s | not measured |

At three blocks `E` is a few milliseconds, so the withdrawn block goes at End-of-RIB almost as soon
as the flush would have removed it. At 3M the difference is the dump, about 5 s here.

### Setting the F bit after a crash (opt-in)

Off by default. ADR-073 in [`DECISIONS.md`](../../DECISIONS.md) and its amendment have the RFC
reasoning. Two modes, both refused without `graceful_restart_time > 0`, `replay_timeout > 0` and
below the advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`.

#### `"replay"`: by configuration

```toml
[daemon]
fib_install                  = false
graceful_restart_time        = 300
restart_marker               = "/var/lib/ironbgpd/restart-marker"
replay_timeout               = 60
shutdown_mode                = "retain"
forwarding_state_after_crash = "replay"
```

RFC 4724 §4.1 lets configuration allow the bit ("Unless allowed via configuration"). With this
mode the first OPEN to each peer sets F for IPv4 and IPv6 unicast after any restart, a crash
included, provided the controller's `CompleteReplay` released the replay hold before any
session started. Nothing is written to disk.

What makes the claim safe is what a Graceful Restart peer relies on when it sees F = 1 (ADR-073's
amendment):

- **The complete set before End-of-RIB.** The sessions start only after `CompleteReplay`, so each
  session's initial update is the whole replay, and its End-of-RIB follows it (ADR-062). The
  peer's End-of-RIB sweep (RFC 4724 §4.2) removes exactly what the controller did not replay.
- **The peer's stale timer,** which RFC 8538 §4.1 makes mandatory, if End-of-RIB never comes.

| How the replay hold ended | F of every first OPEN | End-of-RIB |
|---|---|---|
| `CompleteReplay` before the timeout | 1 | after the initial update |
| The timeout (log: WARN `their first OPENs clear the Forwarding State bit`) | 0, for the life of the process, a peer added later included | withheld until a `CompleteReplay` (ADR-062) |

**The worst case,** the same as an intact store's: a route the controller withdrew while the
daemon was down stays at the peer until our End-of-RIB, or until the peer's stale timer if the
controller never calls `CompleteReplay` (ADR-062 decision 4). RFC 8538 §4.1 lets a router
disable its stale timer, so this mode is safe only where the receiving router's stale timer is
enabled and finite: verify it, and record the value, for each deployment.

#### `"store"` (or `true`): on the evidence of a durable store

```toml
[daemon]
fib_install                 = false
graceful_restart_time       = 300
restart_marker              = "/var/lib/ironbgpd/restart-marker"
replay_timeout              = 60
shutdown_mode               = "retain"
forwarding_state_after_crash = "store"
# originated_route_store    = "/var/lib/ironbgpd/originated"   # default: <config>.originated
```

ADR-073's amendment retires this mode once `"replay"` has been shown in the restart lab (#569).
With it, every origination and withdrawal the API accepts is appended to the
**originated-route store** and flushed to disk: an origination before it is applied, a
withdrawal after, so the store never lacks a route the daemon originates. A start reads the store
before any session; if every record is intact and the store is confirmed (below), the first
OPEN to each peer sets F for IPv4 and IPv6 unicast, whether the previous process was stopped or
killed. That is the evidence RFC 4724 §4.1 asks for: the routes this speaker had originated, all
of them, survived the restart.

**A new store is confirmed before it is believed** (#501). A start that finds no store, or one
it cannot believe, begins a new one, which holds none of the routes a peer may still retain from
an earlier process. The new store is marked unconfirmed, and becomes confirmed once every
configured peer has had a session with this process: its first OPEN cleared F, so the peer
removed what it retained (RFC 4724 §4.2). Log: INFO `the originated-route store is confirmed`.
Until then, a crash or a start that fails (a port in use, say) leaves a store the next start
does not believe. A session whose first OPEN set F because of a planned restart
(`forwarding_state_after_restart`) tells the peer nothing, and does not confirm it. A configured
peer that never comes up keeps it unconfirmed for the life of the process.

What it does **not** do: the stored routes are not originated again and are not sent to any
peer. The controller replays as always (the table is empty to it, `daemon_instance_id` changes,
responses still say `EPHEMERAL`), and End-of-RIB waits for `CompleteReplay` (ADR-062). At a
Graceful Restart router that kept our routes, the replay replaces them and End-of-RIB removes
what the replay left out: a block withdrawn while the daemon was down lasts until then, or until
the router's stale timer if `CompleteReplay` never comes.

| At start | F | Log, `/readyz` |
|---|---|---|
| Store read intact and confirmed (a torn last record, an append a crash cut short, is dropped) | 1 | INFO `read intact` |
| Store read intact, not confirmed: the start that began it ended before every peer had a session | 0 | WARN `did not believe the store before it` |
| No store (first start, or one removed) | 0 | WARN `there is no originated-route store` |
| A record damaged | 0 | ERROR; `originated_store_corrupt`; the file is kept at `<path>.corrupt` |
| Unreadable, or not a regular file (a symlink is not followed) | 0 | ERROR; `originated_store_unusable` |
| A write failed in the previous process (it invalidated the store) | 0 | as no store, plus the previous process's `originated_store_failed` |

A failed write (a full disk) does not refuse the change: the store is invalidated, so the next
start claims nothing, and stays off for this process. With any other value of the setting (off,
or `"replay"`), each start removes a store at the path, so turning `"store"` on later cannot
reuse a stale one. `CompleteReplay`
compacts the store to the current routes; it is also compacted as it grows. Size its disk for
about twice the originated table.

## The sidecar

`dynamic_peers.toml`, beside the config file. It holds dynamic peers (with any TCP MD5 password
in clear text; see [the permission notes](README.md#tcp-md5-authentication-rfc-2385)) and stored
policy changes.

```toml
version = 1

[[peers]]
address = "192.0.2.1"
port = 179
remote_as = 65001

[[policy]]
address = "192.0.2.1"
direction = "export"
action = "reject"
base_ipv4 = "accept"
base_ipv6 = "accept"
```

- **Atomic and flushed writes.** A new file is written and flushed, renamed over the old one,
  and the directory is flushed. After a crash or power loss the file holds the old state or the
  new. A write reported as failed is undone. A leftover `dynamic_peers.tmp` from an interrupted
  write is ignored and replaced.
- **Format versions.** Version 2 is current: it adds the peer key `advertisement_interval`
  (ADR-091). A file is written as version 2 only when a dynamic peer sets that key, and as
  version 1 otherwise, so a rollback to a build that reads only version 1 is refused (as
  newer) only when it would lose the setting. The unversioned format of earlier releases is
  still read and becomes version 1 or 2 at the next write.
- **Going back to an earlier release loses stored policy.** Earlier releases ignore the `version`
  key and `[[policy]]`, so they run **without the stored restrictions**, and their next write
  deletes them. Put restrictions you cannot lose into the config file before a rollback.
- **Startup fails** if the file exists but cannot be read, is not TOML, is empty or has no
  `peers` list, has a version newer than the daemon reads, has an unknown key, has an entry that
  is not a valid peer or policy, or has two entries for one thing. The file is left as it was, and
  the error never quotes it. Earlier releases started without the affected peers instead, so a
  file they tolerated can stop this one: fix the entry it names, restore a backup, or move the
  file aside to start with nothing saved.
- **No file** means nothing saved.
- Do not edit it while the daemon runs.

## Back up and restore

The state to keep is the **config file and the sidecar**.

```bash
ironbgpd sidecar check /etc/ironbgp/config.toml
```

```bash
ironbgpd sidecar export /etc/ironbgp/config.toml /var/backups/dynamic_peers.toml
```

```bash
ironbgpd sidecar restore /etc/ironbgp/config.toml /var/backups/dynamic_peers.toml
```

- `check` reports the format, the saved peers and the stored policy changes, or why startup would
  refuse the file. It changes nothing.
- `export` writes a mode-0600 copy in the current format. It refuses to overwrite a file and is
  safe while the daemon runs. The copy holds the passwords.
- `restore` checks the backup, then replaces the sidecar, even a damaged one. **Stop the daemon
  first:** a running one does not load what was restored. Restoring an old backup also restores
  its policy, which may be looser than what is saved now.

The commands read and write files only; there is no RPC for them, because the file holds
passwords. Run them as the daemon's user, or `restore` leaves a sidecar the daemon cannot read.
