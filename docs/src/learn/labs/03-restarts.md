# Lab 3: Restarts

> **You'll need to know:** [Lab 2](02-originate-withdraw.md), and
> [chapter 7](../07-restart.md) of the course on Graceful Restart and
> `shutdown_mode`.

> **Not yet verified.** These steps have not yet been run end to end against
> the lab. The deploy, originate and `vtysh` commands come from the
> [containerlab tutorial](../../tutorials/containerlab/index.md), whose
> output was recorded from real runs; the stop, kill and restart commands
> (`docker stop`, `docker kill`, `docker inspect`, and the
> `containerlab stop`/`start --node speaker` pair the tutorial uses, here used
> for a `retain` stop) and the `N bit` line of FRR's output are new here. Every "What
> you should see" below is a prediction derived from the code and the RFCs,
> not a recorded output. One known risk is described under
> [A caveat about this topology](#a-caveat-about-this-topology): read it
> before you start. Please report any difference you see.

## Goal

Stop ironbgpd three ways, `withdraw`, `retain` and a crash (SIGKILL), with
a route announced, and see for each one what the router does with that route,
what ironbgpd logs, and the exit status it ends with. Then bring it back
and see why a restarted ironbgpd on its own is not enough to keep the
route. About 30 minutes.

## The analogy

[Graceful Restart](../../glossary.md#graceful-restart) (RFC 4724) is a
promise made at the start of each phone call: "if this call drops, keep the
lights on while I reboot; I'll tell you when I've re-sent everything". "I've
re-sent everything" is the [End-of-RIB](../../glossary.md#end-of-rib) marker.
While waiting, the neighbour keeps yesterday's road signs up, marked
*stale*.

How ironbgpd leaves decides whether that promise applies:

- **`withdraw`**: take your signs down as you leave. ironbgpd ends the call
  with a goodbye that says "forget my routes".
- **`retain`**: leave the signs up and ask the neighbour to hold them while
  you are away.
- **SIGKILL**: the line goes dead mid-sentence. No goodbye at all.

## Topology

The lab from Labs 1 and 2, with Graceful Restart turned on in ironbgpd's
configuration:

```text
                    docker stop / docker kill ──┐
   your shell ── ironbgp CLI ───── gRPC ──┐     │
                                          ▼     ▼
                    speaker container: ironbgpd is its main process
                      eth1 198.51.100.2
                         │  eBGP session, Graceful Restart time 120 s
                      eth1 198.51.100.1
                    router: FRR, AS 64497  ──▶  kernel: blackhole 203.0.113.10
                                                fibmon logs every change
```

### A caveat about this topology

In this lab, ironbgpd is the speaker container's main process: the
entrypoint,
[`lab/common/speaker/entrypoint.sh`](https://github.com/dbrucknr/ironbgp/blob/main/lab/common/speaker/entrypoint.sh),
ends with `exec ironbgpd`. When ironbgpd exits, the container stops, and
its end of the virtual cable to the router goes with it. The tutorial found
that FRR then resets the session for "Interface down" and deletes the route
at once, Graceful Restart or not
([Keep routes across a reset](../../tutorials/containerlab/index.md#keep-routes-across-a-reset-graceful-restart)).

So two things happen at every stop here: first ironbgpd's own goodbye (or
none), then the link vanishing. In `withdraw` and `retain`, ironbgpd
finishes its goodbye before it exits, so FRR should have acted on it before
the link goes; after a SIGKILL the two are close together. Each step below
says how to tell them apart: FRR's `Last reset` line names the cause. If you
see `Interface down`, you are seeing the lab's cable, not ironbgpd's
decision. The judge's XRd lab ([`lab/xrd-judge`](https://github.com/dbrucknr/ironbgp/blob/main/lab/xrd-judge/README.md))
avoids this by running the session over the management network, which
stays up while the speaker restarts.

## What each stop sends, and its exit status

From `ShutdownMode` and the table in
[`crates/ironbgpd/src/shutdown/policy.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/policy.rs),
and `fn stop_for_restart` in
[`crates/ironbgp-session/src/fsm/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/mod.rs).
"N" is the RFC 8538 bit with which both speakers say "a NOTIFICATION other
than a Hard Reset should not end Graceful Restart". ironbgpd sets it
whenever `graceful_restart_time` is above 0 (`fn build_local_capabilities` in
[`crates/ironbgpd/src/daemon/capabilities.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/capabilities.rs)).

| How it stops | Peer with Graceful Restart and "N" | Peer with Graceful Restart, no "N" | What the peer should do (RFC) |
|---|---|---|---|
| SIGTERM, `withdraw` | Cease inside a Hard Reset | Cease | drop our routes (RFC 8538 §3.1; RFC 4724 §4) |
| SIGTERM, `retain` | plain Cease | no NOTIFICATION; the connection is closed | keep them as stale (RFC 8538 §4; RFC 4724 §4.2) |
| SIGKILL | nothing: the kernel closes the socket | the same | keep them as stale (RFC 4724 §4.2) |

A [NOTIFICATION](../../glossary.md#notification) is BGP's goodbye message;
a Cease is the kind that means "I am ending this on purpose" (RFC 4486). A
Hard Reset (RFC 8538 §3) wraps a Cease to say "and do not keep my routes".

The exit status is what the process returns to whoever started it; Docker
reports it as the container's exit code. `fn exit_code` in
[`crates/ironbgpd/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/bootstrap.rs)
decides it for a requested stop:

| Exit status | Meaning |
|---|---|
| 0 | stopped cleanly within `shutdown_deadline` (5 seconds by default) |
| 3 | `withdraw` only: everything was done, but a peer had not closed its side of the connection by the deadline, so it may not have read the Cease ([ADR-075](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-075--a-stop-gives-its-peers-until-just-before-the-deadline-to-end-their-side-and-a-withdraw-stop-that-cannot-confirm-one-exits-3)) |
| 1 | something was not done in time, or a second stop request abandoned the first |
| 137 | not ironbgpd's choice: Docker's code for a process killed by SIGKILL (128 + 9) |

`docker stop` sends SIGTERM and waits 10 seconds before it sends SIGKILL.
ironbgpd's default `shutdown_deadline` of 5 seconds is chosen to fit inside
that (`DEFAULT_DEADLINE_SECS` in `policy.rs`).

## Steps

Remove any lab still deployed from Lab 2 first (`just demo-down`). Run from
`lab/frr-block`, with `export CLAB_LABDIR_BASE=/tmp` and the `ironbgp`
function from Lab 1.

### Step 0: three configuration files

`shutdown_mode` is a `[daemon]` setting, `"withdraw"` (the default) or
`"retain"` (`pub shutdown_mode` in
[`crates/ironbgpd/src/config.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/config.rs)).
Make one copy of the Graceful Restart configuration per mode, with the
setting inserted under `[daemon]`, and check each one:

```sh
mkdir -p /tmp/ironbgp-labs
for mode in withdraw retain; do
  sed "/^\[daemon\]/a shutdown_mode = \"$mode\"" \
    ../common/speaker/ironbgpd-gr.toml > /tmp/ironbgp-labs/$mode.toml
done
../../target/debug/ironbgpd check /tmp/ironbgp-labs/withdraw.toml
../../target/debug/ironbgpd check /tmp/ironbgp-labs/retain.toml
```

This step needs `cargo build -p ironbgpd` for the `check` command. The
checks print `ok (1 peer, 3 warnings)` for `withdraw` and 2 for `retain`: the
one that goes is about what Step 1 shows. **Predict:** what does the check say
for `shutdown_mode = "keep"`? (It refuses it: `unknown variant `keep`,
expected `withdraw` or `retain``, and exits 1.)

### Step 1: stop with `withdraw`

Deploy with the `withdraw` file, wait for the session, and announce the
target:

```sh
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-labs/withdraw.toml containerlab deploy -t topology.clab.yml
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|Remote GR Mode|Received Restart|N bit"
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
```

**What you should see:** `BGP state = Established`, `Remote GR Mode:
Restart` and `Received Restart Time(sec): 120` (as in the tutorial), and
`blackhole 203.0.113.10 proto bgp metric 20` in the kernel. Note whether an
`N bit` line appears and what it says: the rest of the lab depends on it.

**Predict:** you are about to send SIGTERM. Using the table above, what will
ironbgpd send to FRR? Will FRR keep the route as stale or remove it? What
exit code will the container have?

```sh
docker stop clab-ironbgp-frr-block-speaker
docker inspect --format '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | tail -n 5
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker logs clab-ironbgp-frr-block-fibmon | grep 203.0.113
```

**What you should see (predicted):**

- Exit code `0`, and a last log line `ironbgpd stopped` with
  `signal`, `sessions` and `kernel` fields. FRR closes its side of the
  connection after reading a NOTIFICATION, which is what confirms delivery.
  Exit code `3` would mean FRR had not closed its side within the deadline.
- `Last reset` naming a NOTIFICATION received from the speaker, not
  `Interface down`.
- `% Network not in table`, and a `Deleted blackhole 203.0.113.10` line in
  `fibmon`: the signs were taken down.

Destroy the lab before the next step:

```sh
containerlab destroy -t topology.clab.yml --cleanup
```

### Step 2: stop with `retain`

```sh
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-labs/retain.toml containerlab deploy -t topology.clab.yml
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
```

**Predict:** same questions. If FRR showed `N bit: True` in step 1, what does
ironbgpd send this time? If it did not, what then? Does the route stay?

This time stop the node with containerlab, not with `docker stop`.
`containerlab stop --node speaker` parks the node's links so that
`containerlab start --node speaker` in step 3 can restore them; a plain
`docker stop` destroys the speaker's end of the link, and the speaker's
entrypoint (`lab/common/speaker/entrypoint.sh`) waits for `eth1` before it
runs ironbgpd, so a node stopped that way cannot come back with a session.
The tutorial uses this same stop/start pair. Like `docker stop`, it stops the
container, which delivers SIGTERM to ironbgpd (an assumption about
containerlab's runtime this lab has not yet confirmed; the `ironbgpd
stopped` log line below shows whether a SIGTERM arrived).

```sh
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-labs/retain.toml containerlab stop -t topology.clab.yml --node speaker
docker inspect --format '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | grep -E "closing without a NOTIFICATION|ironbgpd stopped"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
```

**What you should see (predicted):**

- Exit code `0`. A `retain` stop never exits 3 (ADR-075, decision 4: a peer
  that keeps our routes keeps them with or without the Cease).
- With "N" exchanged: a plain Cease, and no `closing without a NOTIFICATION`
  line. Without "N": that line, `closing without a NOTIFICATION: Graceful
  Restart without the "N" bit, so the peer keeps our routes as stale (RFC 4724
  §4.2)`, logged from the session task in
  [`crates/ironbgp-session/src/transport/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/mod.rs).
- At the router, this course makes **no prediction**, and you should record
  what you see. Over a link that survived, RFC 4724 §4.2 (or RFC 8538 §4 with
  "N") would have FRR keep the route marked `(stale)`, with `Time until
  Graceful Restart stale route deleted:` counting down from 120. But here the
  cable disappears right after the goodbye, and the tutorial recorded FRR
  deleting the route on `Interface down` when the speaker container stops
  (see the caveat). What this step reliably shows is ironbgpd's side: which
  goodbye it chose, and its exit status.

If you do see the route kept as `(stale)`: **predict, then wait.** What
happens to it after 120 seconds if ironbgpd does not come back? (RFC 4724
§4.2: when the Restart Time the peer announced runs out, the receiver deletes
the stale routes. Run the last two commands again after two minutes.)

### Step 3: bring it back, and see why that is not enough

Start the speaker again. `containerlab start` restores the links that
`containerlab stop` parked in step 2; it would not restore links after a
plain `docker stop`:

```sh
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-labs/retain.toml containerlab start -t topology.clab.yml --node speaker
```

If FRR kept the route as stale in step 2, do this within the 120 seconds to
see the stale route meet the new session. If FRR had already deleted it, the
F bit below is still worth reading.

**Predict:** the new ironbgpd process starts with nothing originated
(the route was ephemeral). In its first OPEN, will the Forwarding State ("F")
bit be set? What must FRR then do with the stale route?

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|F bit"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
ironbgp route list-originated
```

**What you should see (predicted):** the session Established again, `F bit:
False`, and `% Network not in table`. The F bit is clear on a new process's
first OPEN unless `forwarding_state_after_restart` or
`forwarding_state_after_crash` allows it (`fn first_open_forwarding` in
[`crates/ironbgpd/src/daemon/gr_local.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr_local.rs)),
and RFC 4724 §4.2 says a receiver that sees F clear "MUST immediately remove
all the stale routes". Even with F set, the new process sends End-of-RIB once
its initial table is out, and End-of-RIB makes FRR remove whatever is still
stale. Either way, `retain` alone keeps the route only until ironbgpd comes
back with an empty table.

Originate the route again and it returns. That is the controller's job after
a restart: replay everything, and only then let End-of-RIB go. ironbgpd
supports that with `replay_timeout` and `CompleteReplay`
([ADR-019](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-019--restart-of-the-speaker-a-replay-hold-and-a-bounded-measured-gap),
[ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions))
and the F bit after a planned restart
([ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
The `ironbgp` client has no `CompleteReplay` command, so that part needs a
gRPC client; [chapter 6](../06-api-origination.md) and
[chapter 7](../07-restart.md) explain it.

Destroy the lab before the next step:

```sh
containerlab destroy -t topology.clab.yml --cleanup
```

### Step 4: SIGKILL

```sh
IRONBGP_LAB_SPEAKER_CONF=/tmp/ironbgp-labs/retain.toml containerlab deploy -t topology.clab.yml
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
```

**Predict:** SIGKILL cannot be caught, so ironbgpd's stop sequence never
runs. What does FRR receive? What exit code will Docker report? Does
`shutdown_mode` matter?

```sh
docker kill clab-ironbgp-frr-block-speaker
docker inspect --format '{{.State.ExitCode}}' clab-ironbgp-frr-block-speaker
docker logs clab-ironbgp-frr-block-speaker 2>&1 | tail -n 3
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

`docker kill` sends SIGKILL by default.

**What you should see (predicted):**

- Exit code `137`, and no `ironbgpd stopped` line: the process had no
  chance to log one. `shutdown_mode` does not matter, because nothing of the
  stop sequence ran.
- No NOTIFICATION. When the process dies, the kernel closes its socket. Over
  a surviving link RFC 4724 §4.2 would have FRR keep the route as `(stale)`,
  as in the tutorial's `ss -K` step (`NSF peer closed the session`), where
  the container stayed up.
- Here the container stops at the same moment, so as in step 2 this course
  makes no prediction for FRR's table: record `Last reset` and the route. To
  see the connection die *without* the container stopping, use the
  tutorial's `ss -K` step instead.

## What it teaches

- `withdraw` and `retain` differ in one thing only: whether ironbgpd's
  goodbye asks the router to forget its routes or to hold them
  (`policy.rs`). The router makes the decision, under RFC 4724 and RFC 8538.
- To a Graceful Restart peer without "N", a crash and a `retain` stop look
  alike: the connection ends with no NOTIFICATION
  ([ADR-026](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-026--a-retain-shutdown-closes-a-graceful-restart-peer-without-n-with-no-notification)).
  To a peer with "N", `retain` sends a plain Cease, which RFC 8538 §4 treats
  the same way.
- This topology shows ironbgpd's side of a stop (its goodbye, its log, its
  exit status) but not a router holding routes over a link that survives;
  the judge's [Graceful Restart scenarios](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-judge/README.md#graceful-restart---graceful-restart) cover that.
- Exit status 3 is specific to `withdraw`: it means "I said goodbye, but
  cannot confirm the router read it" (ADR-075). Monitoring should treat it as
  a failure to look into.
- Graceful Restart only buys time. A restarted ironbgpd starts empty, so
  the routes survive only if a controller replays them before End-of-RIB.

## Cleanup

```sh
containerlab destroy -t topology.clab.yml --cleanup
rm -r /tmp/ironbgp-labs
```

## Optional extra: the same with Cisco XRd

`just lab-judge --router xrd --graceful-restart --scenario restart,speaker-outage,restarts` runs these stops and more (a `withdraw` stop, `retain` with and
without the F bit, a crash, a controller slower than the replay timeout)
against Cisco XRd vRouter, and judges each from the router
([lab/xrd-judge](https://github.com/dbrucknr/ironbgp/blob/main/lab/xrd-judge/README.md)). XRd is licensed by Cisco and its image is not redistributable: you
need your own copy, and nothing in this course depends on it.
