# Lab 6: Failure drills

> **Not yet verified.** Drill 3 (a malformed configuration, checked with
> `pathvectord check`) was run on a checkout and its output is shown as
> printed. Drill 1's `clear bgp` repeats a step of the
> [containerlab tutorial](../../tutorials/containerlab/index.md#reset-the-session),
> recorded there from a real run. Everything else (the shutdown message,
> the dead link, the metrics and log lines, and a bad configuration inside
> the lab) is a prediction from the code and has not yet been run end to
> end. Please report any difference.

> **You'll need to know:** [Lab 1](01-hello-bgp.md), chapters
> [2](../02-session.md) and [9](../09-observe.md) of the course, and the
> glossary entries [NOTIFICATION](../../glossary.md#notification),
> [hold time](../../glossary.md#hold-time) and
> [KEEPALIVE](../../glossary.md#keepalive).

## Goal

Cause three kinds of failure on purpose, predict how pathvectord will see
each one, then check:

1. the router **hangs up politely**, with a NOTIFICATION;
2. the **line goes dead**, and only the hold timer notices;
3. the daemon is given a **malformed configuration**.

For each, learn which signal tells you what happened: the CLI, the log, or
a metric.

## The analogy

A [session](../../glossary.md#session) is a **phone call** that both sides
keep alive by asking "still there?" every so often (KEEPALIVE). A call can
end two ways. Someone says goodbye and why (a NOTIFICATION, here a Cease),
and the other side knows at once. Or the line goes dead, and nobody says
anything: each side keeps asking "still there?" until it has heard nothing
for the agreed time (the hold time), then gives up. A malformed
configuration is a call that is never dialled: pathvectord refuses to start
rather than start half right.

## Topology

The standard `lab/frr-block` topology, with the observe lab's speaker
configuration so that metrics are reachable:

```text
                        speaker: pathvectord, AS 64496
                          metrics :9179, API :51200
                          eth1 198.51.100.2
                             │   drill 2: the router's end of this link
                             │            is taken down
                          eth1 198.51.100.1
                        router: FRR, AS 64497
                          drill 1: clear bgp / neighbor shutdown
```

Deploy (from `lab/frr-block`):

```sh
export PV_LAB_SPEAKER_IMAGE=pathvector-lab:tutorial CLAB_LABDIR_BASE=/tmp
PV_LAB_SPEAKER_CONF=../observe/speaker/pathvectord.toml containerlab deploy -t topology.clab.yml
export PATHVECTOR_ADDRESS=http://clab-pv-frr-block-speaker:51200
pathvector peer list
```

One metric is the thread through all of these drills:
`pathvectord_bgp_sessions_terminated_total{peer, reason}`. Its `reason`
label says who ended the session and how (`fn termination_reason_label` in
[`crates/pathvectord/src/metrics.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/metrics.rs)):

| `reason` | Meaning |
|---|---|
| `notification` | the peer sent a NOTIFICATION |
| `notification_sent` | pathvectord detected a problem (a hold timer expiry, a malformed message), sent a NOTIFICATION and reset the session |
| `unclean` | the TCP connection ended with no NOTIFICATION either way |
| `operator_stop` | pathvectord stopped the session itself (removal, shutdown, a limit) |
| `send_hold_timer_expired` | the peer stopped reading for the SendHoldTime (RFC 9687) |

The reasons are the variants of `enum TerminationReason` in
[`crates/pathvector-session/src/transport/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/transport/mod.rs).
Keep a second terminal on it:

```sh
watch -n 2 "curl -s http://clab-pv-frr-block-speaker:9179/metrics | grep -E '^pathvectord_bgp_(sessions_terminated_total|session_up)'"
```

## Drill 1: the router hangs up politely

### 1a. `clear bgp`

```sh
docker exec clab-pv-frr-block-router vtysh -c "clear bgp 198.51.100.2"
pathvector peer list
```

**Predict:** which `reason` goes up by one? How long until the session is
back?

**What you should see:** `reason="notification"` increments: FRR sent a
NOTIFICATION, Cease with subcode Administrative Reset (RFC 4486). `pathvector
peer list` shows `Idle` briefly, as in the
[tutorial](../../tutorials/containerlab/index.md#reset-the-session), then
`Established` again within seconds: the lab sets `connect_retry_time = 5`
and FRR's `timers connect 5`. The speaker's log (`docker logs
clab-pv-frr-block-speaker`) has a `NOTIFICATION received` line with
`notification=Cease/Administrative Reset` and a `session down` line from
[`crates/pathvectord/src/daemon/session_log.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/session_log.rs),
then `session established`.

### 1b. A shutdown with a reason

RFC 9003 lets the side that hangs up say why, in up to 255 octets of
UTF-8, inside a Cease NOTIFICATION with subcode Administrative Shutdown or
Administrative Reset (§2). Tell FRR to shut the session down with a
message:

```sh
docker exec clab-pv-frr-block-router vtysh -c 'conf t' -c 'router bgp 64497' \
  -c 'neighbor 198.51.100.2 shutdown message lab maintenance drill'
docker logs clab-pv-frr-block-speaker 2>&1 | grep "shutdown communication"
pathvector peer list
```

**Predict:** does pathvectord log the text? Does the session come back by
itself this time?

**What you should see:** an INFO line `the peer sent a shutdown
communication` with `communication="lab maintenance drill"`, written by
`fn log_shutdown_communication` in
[`crates/pathvector-session/src/transport/shutdown_log.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/transport/shutdown_log.rs).
The text is logged escaped, because RFC 9003 §6 warns that a peer's text
could be shaped to look like extra log lines. The session does **not**
come back: FRR keeps the neighbor administratively down and refuses its
connections, so pathvectord keeps retrying and the state cycles through
`Connect`, `Active` and `Idle`. Bring it back:

```sh
docker exec clab-pv-frr-block-router vtysh -c 'conf t' -c 'router bgp 64497' \
  -c 'no neighbor 198.51.100.2 shutdown'
```

pathvectord can say why too: `shutdown_message`, set under `[daemon]` or
per peer, is sent in the Cease / Administrative Shutdown NOTIFICATION when
the daemon stops. It is at most 128 bytes with no control characters, and
it is not sent when a peer is removed, which sends Cease / Peer
De-configured instead, because RFC 9003 §2 allows a message only with
Administrative Shutdown or Administrative Reset (the field's documentation
in `struct PeerConfig` in
[`crates/pathvectord/src/config.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/config.rs),
and [ADR-024](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-024--removepeer-sends-cease--peer-de-configured-without-the-shutdown-message)).

## Drill 2: the line goes dead

Take the router's end of the BGP link down. Nothing is sent: no
NOTIFICATION, no TCP reset.

```sh
date
docker exec clab-pv-frr-block-router ip link set eth1 down
```

Now watch both sides, every few seconds:

```sh
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|Last reset"
pathvector peer list
```

**Predict:** which side notices first? How long until pathvectord gives up,
and what `reason` does it record?

**What you should see:**

- **The router notices at once.** Its own interface went down, so FRR
  resets the session with `Last reset … Interface down`, as the tutorial
  saw when the speaker's end was removed.
- **pathvectord notices only through its hold timer.** Its side of the link
  reports no error: its KEEPALIVEs leave and are lost, and TCP keeps
  retransmitting quietly. The hold time negotiated in this lab is 90
  seconds (pathvectord's default, `fn default_hold_time` in
  [`crates/pathvectord/src/config.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/config.rs),
  against FRR's 180; the lower wins, RFC 4271 §4.2). The timer restarts on
  every message received, and FRR was sending a KEEPALIVE every 30
  seconds, so the session ends **between 60 and 90 seconds** after the
  link went down.
- When it fires, pathvectord's FSM sends a NOTIFICATION with error code 4,
  Hold Timer Expired (RFC 4271 §6.5), closes the connection and goes to
  `Idle` (the `FsmInput::HoldTimerExpired` arm of `fn on_established` in
  [`crates/pathvector-session/src/fsm/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/mod.rs)).
  The NOTIFICATION goes nowhere, but it is sent, so the metric records
  `reason="notification_sent"`, not `unclean`.
- After that, pathvectord retries every 5 seconds and the state cycles
  through `Connect`, `Active` and `Idle` until the link returns.

Bring the link back:

```sh
docker exec clab-pv-frr-block-router ip link set eth1 up
```

The session should be Established again within a few seconds.

You can check the FSM's half of this without a router. This unit test feeds
`HoldTimerExpired` to an Established FSM and checks the NOTIFICATION, the
state and the scheduled reconnect:

```sh
cargo test -p pathvector-session --lib test_hold_timer_expired_in_established
```

```text
running 1 test
test fsm::tests::test_hold_timer_expired_in_established ... ok
```

## Drill 3: a malformed configuration

This drill runs on a checkout, with no lab. `pathvectord check <file>`
decides what a start would decide, without starting
(`fn check` in
[`crates/pathvectord/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/main.rs),
which calls the same `preflight::prepare` as a real start). Build the
daemon first with `cargo build -p pathvectord`.

### 3a. A misspelt setting

```sh
sed 's/^connect_retry_time = 5$/connect_retry_time = 5\nhold_tme = 30/' \
  lab/common/speaker/pathvectord.toml > /tmp/typo.toml
target/debug/pathvectord check /tmp/typo.toml; echo "exit $?"
```

**Predict:** is an unknown key ignored, or refused?

**What you should see** (the list of fields is shortened here):

```text
failed to parse config /tmp/typo.toml: unknown field `hold_tme` in [[peers]], expected one of `address`, `port`, `remote_as`, … (line 29)
exit 1
```

Refused. The configuration types are declared with
`#[serde(deny_unknown_fields)]` (for example `struct PeerConfig` in
[`crates/pathvectord/src/config.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/config.rs)),
so a typo cannot silently leave a setting at its default.

### 3b. Two rule violations at once

Set the identifier to zero and the hold time to 2 seconds:

```sh
sed -e 's/^bgp_id .*$/bgp_id     = "0.0.0.0"/' \
    -e 's/^grpc_port .*$/grpc_port  = 51200\nhold_time  = 2/' \
  lab/common/speaker/pathvectord.toml > /tmp/two.toml
target/debug/pathvectord check /tmp/two.toml; echo "exit $?"
```

**Predict:** one error or two?

**What you should see:**

```text
invalid config /tmp/two.toml: 2 errors
error: [daemon] bgp_id: 0.0.0.0 is zero, and a BGP Identifier must be non-zero (RFC 6286 §2.1)
error: [daemon] hold_time: 2 is not allowed: the Hold Time MUST be zero or at least three seconds (RFC 4271 §4.2); 0 disables the hold timer
exit 1
```

Both. There are two stages, and `enum Refused` in
[`crates/pathvectord/src/preflight.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/preflight.rs)
names them: a file that does not parse (`Unparseable`) stops at the first
problem, because nothing else can be known about it; a file that parses but
breaks the rules (`Invalid`) is checked completely and every error is
reported together. The two rules are `fn check_bgp_id` and
`fn check_hold_time` in
[`crates/pathvectord/src/validation/daemon.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/validation/daemon.rs).

### 3c. The same refusal inside the lab

Start the lab's speaker with the bad file (destroy the running lab first):

```sh
containerlab destroy -t topology.clab.yml --cleanup
PV_LAB_SPEAKER_CONF=/tmp/two.toml containerlab deploy -t topology.clab.yml
docker ps -a --filter name=clab-pv-frr-block-speaker --format '{{.Status}}'
docker logs clab-pv-frr-block-speaker
```

**Predict:** does pathvectord open a BGP session with a configuration it
considers invalid?

**What you should see:** the speaker container has exited with status 1,
and its log holds the same two errors. `fn main` in
[`crates/pathvectord/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/main.rs)
runs the check before anything with a side effect ("nothing is bound,
spawned or written until the whole configuration … has been found
acceptable"), so the router never sees a connection: FRR shows the
neighbor `Active` or `Idle`.

## What it teaches

- **A goodbye is recorded as `notification`; silence is noticed only by
  the hold timer.** Hold time is the longest a dead line can go unnoticed
  from pathvectord's side; the KEEPALIVE interval decides how much of it
  has already passed when the line dies.
- **The reason label tells you who hung up.** `notification` means the
  peer did; `notification_sent` means pathvectord did, for a reason it
  detected; `unclean` means nobody said anything.
- **Refuse rather than start half right.** A configuration is checked
  whole, before any socket opens, and every rule violation is reported at
  once.

## The automated versions

- [`recovery-after-rejected-open.toml`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-loadtest/fixtures/recovery-after-rejected-open.toml)
  and
  [`recovery-after-fsm-error.toml`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-loadtest/fixtures/recovery-after-fsm-error.toml):
  a peer that is refused (an OPEN with the wrong AS) or commits an FSM
  error, then reconnects correctly; the session must recover within 15
  seconds without help.
- [`tools/pathvector-e2e/tests/fault_injection.rs`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-e2e/tests/fault_injection.rs):
  a purpose-built faulty peer sends bad markers, lengths and types,
  truncated messages, malformed attributes and a mid-session TCP reset
  (`mid_session_tcp_reset_recovers_cleanly`), and each test checks the
  daemon's reaction.
- `just lab-controls` runs the lab's negative controls, including
  `no-session` (the router expects another AS, so the session never comes
  up), and checks that the harness fails on the right assertion
  ([lab/README.md](https://github.com/dbrucknr/pathvector/blob/main/lab/README.md)).

**Optional extra.** `lab/xrd-restart` runs restart drills against Cisco
XRd ([its README](https://github.com/dbrucknr/pathvector/blob/main/lab/xrd-restart/README.md)).
The XRd image is proprietary and not redistributable: you need your own
licensed copy, and nothing in this lab depends on it.

## Cleanup

```sh
containerlab destroy -t topology.clab.yml --cleanup
rm -f /tmp/typo.toml /tmp/two.toml
```

Destroying the lab also discards the router's `neighbor shutdown` and link
changes, which lived only in the running containers.
