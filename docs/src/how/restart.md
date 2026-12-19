# Restart and persistence

> **You'll need to know:** [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md),
> and the glossary entries for [Graceful Restart](../glossary.md#graceful-restart),
> [origination](../glossary.md#origination), [controller](../glossary.md#controller),
> [replay](../glossary.md#replay) and
> [Forwarding State bit](../glossary.md#forwarding-state-bit-f-bit).

**In short.** An ironbgpd restart keeps its configuration, the peers added
over the API and the stored policy changes. It does **not** keep the routes
it originates: a new process starts with an empty table, and the controller
sends the routes again. What the routers do with our routes in the meantime
depends on how the old process ended (a `withdraw` stop, a `retain` stop or
a crash), on Graceful Restart, and on whether the new process can claim
that its forwarding state was preserved (the F bit). Two opt-in settings let
it make that claim, each only on evidence: a record written by a planned stop,
or an intact on-disk copy of the routes it had originated. Without them, a
router following RFC 4724 drops our routes the moment the new session opens,
and gets them back as the replay arrives.

This page follows one process from its stop to the next one's End-of-RIB. To
set it up, read [Set up Graceful Restart](../deploy/graceful-restart.md).
The protocol rules behind each step, with the RFC text, are on
[Graceful Restart and End-of-RIB](../bgp/graceful-restart.md).

## What survives

| State | After a restart | Kept in |
|---|---|---|
| Configuration file | read again | the file |
| Peers added or removed with `AddPeer`, `RemovePeer` (not named in the config file) | restored | the sidecar, `dynamic_peers.toml` |
| `SetImportDefault`, `SetExportDefault`, `ClearStoredPolicy` | restored | the sidecar |
| Originated routes (`OriginateRoute(s)`) | **gone**: the table starts empty, `daemon_instance_id` changes, and the API reports them as `EPHEMERAL` | nowhere that is read back (see the store below) |
| Routes learned from peers, counters, sessions | rebuilt from the peers | |
| A peer held down by its maximum-prefix limit | released | |
| Kernel routes the previous process installed (`fib_install`) | **removed** at startup, before any session, and learned again | `fib_journal` names them |

The full matrix, one row per RPC with the restart test that checks it, is
[PERSISTENCE.md, Persistence matrix](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#persistence-matrix).
The sidecar's format, its atomic writes and `ironbgpd sidecar check | export |
restore` are in
[PERSISTENCE.md, The sidecar](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#the-sidecar).

**Why originated routes are not restored.** The controller owns them
([ADR-019](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-019--restart-of-the-speaker-a-replay-hold-and-a-bounded-measured-gap)).
Restoring them from disk would advertise routes that may have been withdrawn
while the daemon was down, and a controller that replays without reading back
first would never remove them. So the contract is: a new
`daemon_instance_id` means an empty table, and the controller replays.

## How a process ends

| | `withdraw` stop (default) | `retain` stop | Crash (SIGKILL, panic, power loss) |
|---|---|---|---|
| Trigger | SIGTERM or SIGINT | SIGTERM or SIGINT, `shutdown_mode = "retain"` | anything that skips the stop sequence |
| Graceful Restart peer with N | Hard Reset: drops our routes | Cease: keeps them stale | TCP closes: keeps them stale |
| Graceful Restart peer without N | Cease: drops our routes | **no NOTIFICATION**: keeps them stale | keeps them stale |
| Peer without Graceful Restart | Cease: drops our routes | Cease: drops our routes | drops our routes |
| Kernel routes we installed | removed before exit | left; the next start removes them | left; the next start removes them |
| Planned-restart record | none | written, if `forwarding_state_after_restart` is on and the stop completed | none |
| Exit status | 0, 1, or 3 when a peer did not confirm the withdrawal by the deadline | 0 or 1 | none |

"Graceful Restart peer" means our last OPEN listed families
(`graceful_restart_time > 0`) and the peer's carried the capability. The stop
sequence, its deadline and the exit statuses are on
[Supervision, health and shutdown](supervision.md) and in
[chapter 7 of the course](../learn/07-restart.md#stopping-withdraw-or-retain).
A second signal during a stop abandons it: the process exits at once with
status 1 and writes no record, and what each peer was sent depends on how far
the stop had got. The per-peer decision is the session's, from the OPENs it
exchanged
(`fn Fsm::stop_for_restart`,
[ADR-026](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-026--a-retain-shutdown-closes-a-graceful-restart-peer-without-n-with-no-notification)).

A router that kept our routes keeps them until the first of: the new session
opening with F = 0; our End-of-RIB (with F = 1); the Restart Time the
**stopped** process advertised running out before the session is back; the
router's own stale timer (RFC 8538 §4.1, suggested 180 s).

## What a start does, in order

1. **Reads the configuration and the sidecar.** A damaged or newer sidecar
   stops the start, leaving the file as it was.
2. **Takes the planned-restart record** (`planned_restart::take`), whatever
   the settings: removes it, flushes its directory, and believes it only if
   the removal succeeded, it says `state = planned`, and it is no older than
   the Restart Time this configuration advertises. A record that cannot be
   removed is tainted so no later start believes it, and this start reports
   `planned_restart_record_stuck`
   ([ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
3. **Reads the originated-route store**, with `forwarding_state_after_crash =
   "store"` (`set_up_originated_store`); with any other value, removes any
   store at the path, so a later start cannot believe a stale one. See
   [The originated-route store](#the-originated-route-store).
4. **Binds** the management API, the BGP listeners and the health and metrics
   listeners, and, with `fib_install`, **removes the kernel routes**
   `fib_journal` names. A failure here exits before any session is attempted.
5. **Holds the sessions**, if `replay_timeout > 0`: no peer is dialled and an
   incoming connection is closed without an OPEN, until the controller calls
   `CompleteReplay` or the timeout passes. Otherwise starts them now
   (`replay::start_initial`).

Steps 2 and 3 decide the F bit of every first OPEN this process sends, before
any session exists.

## The first OPEN: R and F

Graceful Restart has to be on (`graceful_restart_time > 0`) for either bit to
mean anything; with 0 ironbgpd lists no family and the router keeps nothing.

**R** ("I have restarted, don't wait for my End-of-RIB") is set on the first
OPEN to each peer when this start counts as a restart, until this process has
had an Established session with that peer (`fn first_open_restart`). A start
counts as a restart when it finds the restart marker (`[daemon]
restart_marker`, required whenever `graceful_restart_time > 0`), which the first start
creates durably before any session and nothing removes: after a clean stop
and after a crash alike, however the replay hold ends. `restarting = true`
forces it. On a first start R is clear (RFC 4724 §4.1 and §4.2, #531). If the
marker cannot be read, created or flushed, R is clear as a fallback, the start
warns, and `/readyz` reports `restart_detection_unavailable`. R is decided
apart from F: a first start in `"replay"` mode can have F = 1 with R = 0.

**F** ("my forwarding state was preserved") on the first OPEN to each peer
(`fn first_open_forwarding`,
[`gr_local.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr_local.rs)):

| Previous process | Settings | F |
|---|---|---|
| any | neither opt-in setting | 0 |
| `retain` stop that completed, record believed | `forwarding_state_after_restart` | **1** |
| `withdraw` stop, crash, abandoned stop, or a record not believed | `forwarding_state_after_restart` only | 0 |
| any (stop or crash), store read intact | `forwarding_state_after_crash = "store"` | **1** |
| any, store missing, damaged, unreadable or invalidated | `forwarding_state_after_crash = "store"` only | 0 |
| any, `CompleteReplay` released the hold before any session | `forwarding_state_after_crash = "replay"` | **1** |
| any, the replay timeout released the hold | `forwarding_state_after_crash = "replay"` only | 0 |

F is set when either setting has its evidence. Every later OPEN to a peer this
process has already been Established with has F = 1 and R = 0: the process
kept running, so nothing it held was lost (RFC 8538 §4, "both BGP speakers
SHOULD set their Forwarding State bit to 1").

Validation (`ironbgpd check` and startup) refuses either setting unless
`graceful_restart_time > 0`, `replay_timeout` is above zero and below the
advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`.
`fib_install = false` is what makes the claim true: such a speaker forwards
nothing itself, so the forwarding its routes direct happens at the router, and
its restart does not touch it. The replay hold and End-of-RIB ordering below
are what make it safe.

### What F = 1 claims

RFC 4724 §4.1 lets F be set "only if the forwarding state has indeed been
preserved", or where configuration allows it, and suggests exactly one use of
that allowance: "set the Forwarding State bit to 1 after a planned restart,
and to 0 in all other cases". `forwarding_state_after_restart` is that
sentence (ADR-027).

`forwarding_state_after_crash = "store"` goes further and rests on a definition
([ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store)).
For a speaker that installs nothing, its forwarding state for the routes it
advertised is the set of routes it had originated. **Preserved** means: that
set, every route a peer could have been sent, was on stable storage, and the
new process read all of it back, intact, before any session existed. It holds
that set as stale until its own route selection, which for originated routes
is the controller's replay, ends with `CompleteReplay`; then the stale part is
dropped and End-of-RIB is sent. Anything less is not preservation.

F = 1 does **not** mean the new process sends the old routes. It means "keep
what you have from me until my End-of-RIB". The routes the router ends up with
are exactly what the controller replays.

## The replay hold and End-of-RIB

With `replay_timeout > 0` the new process holds every session until the
controller calls `CompleteReplay`, or the timeout passes
([PERSISTENCE.md, Holding sessions until the controller has replayed](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#holding-sessions-until-the-controller-has-replayed)):

- A controller reads `daemon_instance_id` (from `ListOriginatedRoutes`),
  replays its whole set, and calls `CompleteReplay` with that id. The sessions
  start, and each initial update already holds the replay.
- **At the timeout** the sessions start with whatever has been replayed so
  far, possibly nothing. The rest is advertised as it arrives.
- **End-of-RIB waits for `CompleteReplay` either way**, on every session, for
  both families, however late it comes, and follows every route accepted
  before the call
  ([ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions)).
  This is the invariant that makes F = 1 safe: a router keeping our routes
  until End-of-RIB removes exactly what the controller did not replay, never
  a block it has yet to send.
- A controller that never calls `CompleteReplay` gets no End-of-RIB from this
  process. A router that kept our routes then keeps them until its stale timer
  removes them. The state is loud: a WARN at the timeout,
  `ironbgpd_replay_timeouts_total`, `ironbgpd_replay_incomplete` = 1, and
  `replay_incomplete` as a degraded reason on `/readyz`.
- The hold does not stop the router's clock. The Restart Time the stopped
  process advertised counts from the stop, so downtime plus the hold plus
  reconnection must fit inside it, or the router deletes everything it kept
  before the session returns.

With `replay_timeout = 0` nothing waits for a controller: End-of-RIB follows
the initial walk of whatever is in the table, and neither F setting is
allowed.

## Three restarts, end to end

ironbgpd originates routes for a controller and sends them to one router that
supports Graceful Restart, over a session with N exchanged.
`graceful_restart_time = 300`, `restart_marker` set, `replay_timeout = 60`,
`fib_install = false`.

### Default: no opt-in setting

```text
 controller        ironbgpd (old → new)                router
     │   SIGTERM ─▶ withdraw stop: Hard Reset ──────▶ drops our routes   ◀─ gap starts
     │              exit 0
     │              start; hold sessions
     │◀── ListOriginatedRoutes (new instance id)
     │─── OriginateRoutes ─▶ (table filled)
     │─── CompleteReplay ──▶ sessions start
     │                      OPEN (F = 0) ──────────▶
     │                      UPDATEs ───────────────▶ routes back       ◀─ gap ends
     │                      End-of-RIB ────────────▶
```

With `retain` instead of `withdraw`, the router keeps the routes stale while
the daemon is down, but the new OPEN has F = 0, so it removes them at once and
the gap is as long as the initial update takes. A crash behaves the same.

### Planned restart with `forwarding_state_after_restart`

```text
 controller        ironbgpd (old → new)                router
     │   SIGTERM ─▶ retain stop: Cease (N exchanged) ▶ keeps our routes, stale
     │              write the planned-restart record
     │              exit 0
     │              start: take the record (believed); hold sessions
     │─── replay ─────────▶
     │─── CompleteReplay ──▶ sessions start
     │                      OPEN (F = 1) ──────────▶ keeps the stale routes
     │                      UPDATEs ───────────────▶ each replaces its stale copy
     │                      End-of-RIB ────────────▶ removes what is still stale:
     │                                               blocks withdrawn meanwhile
```

No wanted route is missing at any point, provided the session is back within
the Restart Time and End-of-RIB arrives before the router's stale timer. A
block the controller withdrew while the daemon was down lingers until our
End-of-RIB instead of until the reconnection. That trade, with its bounds, is
measured in
[PERSISTENCE.md, Setting the F bit after a planned restart](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#setting-the-f-bit-after-a-planned-restart-opt-in).

### Crash with `forwarding_state_after_crash = "store"`

```text
 controller        ironbgpd (old → new)                router
     │─── OriginateRoutes ─▶ write + fdatasync to the store, then apply
     │                      UPDATEs ───────────────▶
     │                      SIGKILL: no NOTIFICATION
     │                      TCP closes ────────────▶ keeps our routes, stale
     │                      start: read the store, intact; mark it stale;
     │                      hold sessions
     │─── replay ─────────▶ (written to the store as well)
     │─── CompleteReplay ──▶ drop the stale part of the store; sessions start
     │                      OPEN (F = 1) ──────────▶ keeps the stale routes
     │                      UPDATEs, End-of-RIB ───▶ as for a planned restart
```

A crash looks to the router exactly like the planned restart above. The
stored routes are never sent: the router already has them.

### Crash with `forwarding_state_after_crash = "replay"`

The same claim on configuration alone (RFC 4724 §4.1, "Unless allowed via
configuration"; ADR-073's amendment, option 2, #569). Nothing is written to
disk. The claim rests on what a Graceful Restart router relies on when it sees
F = 1: the whole current set before End-of-RIB, which ADR-062 guarantees by
never sending End-of-RIB without `CompleteReplay`, and its own stale timer
(RFC 8538 §4.1) if End-of-RIB never comes.

```text
 controller        ironbgpd (old → new)                router
     │─── OriginateRoutes ─▶ apply
     │                      UPDATEs ───────────────▶
     │                      SIGKILL: no NOTIFICATION
     │                      TCP closes ────────────▶ keeps our routes, stale
     │                      start: hold sessions
     │─── replay ─────────▶ apply
     │─── CompleteReplay ──▶ sessions start
     │                      OPEN (F = 1) ──────────▶ keeps the stale routes
     │                      UPDATEs, End-of-RIB ───▶ as for a planned restart
```

The bit depends on how the hold ended, which the sessions cannot know when
they are spawned: they are spawned with F = 0 and given F = 1 just before
they start, if `CompleteReplay` released them. If the replay timeout releases
them instead, F stays 0 for every session of the process, a peer added later
included, and the router removes what it kept as the session returns; End-of-RIB
still waits for `CompleteReplay`. The worst case is the store's: a block the
controller withdrew while the daemon was down stays at the router until our
End-of-RIB, or until the router's stale timer if the controller never calls
`CompleteReplay`.

## The originated-route store

`crates/ironbgpd/src/originated_store.rs`, at
`[daemon] originated_route_store` (default: the configuration file's path with
`.originated` appended). Only with `forwarding_state_after_crash = "store"`
(or `true`); any other value removes a store left at the path:

- **Never short of the table.** Every accepted origination is appended and
  flushed (`fdatasync`) **before** it is applied; every withdrawal **after**.
  Whatever cuts a request off, the store holds every route the table does,
  and perhaps more. A refused request writes nothing.
- **Checked on read.** Records carry a CRC-32. A start believes the file only
  if every record is good. A record cut short at the very end is an append a
  crash interrupted before its flush, so before it was applied: it is dropped
  and the rest believed. Damage anywhere else moves the file to
  `<path>.corrupt`; F = 0 and `originated_store_corrupt`.
- **A failed write does not refuse the change.** Blocks matter more than the
  claim: the store is invalidated (emptied, then removed), stays off for this
  process, and the next start has F = 0. This process reports
  `originated_store_failed`.
- **A start that read it intact** marks everything in it as stale;
  `CompleteReplay` compacts the store without the stale part. It is also
  compacted as it grows. Size its disk for about twice the originated table.

Measured at 2.9M IPv4 /24s on an NVMe workstation disk: about 9 ms per
10,000-route batch to write, 162 MB on disk, 0.47 s to read back at start
(ADR-073, Measured).

- **A new store is confirmed before it is believed** (#501): only once every
  configured peer has had a session with the process that began it. Until then
  the next start has F = 0
  ([PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#store-or-true-on-the-evidence-of-a-durable-store)).

## What is not claimed

- **No continuity without the opt-ins.** By default a restart is a withdrawal
  and re-announcement at a router following RFC 4724, bounded by how long the
  initial update takes. ADR-019 states this as the contract.
- **A record that can be neither removed nor tainted** (a read-only
  filesystem, a file the daemon neither owns nor can write) can be believed
  by a later start. The start reports it, and an operator must delete the
  record before the next start (ADR-027, The accepted limitation).
- **The F-bit claim is about this speaker**, not about the next hops the
  routes name. Where the advertised next hops are this host, or a block's
  meaning depends on anything that runs only with the daemon, the claim is
  false and no check here can detect it (ADR-027).
- **Routers differ.** GoBGP 4.5.0 kept stale routes until End-of-RIB with
  F = 0; nothing here relies on that. What each router does:
  [Set up Graceful Restart](../deploy/graceful-restart.md#the-router-side).
- **Kernel routes are not kept across a restart.** Startup removes them (log:
  `removing stale BGP routes v4=… v6=…`), so F = 1 is refused with
  `fib_install = true` ([#314](https://github.com/dbrucknr/ironbgp/issues/314)).

## Where it is tested

| Behaviour | Test |
|---|---|
| What survives a SIGKILL restart, row by row | [`tests/restart.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/restart.rs) (`originated_routes_are_lost_and_the_instance_id_changes`, `dynamic_peer_changes_survive_a_restart`, `an_acknowledged_restriction_survives_a_restart`, `a_max_prefix_latch_is_cleared_by_a_restart`) |
| The controller's reconcile loop, including a restart mid-pass | [`tests/reconcile.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/reconcile.rs) (`a_restart_in_the_middle_of_a_pass_is_seen`) |
| The replay hold and End-of-RIB ordering | [`tests/replay_gate.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/replay_gate.rs) (`a_replay_slower_than_the_timeout_gets_its_end_of_rib_from_complete_replay`, `without_complete_replay_end_of_rib_is_never_sent`, `a_replay_completed_for_an_earlier_process_releases_nothing`) |
| What each stop sends to each kind of peer, and exit status 3 | [`tests/shutdown.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/shutdown.rs) |
| F after a planned stop, and everything that is not one | [`tests/forwarding_state_after_restart.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_restart.rs) (`a_crash_after_a_planned_restart_claims_nothing`, `a_record_that_cannot_be_removed_is_not_reused_once_tainted`, `a_record_older_than_the_restart_time_claims_nothing`) |
| F after a crash, and every store outcome | [`tests/forwarding_state_after_crash.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_crash.rs); the store itself in `crates/ironbgpd/src/originated_store_tests.rs` |
| F after a crash by configuration (`"replay"`): the replay first, the timeout first, a controller gone mid-replay, refused without `replay_timeout` | [`tests/forwarding_state_after_crash_replay.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_crash_replay.rs); the commands each session is given in `crates/ironbgpd/src/daemon/replay_forwarding_tests.rs` |
| At a GoBGP peer: retained routes, partial replay, Restart Time expiry while held | [`tests/gr_restart_gobgp.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/gr_restart_gobgp.rs) |
| At GoBGP in Docker: a `retain` stop with and without N | [`tools/ironbgp-e2e/tests/graceful_restart_phase2.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/graceful_restart_phase2.rs) |
| At BIRD: planned restart, crash, setting off | [`tools/ironbgp-e2e/tests/forwarding_state_bird.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/forwarding_state_bird.rs) |

## Sources

- [crates/ironbgpd/PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md):
  the persistence matrix, the reconcile loop, the replay hold, both F-bit
  settings, the sidecar, backup and restore.
- [DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md):
  ADR-019 (the replay hold), ADR-026 (`retain`), ADR-027 (F after a planned
  restart), ADR-062 (End-of-RIB waits for `CompleteReplay`), ADR-073 (F after
  a crash).
- [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md): the protocol,
  with the RFC text.
- [Learn ironbgp, chapter 7](../learn/07-restart.md) and
  [Lab 3: Restarts](../learn/labs/03-restarts.md).
