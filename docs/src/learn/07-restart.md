# 7. Restart and persistence

> **You'll need to know:** [chapter 2, the session](02-session.md) and
> [chapter 6, originating routes through the API](06-api-origination.md), and the glossary entries for
> [Graceful Restart](../glossary.md#graceful-restart),
> [End-of-RIB](../glossary.md#end-of-rib) and
> [NOTIFICATION](../glossary.md#notification).

**TL;DR**

1. Graceful Restart lets a router keep ironbgpd's routes, marked stale, while ironbgpd is away; End-of-RIB says "everything is re-sent".
2. ironbgpd keeps no originated routes across its own restart: the controller replays them, and two opt-in settings decide whether the router may keep its copy meanwhile.
3. `shutdown_mode` chooses what a stop tells the router: `withdraw` takes the signs down, `retain` leaves them up; a `withdraw` stop that cannot confirm the router heard exits with status 3.

**What you'll be able to do after this**

- Say what a router does with ironbgpd's routes when the session drops, when it comes back, and when End-of-RIB arrives, citing RFC 4724 §4.2.
- Predict the Forwarding State bit of ironbgpd's first OPEN after a start, from its configuration and how the previous process stopped.
- Predict what each `shutdown_mode` sends to each kind of peer, and the exit status of the stop.
- Find the code for each of these decisions.

## The picture: keep the lights on while I reboot

Think of the routes ironbgpd sends as road signs it has asked the router
to put up ("to reach 203.0.113.10, go via me"). Without any agreement, when
the phone call between them (the [session](../glossary.md#session)) ends,
the router takes every one of ironbgpd's signs down at once.

[Graceful Restart](../glossary.md#graceful-restart) (RFC 4724) is a deal
struck at the start of the call: "if I drop off, keep the lights on, and keep
my signs up while I reboot. I'll tell you when I've re-sent everything." The
signs left up are yesterday's signs: the router marks each one as a
[stale route](../glossary.md#stale-route), a route kept from a peer whose
session ended, still used for forwarding but due to be replaced or removed.
"I've re-sent everything" is the [End-of-RIB](../glossary.md#end-of-rib)
marker, an UPDATE with nothing in it. When it arrives, any sign still marked
stale was not re-sent, so the router takes it down.

```text
  ironbgpd                                         router (Graceful Restart helper)
  ───────────                                         ───────────────────────────────
  session up, signs sent ────── UPDATEs ───────────▶  signs up
        ✕ process stops / connection dies             keeps signs, marks them STALE
        │                                             starts its Restart Time clock
  new process starts                                  │
  OPEN (Graceful Restart capability, F bit) ───────▶  F = 0: remove ALL stale signs now
                                                      F = 1: keep them for now
  controller replays its routes ─ UPDATEs ─────────▶  each one replaces its stale copy
  End-of-RIB ──────────────────────────────────────▶  removes signs STILL stale
```

Three details of the deal decide everything below.

- **The Restart Time.** In its OPEN, each side states how many seconds the
  other may keep its routes after the connection drops. The
  [Restart Time](../glossary.md#restart-time) is ironbgpd's
  `[daemon] graceful_restart_time`. RFC 4724 §4.2: "If the session does not
  get re-established within the "Restart Time" that the peer advertised
  previously, the Receiving Speaker MUST delete all the stale routes".
- **The F bit.** The [Forwarding State bit](../glossary.md#forwarding-state-bit-f-bit)
  is a per-family flag in the Graceful Restart capability meaning "I kept my
  forwarding state through the restart". A router that receives the
  capability with F clear "MUST immediately remove all the stale routes from
  the peer that it is retaining for that address family" (RFC 4724 §4.2). So
  if the new process says F = 0, the lights go off the moment it reconnects.
- **A NOTIFICATION cancels the deal.** RFC 4724 §4 has the normal procedures
  apply when a session ends with a NOTIFICATION, so the router drops the
  routes. RFC 8538 adds the "N" bit: when both sides set it, only a
  [Hard Reset](../glossary.md#hard-reset) (a Cease NOTIFICATION with subcode
  9 wrapping the real reason) drops them; any other NOTIFICATION keeps them
  stale.

## What ironbgpd puts in its OPEN

`fn build_local_capabilities` in
[`crates/ironbgpd/src/daemon/capabilities.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/capabilities.rs)
builds the capability. With `graceful_restart_time = 0` (the default) it
sends the capability with no address families and no flags: peers still send
End-of-RIB, but keep nothing for ironbgpd when the session drops. With a
non-zero value it lists IPv4 and IPv6 unicast, always sets the N bit, sets
the R ("I have restarted") bit on the first OPEN to each peer when the start
counts as a restart (after a recorded planned restart, with
`forwarding_state_after_crash` on, or with `restarting = true`), and clamps the time to 4095 seconds, the largest the 12-bit
field holds.

The F bit is chosen in
[`crates/ironbgpd/src/daemon/gr_local.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr_local.rs):

- `fn LocalRestartBits::for_open`: a peer this process has **already** had an
  Established session with gets F = 1 and R = 0 (`RE_ESTABLISHING`). The
  process kept running, so its state was preserved (RFC 8538 §4).
- Before that first session, F comes from `fn first_open_forwarding`, and is
  0 unless one of two opt-in settings has its evidence:
  - `forwarding_state_after_restart` **and** the previous process stopped for
    a planned restart. The stopping process writes a record file
    (`fn record` in
    [`crates/ironbgpd/src/planned_restart.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/planned_restart.rs));
    every start removes it before any session (`fn take`) and believes it only
    if it says `state = planned` and is younger than the Restart Time
    ([ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
  - `forwarding_state_after_crash = "store"` **and** this start read the
    originated-route store intact (next section,
    [ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store)).
  - `forwarding_state_after_crash = "replay"` **and** the controller's
    `CompleteReplay` released the replay hold before any session started.
    No evidence is kept: RFC 4724 §4.1 lets configuration allow the bit, and
    End-of-RIB waiting for `CompleteReplay` is what makes it safe (ADR-073's
    amendment). A hold the replay timeout released gives F = 0.

Both settings are off by default, and validation refuses either one unless
`graceful_restart_time > 0`, `replay_timeout` is above zero and below the
Restart Time, `fib_install = false` and `shutdown_mode = "retain"`
(`fn check_forwarding_state_for` in
[`crates/ironbgpd/src/validation/daemon.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/validation/daemon.rs)).
The rule
behind the default is RFC 4724 §4.1: the F bit "can be set only if the
forwarding state has indeed been preserved for that address family during
the restart". A start cannot see what a previous process did, so it claims
nothing without evidence.

> **Subtle:** F = 1 does not mean the new process re-sends the old routes.
> It means "keep yesterday's signs until my End-of-RIB". The routes the
> router ends up with are exactly what the controller replays before
> `CompleteReplay` ([chapter 6](06-api-origination.md)); End-of-RIB then removes whatever was not
> replayed.

## The originated-route store: evidence, not a backup

Originated routes are **ephemeral**. `OriginateRoute` answers with
`persistence = EPHEMERAL`, and a restarted daemon originates nothing until
the controller sends its routes again. The full list of what survives is the
persistence matrix in
[`crates/ironbgpd/PERSISTENCE.md`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#persistence-matrix):
dynamic peers and stored policy changes survive; originated routes, received
routes, counters and a maximum-prefix hold-down do not.

With `forwarding_state_after_crash = "store"`, ironbgpd also keeps an
append-only file of every origination and withdrawal
([`crates/ironbgpd/src/originated_store.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/originated_store.rs)).
It is never read back into the RIB and never advertised. Its only job is to
prove, at the next start, that the set of routes the previous process
originated is known in full, which is what "forwarding state preserved"
means for a speaker that installs nothing in a kernel table (ADR-073, "What
forwarding state preserved means here"). The rules that keep that claim
true:

- An origination is written and flushed to disk **before** it is applied, a
  withdrawal **after**, so the file never holds less than the RIB.
- Records carry a CRC-32 checksum. `fn OriginatedStore::open` believes the
  file only if every record is good. A record cut short at the very end is a
  write a crash interrupted before it was applied, so it is cut off; damage
  anywhere else moves the file to `<path>.corrupt` and the start claims F = 0.
- A write that fails (a full disk) does **not** refuse the route: the store
  is invalidated, and the next start has F = 0. Blocking traffic matters more
  than the claim.
- `CompleteReplay` drops the stale part of the file
  (`fn OriginatedStore::replay_completed`).
- A file this process began, because it found none or could not believe
  the one there, holds none of the routes a peer may still retain from
  before. Its header says *unconfirmed* until every configured peer has had
  a session with this process, begun with F = 0, which has the peer remove
  what it retained (RFC 4724 §4.2); then `fn OriginatedStore::confirm`
  marks it confirmed. A start that finds it unconfirmed claims F = 0 (#501).

## ironbgpd as the receiving side

The same rules run the other way for routes ironbgpd *learns* from a
peer that restarts. The code is in
[`crates/ironbgpd/src/daemon/gr.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr.rs)
and
[`gr_rules.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr_rules.rs):

| Event | What ironbgpd does | Code |
|---|---|---|
| A Graceful Restart peer's connection ends without a NOTIFICATION (or with one, when N was exchanged and it was not a Hard Reset) | Marks the peer's routes stale and re-runs them through import policy, so a stale route is still filtered like a fresh one; routes already stale from an earlier restart are deleted first when N was not exchanged | `fn DaemonState::on_terminated` in [`peer.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/peer.rs), `fn mark_stale_and_repropagate`, `fn delete_still_stale_routes` |
| The peer comes back | Keeps a family's stale routes only if the **new** OPEN lists the family with F set; otherwise removes them at once (RFC 4724 §4.2) | `fn stale_routes_on_reestablishment` |
| End-of-RIB arrives | Withdraws every route still stale for that family | `fn apply_update` in [`route.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/route.rs) |
| The peer never sends End-of-RIB | The per-peer `stale_route_time` (default 180 s, `0` disables) removes routes stale for that long, session up or not (RFC 8538 §4.1, which made this timer mandatory) | `fn on_stale_timer` |
| The session is not back within the peer's Restart Time | Deletes all its stale routes | `fn on_gr_deadline` in [`event_loop/timers.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/event_loop/timers.rs), via `fn GracefulRestartState::drain_expired` |

## Stopping: `withdraw` or `retain`

When ironbgpd is asked to stop (SIGTERM or SIGINT), `fn shut_down` in
[`crates/ironbgpd/src/shutdown/coordinator.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/coordinator.rs)
runs four steps inside `[daemon] shutdown_deadline` (default 5 s, at most
300):

```text
 signal ─▶ 1 refuse management changes
          2 quiesce: stop processing events, discard queued UPDATEs
          3 close every session            (within half the deadline)
          4 finish kernel routes   ┐ side by side,
            wait for peers' FIN    ┘ until 250 ms before the deadline
          ─▶ exit status
```

Step 3 sends what `[daemon] shutdown_mode` asks for. `fn closing_commands`
in
[`crates/ironbgpd/src/shutdown/policy.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/policy.rs)
turns the mode into a session command, and the session decides from the
OPENs it exchanged (`fn Fsm::stop_for_restart` and
`fn Fsm::hard_reset_if_negotiated` in
[`crates/ironbgp-session/src/fsm/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/mod.rs)).
A [Cease](../glossary.md#cease) is the NOTIFICATION code meaning "I am
ending this on purpose"; here its subcode is Administrative Shutdown
(RFC 4486 §4).

| `shutdown_mode` | Peer with Graceful Restart and N | Peer with Graceful Restart, no N | Peer without Graceful Restart |
|---|---|---|---|
| `withdraw` (default): take the signs down as you leave | Hard Reset carrying the Cease: drops our routes | Cease: drops our routes | Cease: drops our routes |
| `retain`: leave them up and ask the neighbour to hold them | plain Cease: keeps them stale | **no NOTIFICATION**, the connection is just closed: keeps them stale | Cease: drops our routes (it never agreed to keep any) |

The middle cell of `retain` is the surprising one. Without N, any
NOTIFICATION would make the router drop the routes, so ironbgpd closes
the connection without one; RFC 4724 §4.2 has the router retain routes when
it "detects termination of the TCP session". "Graceful Restart peer" here
means our OPEN listed families (`graceful_restart_time > 0`) and the peer's
carried the capability.

`withdraw` also removes the routes ironbgpd installed in the local kernel;
`retain` leaves them, and the next start removes what is left.

### The close drain and exit status 3

Writing the Cease is not the same as the router reading it. A busy router
reads it after everything queued ahead of it. So after writing, the session
ends its sending direction with a TCP FIN (TCP's "I have nothing more to
send") and hands the connection to a drain, which reads and discards
whatever arrives until the peer sends its own FIN (`fn discard_until_closed`
in
[`crates/ironbgp-session/src/transport/link.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/link.rs)).
A peer that ends its side has read the Cease.

If the drain closes first while the peer is still sending, Linux answers
with a TCP reset, and the peer may throw away a Cease it had not yet read.
A Graceful Restart router then sees a dead line, not a polite goodbye, and
keeps our routes as stale until its timer ends. So
[ADR-075](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-075--a-stop-gives-its-peers-until-just-before-the-deadline-to-end-their-side-and-a-withdraw-stop-that-cannot-confirm-one-exits-3)
gives the drains all of the stop's time: `fn shut_down` holds every drain to
`shutdown_deadline` minus 250 ms (`GRACE`), never less than the sessions'
half (`fn CloseDrains::hold_until` in
[`crates/ironbgp-session/src/transport/drains.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/drains.rs)).

`fn Stopped::exit_code` in
[`crates/ironbgpd/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/bootstrap.rs)
then picks the exit status:

| Status | Meaning |
|---|---|
| 0 | Everything done within the deadline (or stopped before any session started) |
| 1 | Something not done: a NOTIFICATION not written, a session still going, a kernel route not removed, or the stop abandoned by a second signal |
| 3 | `withdraw` mode, everything done, but at least one peer had not ended its side by the deadline, so its withdrawal is unconfirmed (`EXIT_UNCONFIRMED_WITHDRAWAL`) |

`retain` never exits 3: a peer that keeps our routes keeps them with or
without the Cease. ADR-075 marks status 3 as "proposed, pending the owner's
veto". A service manager counts 3 as a failure, and its stop timeout must be
longer than `shutdown_deadline`, or it kills the daemon mid-stop.

**Known limitation.** `shutdown_deadline` is the only knob for a slow
router, and no measurement yet says how long a router at full table takes
to end its side after a Cease (ADR-075, Consequences;
`PRODUCTION_READINESS.md`).

## Exercises

### 1. Predict the F bit

Read `fn first_open_forwarding` in `crates/ironbgpd/src/daemon/gr_local.rs`.
For each case, predict F on the first OPEN to a peer: (a) both settings off,
after a planned `retain` stop; (b) `forwarding_state_after_restart` on, after
a SIGKILL; (c) `forwarding_state_after_crash = "store"`, after a SIGKILL, store
intact; (d) the same process, after the session dropped and came back. Then
run the tests that pin it:

```console
$ CARGO_BUILD_JOBS=4 chrt --idle 0 nice -n 19 cargo test -p ironbgpd --bin ironbgpd first_open_forwarding
```

<details><summary>Answer</summary>

(a) F = 0: no setting, no claim. (b) F = 0: a SIGKILL runs no shutdown, so no
planned-restart record is written. (c) F = 1. (d) F = 1, from
`LocalRestartBits::RE_ESTABLISHING`, whatever the settings: this process has
had a session with that peer. The test run reports
`first_open_forwarding_needs_both_the_setting_and_a_planned_restart` and
`first_open_forwarding_after_a_crash_needs_the_setting_and_its_condition`
and `spawn_config_first_open_forwarding_reaches_the_first_open_only` as `ok`
(3 passed).

</details>

### 2. What does `retain` send?

Read the table at the top of `crates/ironbgpd/src/shutdown/policy.rs`.
Predict what a peer that negotiated Graceful Restart **without** the N bit
receives when ironbgpd stops in `retain` mode, and why. Then check the
command the daemon passes to the session:

```console
$ CARGO_BUILD_JOBS=4 chrt --idle 0 nice -n 19 cargo test -p ironbgpd --bin ironbgpd withdraw_asks_for_a_hard_reset_and_retain_for_a_restart
```

<details><summary>Answer</summary>

No NOTIFICATION at all: the connection is closed. RFC 4724 §4 has a peer
without N drop routes on any NOTIFICATION, and §4.2 has it retain them when
the TCP session terminates. The test (1 passed) checks that `withdraw` maps
to `SessionCommand::HardStop` and `retain` to `SessionCommand::StopForRestart`;
the session's `fn Fsm::stop_for_restart` then picks "close without a
NOTIFICATION" for this peer.

</details>

### 3. Which exit status?

Predict the exit status of each stop: (a) `withdraw`, the router reads the
Cease and closes within 1 s; (b) `withdraw`, the router is busy and has not
closed its side by the deadline; (c) the same as (b) in `retain` mode; (d) a
second SIGTERM during the stop. Check against `fn Stopped::exit_code` and its
tests:

```console
$ CARGO_BUILD_JOBS=4 chrt --idle 0 nice -n 19 cargo test -p ironbgpd --bin ironbgpd exit_code_tests
```

<details><summary>Answer</summary>

(a) 0. (b) 3. (c) 0: `Report::unconfirmed_withdrawal` is true only in
`withdraw` mode. (d) 1, `StopOutcome::Abandoned`. The run passes 2 tests:
`an_unconfirmed_withdrawal_exits_with_its_own_status` asserts (b), and
`the_other_outcomes_keep_their_status` asserts (a), (c) and that an unwritten
NOTIFICATION gives 1 in either mode. Case (d) is not in these tests; read it
from the `StopOutcome::Abandoned` arm of `exit_code`.

</details>

### 4. Keep the signs up across a dead line (lab)

*Needs the [containerlab tutorial](../tutorials/containerlab/index.md) lab
running with the Graceful Restart speaker configuration
(`IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml`), as in its
"Keep routes across a reset" step.*

Originate the block, then kill the TCP connection without a NOTIFICATION:

```console
$ ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
$ docker exec clab-ironbgp-frr-block-speaker ss -K -tn state established '( sport = :179 or dport = :179 )'
$ docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

Before running the last command, predict: is the route still there, and how
is it marked? When the session returns, will the router show the F bit set,
and does the route ever leave the router's kernel table
(`docker logs clab-ironbgp-frr-block-fibmon | grep 203.0.113`)?

<details><summary>Answer</summary>

The route is still there, marked `(stale)`, with a countdown from the
120-second Restart Time. When ironbgpd reconnects, FRR shows `F bit: True`
for both families, because the same process had the session before
(`RE_ESTABLISHING`). The kernel log shows a single install and no deletion:
the block held throughout. Try `vtysh -c "clear bgp 198.51.100.2"` next: FRR
ends that session with a NOTIFICATION, and the tutorial records the route
being removed and re-installed about two seconds later.

</details>

## You've got it if you can…

- Explain why ironbgpd's first OPEN after a start says F = 0 by default,
  and name the two settings and the evidence each needs to say F = 1.
- Say, for each `shutdown_mode` and kind of peer, whether the router keeps
  ironbgpd's routes after a stop, and what is on the wire.
- Explain what exit status 3 means, why waiting for the peer's FIN matters,
  and which setting bounds that wait.

## Go deeper

- [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md): the RFC
  clauses, quoted.
- [Restart and persistence](../how/restart.md) and
  [`PERSISTENCE.md`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md):
  the persistence matrix, the replay hold and the sidecar.
- [Supervision, health and shutdown](../how/supervision.md).
- [The containerlab tutorial](../tutorials/containerlab/index.md), "Keep
  routes across a reset".
- ADRs:
  [ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart),
  [ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions),
  [ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store),
  [ADR-075](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-075--a-stop-gives-its-peers-until-just-before-the-deadline-to-end-their-side-and-a-withdraw-stop-that-cannot-confirm-one-exits-3).
