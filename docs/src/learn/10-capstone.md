# 10. Capstone lab: ironbgp against a real router

> **You'll need to know:** the whole course, especially
> [restart and persistence](07-restart.md) and
> [watching it run](09-observe.md). You need the machine set up for the
> [containerlab tutorial](../tutorials/containerlab/index.md): Linux,
> Docker, containerlab, and the speaker image built as its
> [section 2](../tutorials/containerlab/index.md#2-install-and-prerequisites)
> describes.

**TL;DR**

- You run ironbgpd against the FRR router of the containerlab tutorial, originate a route, and watch the router act on it.
- Then you end the session in five different ways and, before each, write down what you expect the router and the daemon to do.
- Every prediction is derived from code you have already read; where this lab cannot show a difference, this chapter says so.

**What you'll be able to do after this**

- Deploy the lab, originate a route and prove from the router's side that it arrived.
- Tell apart, from the router's evidence, a session that ended with a NOTIFICATION and one whose line went dead.
- Stop ironbgpd in `withdraw` mode, in `retain` mode, and by crashing it, and read the result from its log, its exit status and the router.
- Explain the limits of this lab, and where the project tests what it cannot.

> **Every exercise in this chapter is a lab exercise.** Each needs the
> containerlab tutorial's lab deployed on your machine, and changes it. Run
> them in order. The commands come from the tutorial and the files in
> [`lab/`](https://github.com/dbrucknr/ironbgp/blob/main/lab/README.md);
> the outputs quoted are the ones the tutorial recorded, and the rest are
> predictions for you to check.

## The picture: the whole course on one bench

Every metaphor of the course is on this bench at once. The session is the
phone call between speaker and router. The route is a road sign. The
router's BGP table is its filing tray, and its kernel table is the road the
traffic actually takes. Graceful Restart is "keep the lights on while I
reboot". The shutdown mode is whether ironbgpd takes its signs down as it
leaves (`withdraw`) or leaves them up and asks the router to hold them
(`retain`).

```text
   you (the controller)                                   you (the observer)
          │ ironbgp route originate                             │ vtysh, ip route,
          ▼                                                     │ docker logs fibmon
 ┌──────────────────────┐   the phone call (BGP, eBGP)   ┌──────▼───────────────┐
 │ speaker              │ ────────────────────────────▶  │ router (FRR)         │
 │ ironbgpd AS 64496    │   road signs (UPDATEs)          │ AS 64497             │
 │ 198.51.100.2         │ ◀───────────── KEEPALIVEs ───▶ │ 198.51.100.1         │
 └──────────────────────┘                                 │ BGP table → kernel   │
   docker logs, exit status                               └──────────────────────┘
                                                            source ──▶ ✕ sink .10
                                                                   ──▶ ✓ sink .11
```

One fact about this lab shapes everything below. The session runs over a
virtual cable (`eth1`) that belongs to the speaker container. When the
ironbgpd process ends, the container ends, and its end of the cable goes
with it. The tutorial recorded what FRR does then: it resets the session for
"Interface down" and deletes the route at once, with Graceful Restart or
without ([tutorial, section 7](../tutorials/containerlab/index.md#keep-routes-across-a-reset-graceful-restart)).
So in this lab you can read *how* ironbgpd ended the call, but not what a
router would do with retained routes over a link that survives. The project
tests that in a different lab, described at the end.

## Lab 1: deploy with Graceful Restart and send a sign

From `lab/frr-block`, with the image variables the tutorial's section 3 sets,
deploy with the lab's Graceful Restart configuration
([`lab/common/speaker/ironbgpd-gr.toml`](https://github.com/dbrucknr/ironbgp/blob/main/lab/common/speaker/ironbgpd-gr.toml)),
point the client at the speaker, and originate the target with the lab's
block community:

```sh
cd lab/frr-block
export IRONBGP_LAB_SPEAKER_IMAGE=ironbgp-lab:tutorial CLAB_LABDIR_BASE=/tmp
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml containerlab deploy -t topology.clab.yml
export IRONBGP_ADDRESS=http://clab-ironbgp-frr-block-speaker:51200
ironbgp peer list
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
```

**Predict, then check:**

1. Once `peer list` says `Established`, what restart time does FRR report
   for the speaker?
2. After the `originate`, what does FRR's kernel hold for `203.0.113.10/32`,
   and does a ping from the source to `.10` succeed? To `.11`?

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|Received Restart"
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
docker exec clab-ironbgp-frr-block-source ping -c 3 -i 0.2 -W 1 203.0.113.10
docker exec clab-ironbgp-frr-block-source ping -c 3 -i 0.2 -W 1 203.0.113.11
```

<details><summary>Answer</summary>

1. `Received Restart Time(sec): 120`, the `graceful_restart_time` in the
   file. ironbgpd lists IPv4 and IPv6 unicast in its Graceful Restart
   capability only when that time is above 0, and sets the RFC 8538 "N" bit
   with it (`fn build_local_capabilities` in
   [`crates/ironbgpd/src/daemon/capabilities.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/capabilities.rs)).
2. `blackhole 203.0.113.10 proto bgp metric 20`. The ping to `.10` loses
   every packet; the ping to `.11` gets every reply. FRR's import policy
   accepts the route only because of the community and points it at its
   discard route ([tutorial, section 6](../tutorials/containerlab/index.md#6-block-traffic-for-real)).

Only the router's kernel table and the ping prove the block. `ironbgp
peer list` showing `ADV 1` proves even less than "sent": `ADV` is the count of routes in ironbgpd's outbox for that peer (`fn sync_advertised` in `crates/ironbgpd/src/daemon/peer.rs` reads the Adj-RIB-Out lengths), so it can rise before the UPDATE is handed to the session.
`GetExportStatus` reports the handoff (`SENT`); only the router reports
receipt.

</details>

## Lab 2: the line goes dead, then a polite hang-up

Two ways the call can end while ironbgpd keeps running. First, kill the
TCP connection with no NOTIFICATION. Then make FRR hang up politely.

```sh
docker exec clab-ironbgp-frr-block-speaker ss -K -tn state established '( sport = :179 or dport = :179 )'
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

Wait until `ironbgp peer list` shows `Established` again, then:

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "clear bgp 198.51.100.2"
docker logs clab-ironbgp-frr-block-fibmon | grep 203.0.113
```

**Predict:** after `ss -K`, is the route still in FRR's table, and marked
how? After `clear bgp`, does the kernel route disappear, even for a moment?

<details><summary>Answer</summary>

After `ss -K`, FRR keeps the route marked `(stale)`, with "Time until
Graceful Restart stale route deleted", and the kernel route stays. The line
went dead with no NOTIFICATION, and RFC 4724 §4.2 says the receiving
speaker "MUST retain the routes received from the peer" when it "detects
termination of the TCP session". ironbgpd reconnects and re-sends, and
fibmon shows no deletion.

After `clear bgp`, fibmon shows a `Deleted blackhole` line and then the
route again a second or two later. A NOTIFICATION ends Graceful Restart's
protection: RFC 4724 §4, "the normal BGP procedures MUST be followed when
the TCP session terminates due to the sending or receiving of a BGP
NOTIFICATION message", unless both sides set the RFC 8538 "N" bit and the
NOTIFICATION is not a Hard Reset. The tutorial recorded FRR marking the
route `(removed)` here. The route comes back because ironbgpd still holds
it and re-sends it on the new session: only the session ended, not the
daemon.

</details>

## Lab 3: stop ironbgpd in `withdraw` mode

`withdraw` is the default `shutdown_mode` (`enum ShutdownMode` in
[`crates/ironbgpd/src/shutdown/policy.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/policy.rs)),
so the Graceful Restart file you deployed already uses it. Send ironbgpd
SIGTERM. It is the container's main process (the entrypoint ends with
`exec ironbgpd`), so `docker kill -s TERM` delivers the signal to it
directly:

```sh
docker kill -s TERM clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | tail -4
docker inspect -f '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
```

**Predict** three things: the daemon's last log line, its exit status, and
whether FRR's "Last reset" names a NOTIFICATION it received or "Interface
down".

<details><summary>Answer</summary>

What the code says will happen, step by step (`fn shut_down` in
[`crates/ironbgpd/src/shutdown/coordinator.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/coordinator.rs)):

1. The daemon refuses API changes and marks itself not ready
   (`shutting_down`).
2. Each session is sent `SessionCommand::HardStop` with a Cease,
   "Administrative Shutdown" (`fn closing_commands` in `shutdown/policy.rs`).
   If both sides set the "N" bit on the last session, the session wraps that
   Cease in a Hard Reset (`fn hard_reset_if_negotiated` in
   [`crates/ironbgp-session/src/fsm/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/mod.rs)),
   which tells the router to drop our routes even though it is a Graceful
   Restart helper (RFC 8538 §3.1).
3. The daemon then keeps reading the closed connection until FRR ends its
   side, until 250 ms before the 5-second deadline
   ([ADR-075](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-075--a-stop-gives-its-peers-until-just-before-the-deadline-to-end-their-side-and-a-withdraw-stop-that-cannot-confirm-one-exits-3)).
   This is what makes it likely that FRR read the NOTIFICATION before the
   container, and the cable, went away.
4. The last log line is `ironbgpd stopped signal=SIGTERM … mode=withdraw`
   (the `mode` is on the `stop requested` line just above it), and the exit
   status is 0 (`fn exit_code` in
   [`crates/ironbgpd/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/bootstrap.rs)).

So FRR's "Last reset" should name a NOTIFICATION received from the speaker
(Cease; a Hard Reset if "N" was exchanged), in FRR's own wording, and the
route is gone from FRR's table and kernel.

If instead the status is **3**, the log has an `error` line ending
`Exit status 3` and a `close drain expired` line: FRR had not ended its side
by the deadline, so ironbgpd cannot confirm it read the NOTIFICATION.
That is the case ADR-075 exists for. If "Last reset" says "Interface down",
the cable went before FRR processed the NOTIFICATION; either way, in this
lab the route is gone, because the link is.

</details>

## Lab 4: stop ironbgpd in `retain` mode

Make a copy of the Graceful Restart file with `shutdown_mode = "retain"`,
check it with the `ironbgpd` you built, and redeploy with it:

```sh
containerlab destroy -t topology.clab.yml --cleanup
cp ../common/speaker/ironbgpd-gr.toml /tmp/ironbgp-retain.toml
sed -i 's/^graceful_restart_time = 120$/&\nshutdown_mode = "retain"/' /tmp/ironbgp-retain.toml
../../target/debug/ironbgpd check /tmp/ironbgp-retain.toml
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-retain.toml containerlab deploy -t topology.clab.yml
```

`check` prints `/tmp/ironbgp-retain.toml: ok (1 peer, 2 warnings)`: no limit on
originated routes, and no Forwarding State setting, which this lab does not use. Wait for
`Established`, originate the target as in Lab 1, then:

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "N bit"
docker kill -s TERM clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | tail -6
docker inspect -f '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
```

The first command looks for FRR's report of the RFC 8538 "N" bit. FRR's
output format is FRR's own; if it prints nothing, the speaker's log will
tell you instead (see the answer).

**Predict:** which of these does ironbgpd send FRR: a Hard Reset, a plain
Cease, or no NOTIFICATION at all? How can you tell from the speaker's log
alone? What is the exit status?

<details><summary>Answer</summary>

`retain` sends `SessionCommand::StopForRestart` (`fn closing_commands`), and
the session decides from the OPENs of its last Established session
(`fn stop_for_restart` in `ironbgp-session/src/fsm/mod.rs`):

| What was negotiated | What ironbgpd does | What RFC says the router does |
|---|---|---|
| Graceful Restart, both set "N" | a plain Cease (not a Hard Reset) | keeps our routes as stale (RFC 8538 §4: it "MUST follow the rules for the Receiving Speaker") |
| Graceful Restart, FRR did not set "N" | closes the connection with **no NOTIFICATION** | keeps them as stale (RFC 4724 §4.2) |
| no Graceful Restart | a plain Cease | removes them |

ironbgpd sets "N" whenever its restart time is above 0, so which row you
are on depends on FRR. You can tell from the speaker's log: in the second
row the session task logs, at `info`, `closing without a NOTIFICATION:
Graceful Restart without the "N" bit, so the peer keeps our routes as stale
(RFC 4724 §4.2)` (`crates/ironbgp-session/src/transport/mod.rs`; the
lab's `RUST_LOG` includes `ironbgp_session=info`). No such line means the
first row. The design record is
[ADR-026](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-026--a-retain-shutdown-closes-a-graceful-restart-peer-without-n-with-no-notification).

The last line is `ironbgpd stopped …` with `kernel=Some(Retained { routes:
0, unapplied: 0 })` (the lab speaker has `fib_install = false`, so it holds
no kernel routes), and the status is 0: an unconfirmed peer exits 3 only in
`withdraw` mode (`fn unconfirmed_withdrawal` in `shutdown/coordinator.rs`).

**What you will not see here** is the router keeping the route through the
restart. The container's end, and with it the cable, follows the stop at
once, and the tutorial recorded FRR deleting the route on "Interface down".
Record what FRR's table shows; this course makes no prediction for FRR's
handling of a stale route whose link disappears.

</details>

## Lab 5: crash it

Redeploy with the Graceful Restart file (default `withdraw`), originate the
target, then kill ironbgpd with SIGKILL, which no process can catch:

```sh
containerlab destroy -t topology.clab.yml --cleanup
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml containerlab deploy -t topology.clab.yml
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker kill -s KILL clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | tail -3
docker inspect -f '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
```

(Wait for `Established` before the `originate`.) **Predict:** the last log
line, the exit status, and whether FRR received a NOTIFICATION.

<details><summary>Answer</summary>

- There is no `stop requested` or `ironbgpd stopped` line. SIGKILL ends
  the process before any of `fn shut_down` runs. The log ends wherever the
  daemon happened to be.
- Docker reports 137, which is 128 + 9 (signal 9 is SIGKILL); ironbgpd
  never chose an exit status.
- FRR received no NOTIFICATION, so "Last reset" does not name one. As far as
  BGP is concerned the line went dead. On a link that survived, a Graceful
  Restart router would keep the route as stale (RFC 4724 §4.2), as in Lab 2.
  Here the cable goes too, so expect FRR to report the interface.

Nothing was saved: the route was in memory only ("ephemeral", as the CLI
says). After a crash, a controller must originate everything again. Chapter
7 covers the opt-in settings that change what the *next* start tells the
router (`forwarding_state_after_restart`, `forwarding_state_after_crash`,
[ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store)).

</details>

## Lab 6: what comes back

Lab 5 left the speaker dead, so redeploy, wait for `Established`,
originate the target and note the `daemon instance:` line that
`list-originated` prints. Then restart the speaker with the tutorial's own
pair of commands and ask it again:

```sh
containerlab destroy -t topology.clab.yml --cleanup
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml containerlab deploy -t topology.clab.yml
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
ironbgp route list-originated
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml containerlab stop -t topology.clab.yml --node speaker
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-gr.toml containerlab start -t topology.clab.yml --node speaker
ironbgp route list-originated
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

**Predict** the last two outputs once the session is `Established` again.

<details><summary>Answer</summary>

`list-originated` prints `No routes.`, and a `daemon instance:` line with
an identifier different from the one before the restart. FRR says
`% Network not in table`. A new process starts with no originated routes;
the new instance identifier is how a controller notices it must replay. The
route returns only when you (as the controller) originate it again. In a
deployment, `replay_timeout` holds the sessions until the controller has
replayed and called `CompleteReplay`, so the router is not first told about
an empty table (chapter 6,
[ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions)).

</details>

## Clean up

From `lab/frr-block`:

```sh
containerlab destroy -t topology.clab.yml --cleanup
rm -f /tmp/ironbgp-retain.toml
```

## Where the project tests what this lab cannot

[`lab/xrd-restart`](https://github.com/dbrucknr/ironbgp/blob/main/lab/xrd-restart/README.md)
runs the session over a management network that survives the speaker's
restart, against a commercial router image you must obtain separately. Its
`restart.py` stops ironbgpd with SIGTERM in each mode, with SIGKILL, and
as a planned restart, replays the table as a controller would, and judges
from the router's own tables whether the routes were kept or flushed, and
for how long they were missing. Its README lists each scenario and how each
verdict is taken.

## You've got it if you can…

- Say, before running it, whether FRR keeps a Graceful Restart route as
  stale after `ss -K`, after `clear bgp`, and after a `withdraw` stop, and
  cite the RFC clause for each.
- Read a stopped speaker's log and exit status and say whether it stopped
  cleanly, stopped without confirming its peer read the NOTIFICATION, or
  was killed.
- Explain why this lab cannot show `retain` keeping routes at the router,
  and where the project shows it instead.

## Go deeper

- [Tutorial: BGP with ironbgp in containerlab](../tutorials/containerlab/index.md):
  every step of the lab, with recorded output.
- [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md): the rules.
- [Restart and persistence](../how/restart.md) and
  [Supervision, health and shutdown](../how/supervision.md).
- [Health and monitoring](../deploy/health.md#stopping): the stop sequence
  and exit statuses for operators.
- [Troubleshooting](../deploy/troubleshooting.md).
