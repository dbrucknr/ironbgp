# 2. The session

> **You'll need to know:** [chapter 1](01-bgp.md): what a session, an UPDATE
> and an AS are.

**TL;DR**

- A session is a phone call: dial, say hello (OPEN), confirm (KEEPALIVE), then talk until someone hangs up.
- ironbgp's state machine is pure code with no sockets or clocks; a transport task feeds it events and carries out what it returns.
- A call ends politely (a NOTIFICATION saying why) or because the line goes dead (TCP failure or the hold timer); either way the routes heard on it are forgotten unless Graceful Restart says otherwise.

**What you'll be able to do after this**

- Tell the story of a session from Idle to Established, naming the message that moves it each step.
- Say what an OPEN carries, which capabilities ironbgpd offers, and how the hold time is agreed.
- Read a NOTIFICATION's code and subcode and say who sent it and why.
- Find each of these in `crates/ironbgp-session` and run the tests that check them.

## The picture: a phone call

A BGP session is a phone call between two speakers that both want to keep the
line open for months.

- **Dialling.** One side rings the other (a TCP connection to port 179). Both
  may ring at once; then one of the two calls is dropped.
- **Hello.** Each side introduces itself: "this is AS 64496, my identifier is
  198.51.100.2, I'd like to hear from you at least every 90 seconds, and I
  speak these dialects". That is the [OPEN](../glossary.md#open).
- **"OK, got it."** Each side checks the other's hello and answers with a
  [KEEPALIVE](../glossary.md#keepalive). When both have heard "OK", the call
  is *Established*.
- **"Still there?"** During silences each side says "still here" often
  enough that the other's patience, the
  [hold time](../glossary.md#hold-time), never runs out.
- **Hanging up.** Politely, with a [NOTIFICATION](../glossary.md#notification)
  that says why, or not at all: the line goes dead.

```text
       you                                              the peer
        │                                                   │
 Idle   │── dial (TCP SYN to port 179) ────────────────────▶│
Connect │◀──────────────────────────── connection accepted ─│
        │── OPEN "AS 64496, hold 90, I speak X, Y, Z" ─────▶│
OpenSent│◀──────────── OPEN "AS 64497, hold 180, X, Y, Z" ──│
        │── KEEPALIVE "your hello is fine" ────────────────▶│
OpenConf│◀────────────────────── KEEPALIVE "so is yours" ───│
Estab.  │◀════════ UPDATEs, KEEPALIVEs each ≤30 s ═════════▶│
        │                                                   │
        │── NOTIFICATION "Cease: shutting down" ───────────▶│  polite hang-up
        │                   or: silence for 90 s / TCP reset│  line goes dead
```

## The state machine as a story

The rules for each step are a [finite state machine (FSM)](../glossary.md#finite-state-machine-fsm):
a fixed set of states, and for each state, what each event does. RFC 4271 §8
defines six states. ironbgp has the same six, in `enum State` in
[`crates/ironbgp-session/src/fsm/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/mod.rs):

```text
                  ManualStart, or the IdleHoldTimer expires
   ┌──────┐ ─────────────────────────────────────────────▶ ┌─────────┐
   │ Idle │                                                │ Connect │ dialling
   └──────┘ ◀── any error: maybe NOTIFICATION, then Idle ─ └─────────┘
      ▲                                            TCP fails │    │ TCP up:
      │                                                      ▼    │ send OPEN
      │                                            ┌────────┐     │
      │                     waiting to be called   │ Active │─────┤
      │                                            └────────┘     ▼
      │                                                    ┌──────────┐
      ├────────────────────────────────────────────────────│ OpenSent │
      │      peer's OPEN accepted: send KEEPALIVE          └──────────┘
      │                                                         │
      │                                                         ▼
      │                                                 ┌─────────────┐
      ├─────────────────────────────────────────────────│ OpenConfirm │
      │      peer's KEEPALIVE arrives                   └─────────────┘
      │                                                         │
      │                                                         ▼
      │                                                 ┌─────────────┐
      └─────────────────────────────────────────────────│ Established │
                                                        └─────────────┘
```

Each state is one method on `struct Fsm`. Read them in order and the story
tells itself:

1. **Idle** (`fn on_idle`). The phone is on the hook. A `ManualStart` (an
   operator or the daemon starting the peer) or `IdleHoldTimerExpired` (an
   automatic retry) moves it to Connect: start the connect-retry timer and
   dial (`FsmOutput::InitiateTcpConnect`). One check comes first: a local AS
   of 0 is refused and the session stays in Idle (RFC 7607 §2, `fn
   local_speaker_as`).
2. **Connect** (`fn on_connect`). Dialling. If the TCP connection completes,
   `fn do_tcp_connected` sends our OPEN and moves to OpenSent. If it fails,
   move to Active and wait.
3. **Active** (`fn on_active`). Waiting, either for the peer to call us or for
   the connect-retry timer, which sends us back to Connect to dial again.
4. **OpenSent** (`fn on_open_sent`). We've said hello and are waiting for
   theirs, with a long 240-second hold timer (`OPEN_HOLD_TIMER`; RFC 4271 §8
   suggests 4 minutes). Their OPEN goes through `fn validate_open`. If it
   passes, we send a KEEPALIVE and move to OpenConfirm; if not, we send a
   NOTIFICATION saying what was wrong and go to Idle.
5. **OpenConfirm** (`fn on_open_confirm`). We've said "OK" and are waiting for
   theirs. Their KEEPALIVE moves us to Established and emits
   `FsmOutput::SessionEstablished` with a `SessionInfo`: the peer's AS,
   identifier, negotiated hold time, capabilities, and whether it is iBGP or
   eBGP (`fn build_session_info`).
6. **Established** (`fn on_established`). Talking. UPDATEs go to the routing
   layer as `FsmOutput::RouteUpdate` (`fn accept_update`), and every UPDATE or
   KEEPALIVE restarts the hold timer (`fn reset_hold_if_active`).

Anything unexpected for the current state, such as an UPDATE before
Established, is a Finite State Machine Error (code 5), with a subcode naming
the state it arrived in (RFC 6608 §4; `fn fsm_error`).

### Why the FSM has no sockets

The module comment at the top of `fsm/mod.rs` states the design: "A pure,
synchronous state machine. Feed `FsmInput` events via `Fsm::process` and
execute the returned `FsmOutput` actions. The FSM holds no timers, no sockets,
and performs no I/O".

```text
  socket bytes ─▶ framing/codec ─▶ FsmInput ─▶ Fsm::process ─▶ Vec<FsmOutput>
                                      ▲                              │
  timers fire ────────────────────────┘                              ▼
                                         transport's fn execute: send, close,
                                         arm a timer, report an event upward
```

The transport task, in
[`crates/ironbgp-session/src/transport/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/mod.rs),
owns the socket and the clocks. Its `fn execute` walks the returned actions in
order: `SendMessage` writes, `StartHoldTimer` arms a deadline, and
`SessionEstablished` sets up the session's own outbound UPDATE queue and
reports `SessionEvent::Established` to the daemon. Because the FSM is pure, a
test can drive it through any sequence of events in microseconds with no
network, which is how the hundreds of tests under `fsm/` work.

The bytes on the wire are split into messages by `BgpCodec` in
[`crates/ironbgp-session/src/framing/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/framing/mod.rs),
using the length field of each 19-byte header, and decoded into `enum
BgpMessage` in
[`crates/ironbgp-session/src/message/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/message/mod.rs).

## The hello: OPEN and capabilities

`fn make_open` builds our OPEN: version 4, our AS, our proposed hold time, our
BGP Identifier, and our capabilities. Three fields need explaining.

- **The [BGP Identifier](../glossary.md#bgp-identifier)** is a 32-bit number
  that names the speaker, usually written like an IPv4 address (`bgp_id` in
  the config). RFC 6286 §2.1 only requires it to be non-zero; it no longer has
  to be a real address.
- **The AS field is only 16 bits.** AS numbers above 65535 don't fit, so
  `make_open` writes `AS_TRANS` (23456) there and carries the real number in
  the four-octet AS capability (RFC 6793). On receipt, `fn resolve_as` prefers
  the capability's value.
- **[Capabilities](../glossary.md#capability)** are optional features. A
  feature is used only when both sides list it (RFC 5492).

ironbgpd's own list is built in `fn build_local_capabilities` in
[`crates/ironbgpd/src/daemon/capabilities.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/capabilities.rs),
the same for every peer:

| Capability (code) | What it means | Notes from the code |
|---|---|---|
| Multiprotocol (1), twice | "I carry IPv4 unicast and IPv6 unicast routes" (RFC 4760) | Both families, always |
| Route Refresh (2) | "You may ask me to resend my routes" (RFC 2918) | A ROUTE-REFRESH received when our OPEN did not list it is an FSM Error (`on_established`, RFC 2918 §4) |
| Four-octet AS (65) | "I understand 32-bit AS numbers; mine is N" (RFC 6793) | The AS-number width is negotiated once, in `fn execute`, with `AsnWidth::negotiate` |
| Extended Message (6) | "I can receive messages up to 65,535 bytes" (RFC 8654) | Each direction follows the *receiver's* advertisement (`MessageSizeLimit::advertised_by`) |
| Graceful Restart (64) | "Keep my routes for N seconds if I drop" (RFC 4724) | Always sent. With `graceful_restart_time = 0` it lists no families, so peers keep nothing; with more than 0 it lists both families and sets the RFC 8538 "N" bit. Chapter 7 |
| BGP Role (9) | "I am your provider/customer/peer…" (RFC 9234) | Only when the peer's `role` is configured |

`fn validate_open` checks the peer's OPEN, in this order, and each failure has
its own NOTIFICATION (code 2, OPEN Message Error):

| Check | Subcode | Rule |
|---|---|---|
| Version is 4 | 1, Unsupported Version | RFC 4271 §6.2 |
| BGP Identifier is not 0 | 3, Bad BGP Identifier | RFC 6286 §2.2 |
| AS is not 0 | 2, Bad Peer AS | RFC 7607 §2 |
| An internal peer does not share our identifier | 3, Bad BGP Identifier | RFC 6286 §2.2 |
| AS matches the configured `remote_as` | 2, Bad Peer AS | RFC 4271 §6.2 |
| Hold time is not 1 or 2 | 6, Unacceptable Hold Time | RFC 4271 §6.2 |
| Every *required* capability is present | 7, Unsupported Capability | RFC 5492 §3 |
| BGP Roles, if both sent, fit together | 11, Role Mismatch | RFC 9234 §4.2 |

One subtle rule: after rejecting an OPEN for a missing required capability,
the session does **not** retry by itself. RFC 5492 §3 says such a peering
"SHOULD NOT be re-established automatically", and `fn
restarts_after_rejecting_open` encodes exactly that one exception.

The peer can refuse *our* capabilities too. A speaker too old to know the
Capabilities parameter answers with subcode 4, Unsupported Optional Parameter,
and RFC 5492 §3 says to try again without it. ironbgp sends one such OPEN, unless
the session would then lack something you configured, such as a BGP Role or
Graceful Restart. A session it brings up carries IPv4 unicast only, and
`ironbgp peer get` says so (`fn reason_to_keep_capabilities` in
[`crates/ironbgp-session/src/fsm/open_retry.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/open_retry.rs)).

Not every capability problem rejects the session. If the peer advertises at
least one Multiprotocol capability but not IPv4 unicast, the session still
comes up, and ironbgpd does not exchange IPv4 routes on it. A peer that
advertises no Multiprotocol capability at all is a plain BGP-4 speaker, and
IPv4 unicast is negotiated with it (`fn negotiates_ipv4_unicast` in `capabilities.rs`,
[ADR-055](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-055--ipv4-unicast-is-negotiated-per-session-an-open-with-no-multiprotocol-capability-negotiates-it)).

## "Still there?": the timers

| Timer | Value in ironbgp | What it does |
|---|---|---|
| Hold timer | The smaller of the two proposals, or 0 if either proposed 0 (end of `fn validate_open`). Our proposal is `hold_time`, default 90 s (`fn default_hold_time` in `crates/ironbgpd/src/config.rs`) | If nothing arrives for this long, send NOTIFICATION code 4, Hold Timer Expired, and hang up |
| Keepalive timer | A third of the hold time (`fn keepalive_interval`), as RFC 4271 §4.4 suggests, less jitter, but at least 1 s | Send a KEEPALIVE |
| Connect-retry timer | `connect_retry_time`, default 120 s (`DEFAULT_CONNECT_RETRY_TIME`), less jitter, never below 1 s (`MIN_CONNECT_RETRY_TIME`) | Paces dialling in Connect and Active |
| Idle hold timer | 1 s, doubling for a peer that keeps failing, up to 60 s (`IdleHoldPolicy`, `fsm/idle_hold.rs`) | How long to stay in Idle before an automatic retry |
| Send hold timer | The greater of 8 minutes and twice the hold time by default (`SendHoldTime`, RFC 9687) | If *we* cannot send anything to the peer for this long, give up: NOTIFICATION code 8 |

Jitter keeps many sessions from sending or dialling at the same moment. Each
time one of those two timers is set, its value is multiplied by a new random
factor from 0.75 to 1.0 (RFC 4271 §10; `TimerJitter`, `transport/jitter.rs`),
so with a hold time of 90 s a KEEPALIVE goes every 22.5 to 30 s.

A hold time of 0 turns off both the hold and keepalive timers (`fn
push_timer_actions`): a legal choice, but then only TCP notices a dead peer.
ironbgpd refuses to *configure* 1 or 2 (`fn check_hold_time` in
[`crates/ironbgpd/src/validation/daemon.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/validation/daemon.rs)),
because RFC 4271 §4.2 says the hold time "MUST be either zero or at least
three seconds".

A subtlety worth knowing when you read a hold-timer log: a busy process can
find its hold timer overdue while the peer's KEEPALIVE is already sitting
unread in the socket. So before declaring the peer dead, the transport lets a
bounded number of already-received messages be read first (`struct
HoldGrace` in
[`crates/ironbgp-session/src/transport/schedule.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/schedule.rs),
issue #253). The bound stops a peer that only sends messages that don't reset
the timer from postponing expiry forever.

## Hanging up: NOTIFICATION

A NOTIFICATION carries an error code, a subcode and optional data, and the
connection closes right after it (RFC 4271 §4.5). ironbgp's codes are
`enum NotificationError` in
[`crates/ironbgp-session/src/message/notification.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/message/notification.rs)
(`fn as_codes` gives the numbers):

| Code | Name | Typical cause |
|---|---|---|
| 1 | Message Header Error | Bad marker, length or type |
| 2 | OPEN Message Error | A failed check in the table above |
| 3 | UPDATE Message Error | An UPDATE so broken it cannot be recovered (most errors are recovered, RFC 7606) |
| 4 | Hold Timer Expired | Silence for the whole hold time |
| 5 | Finite State Machine Error | A message that is wrong for the current state |
| 6 | [Cease](../glossary.md#cease) | "I'm hanging up on purpose" |
| 8 | Send Hold Timer Expired | We could not send for the send hold time (RFC 9687) |

Cease is the polite hang-up. Its subcodes (RFC 4486, `enum CeaseError`) say
why. The ones ironbgpd itself sends:

- **2, Administrative Shutdown**: an operator stopped the session
  (`FsmInput::ManualStop`). It may carry a short human-readable reason
  (RFC 9003, `encode_shutdown_message`).
- **3, Peer De-configured**: the peer was removed (`fn run_command_processor`
  in [`crates/ironbgpd/src/daemon/peer.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/peer.rs)).
- **1, Maximum Number of Prefixes Reached**: the peer sent more routes than
  its configured limit
  ([`crates/ironbgpd/src/daemon/max_prefix_cease.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/max_prefix_cease.rs)).
- **7, Connection Collision Resolution**: closing the losing call of a
  collision (below).
- **9, [Hard Reset](../glossary.md#hard-reset)** (RFC 8538): a wrapper that
  means "this is final, do not keep my routes", even under Graceful Restart.
  `fn into_hard_reset` puts the original code, subcode and data inside it. It
  is only sent if both sides set the "N" bit in their last Established
  session (`fn hard_reset_if_negotiated`); chapter 7 explains why that
  matters.

Who hung up matters later, for Graceful Restart. The transport records it as
`enum TerminationReason` (`Unclean`, `Notification`, `NotificationSent`,
`OperatorStop`, `SendHoldTimerExpired`) on `SessionEvent::Terminated`.

There is also a deliberate *silent* hang-up: `FsmInput::CloseWithoutNotification`
closes TCP with no NOTIFICATION at all. RFC 4724 §4 has a Graceful Restart
peer flush our routes on any NOTIFICATION but keep them when the line
goes dead, so for a planned restart this is how ironbgp asks the peer to
hold its routes (`fn stop_for_restart`, `SessionCommand::StopForRestart`).
Chapter 7 covers it.

### After the call drops

Most failures end in Idle with `FsmOutput::StartIdleHoldTimer`: wait, then
redial on our own. Four things keep a session down until an explicit
`ManualStart` (module comment in `fsm/mod.rs`): `ManualStop`,
`NotificationToSend` (peer removal, a maximum-prefix limit),
`CloseWithoutNotification`, and a peer rejected for lacking a required
capability.

## When both sides dial at once: collisions

If both speakers dial each other at the same moment, two TCP connections
form, and only one may survive. RFC 4271 §6.8: keep the connection "initiated
by the BGP speaker with the higher-valued BGP Identifier"; RFC 6286 §2.3 adds
that equal identifiers are broken by the larger AS number. ironbgp's rule is
`fn candidate_wins_collision` in `transport/mod.rs`, which compares
`(identifier, AS)` pairs. The loser is closed with Cease subcode 7.

Two details that are easy to get wrong, and that the code handles explicitly
(`fn try_resolve_pending_candidate`):

- In OpenSent we don't yet know the peer's identifier on that connection, so
  there is nothing to compare. If the second connection's OPEN comes first, the
  session goes on over that one (`fn swap_with_candidate`). The first connection
  waits for its own OPEN, and the rule is applied if it comes.
- If the session is already Established and the peer negotiated Graceful
  Restart, a new incoming connection from the same identifier is taken as
  proof the old one died unseen, and replaces it with no NOTIFICATION
  (RFC 4724 §4.2). Without Graceful Restart the new connection is rejected.

## Exercises

### Exercise 1: agree on the hold time

Run three state-machine tests:

```console
$ cargo test -p ironbgp-session --lib -- fsm::tests::test_hold_time_negotiated_to_minimum fsm::tests::test_keepalive_interval_is_third_of_hold_time fsm::tests::test_unacceptable_hold_time_sends_notification
```

**Predict first**, then read the three tests in `fsm/mod.rs`. Our test config
proposes 90 seconds. (a) The peer proposes 30: what hold timer starts? (b) The
peer proposes 90: what keepalive interval? (c) The peer proposes 1: which
state do we end in, and what do we send?

<details>
<summary>Answer</summary>

(a) 30 seconds, the smaller proposal. (b) 30 seconds, a third of 90. (c) Idle,
after sending NOTIFICATION code 2 (OPEN Message Error), subcode 6
(Unacceptable Hold Time): `validate_open` rejects 1 and 2 (RFC 4271 §6.2).
The run ends with `test result: ok. 3 passed`.

</details>

### Exercise 2: refuse a bad configuration

The lab's speaker configuration is a real, valid file. Make a copy with
`hold_time = 2` and check it without starting anything:

```console
$ T=$(mktemp -d)
$ sed 's/^bgp_id .*/&\nhold_time  = 2/' lab/common/speaker/ironbgpd.toml > "$T/hold2.toml"
$ cargo run -q -p ironbgpd -- check "$T/hold2.toml"; echo "exit $?"
```

**Predict:** does `check` accept it? What about `hold_time = 0` and
`hold_time = 3`?

<details>
<summary>Answer</summary>

2 is refused, with exit status 1:

```text
invalid config /tmp/…/hold2.toml: 1 error
error: [daemon] hold_time: 2 is not allowed: the Hold Time MUST be zero or at least three seconds (RFC 4271 §4.2); 0 disables the hold timer
exit 1
```

0 and 3 both print `ok (1 peer, 2 warnings)` and exit 0 (the warnings are about
settings a lab can leave out). 0 is legal: it turns
the hold and keepalive timers off. The check is `fn check_hold_time`.

</details>

### Exercise 3: a failure before the call was established

Read the `FsmInput::MessageReceived(BgpMessage::Notification(_)) |
FsmInput::TcpFailed` arm of `fn on_open_confirm`, then the same arm in `fn
on_established`.

**Predict:** the peer sends a NOTIFICATION while we are in OpenConfirm. Does
the FSM emit `SessionTerminated`? Does it retry on its own? What changes if the
same NOTIFICATION arrives in Established?

<details>
<summary>Answer</summary>

In OpenConfirm: no `SessionTerminated`, because no session was ever
Established, so none ended (the comment cites issue #218 and RFC 4724 §4.2).
It does retry: the last action is `StartIdleHoldTimer`. In Established, `fn
end_without_notification` emits `SessionTerminated` *and*
`StartIdleHoldTimer`. In neither state is anything sent back: RFC 4271 §8.2.2
lists no NOTIFICATION for these events, and §6.4 says a receiver "cannot use a
NOTIFICATION message to report" even an error it finds in one.

</details>

### Exercise 4 (lab): read a live session

This needs the [containerlab tutorial](../tutorials/containerlab/index.md)
lab deployed (section 3 of the tutorial).

```console
$ docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2"
```

**Predict** before running it: ironbgpd proposes the default hold time and
the router (FRR) is configured with 180 seconds. What hold time and keepalive
interval will FRR report? Which capabilities will say "advertised and
received"? What Graceful Restart timer will FRR say ironbgpd sent?

<details>
<summary>Answer</summary>

Hold time 90 seconds, keepalive interval 30: the smaller of 90 and 180, and a
third of it. "Advertised and received" for 4 Byte AS, Extended Message, Route
refresh, Address Family IPv4 Unicast and IPv6 Unicast, and Graceful Restart:
exactly the list `build_local_capabilities` sends (no Role, since the lab
configures none). "Remote Restart timer is 0 seconds": the lab leaves
`graceful_restart_time` at 0, so ironbgpd advertises the capability with
no families and asks the router to keep nothing. Section 4 of the tutorial
shows the full output.

</details>

## You've got it if you can…

- Walk through Idle → Established naming, for each step, the message or timer
  that causes it and the `fn on_…` method that handles it.
- Explain why the FSM returns a list of actions instead of writing to the
  socket, and name the function that carries them out.
- Given a NOTIFICATION of code 6, subcode 9, explain what it means, what is
  inside it, and when ironbgpd sends one.

## Go deeper

- [Sessions and UPDATEs](../bgp/sessions-and-updates.md#how-it-works): the
  protocol rules in full, with the clause-by-clause tables.
- [ironbgp-session compliance table](../gen/rfc/ironbgp-session.md):
  every RFC clause and the test that proves it.
- [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md), ahead of
  chapter 7.
- The tutorial's [Reset the session](../tutorials/containerlab/index.md#reset-the-session)
  section: both kinds of hang-up, observed on a real router.
