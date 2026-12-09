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

Stop pathvectord three ways, `withdraw`, `retain` and a crash (SIGKILL), with
a route announced, and see for each one what the router does with that route,
what pathvectord logs, and the exit status it ends with. Then bring it back
and see why a restarted pathvectord on its own is not enough to keep the
route. About 30 minutes.

## The analogy

[Graceful Restart](../../glossary.md#graceful-restart) (RFC 4724) is a
promise made at the start of each phone call: "if this call drops, keep the
lights on while I reboot; I'll tell you when I've re-sent everything". "I've
re-sent everything" is the [End-of-RIB](../../glossary.md#end-of-rib) marker.
While waiting, the neighbour keeps yesterday's road signs up, marked
*stale*.

How pathvectord leaves decides whether that promise applies:

- **`withdraw`**: take your signs down as you leave. pathvectord ends the call
  with a goodbye that says "forget my routes".
- **`retain`**: leave the signs up and ask the neighbour to hold them while
  you are away.
- **SIGKILL**: the line goes dead mid-sentence. No goodbye at all.

## Topology

The lab from Labs 1 and 2, with Graceful Restart turned on in pathvectord's
configuration:

```text
                    docker stop / docker kill ──┐
   your shell ── pathvector CLI ── gRPC ──┐     │
                                          ▼     ▼
                    speaker container: pathvectord is its main process
                      eth1 198.51.100.2
                         │  eBGP session, Graceful Restart time 120 s
                      eth1 198.51.100.1
                    router: FRR, AS 64497  ──▶  kernel: blackhole 203.0.113.10
                                                fibmon logs every change
```

### A caveat about this topology

In this lab, pathvectord is the speaker container's main process: the
entrypoint,
[`lab/common/speaker/entrypoint.sh`](https://github.com/dbrucknr/pathvector/blob/main/lab/common/speaker/entrypoint.sh),
ends with `exec pathvectord`. When pathvectord exits, the container stops, and
its end of the virtual cable to the router goes with it. The tutorial found
that FRR then resets the session for "Interface down" and deletes the route
at once, Graceful Restart or not
([Keep routes across a reset](../../tutorials/containerlab/index.md#keep-routes-across-a-reset-graceful-restart)).

So two things happen at every stop here: first pathvectord's own goodbye (or
none), then the link vanishing. In `withdraw` and `retain`, pathvectord
finishes its goodbye before it exits, so FRR should have acted on it before
the link goes; after a SIGKILL the two are close together. Each step below
says how to tell them apart: FRR's `Last reset` line names the cause. If you
see `Interface down`, you are seeing the lab's cable, not pathvectord's
decision. The [`lab/xrd-restart`](https://github.com/dbrucknr/pathvector/blob/main/lab/xrd-restart/README.md)
lab avoids this by running the session over the management network, which
stays up while the speaker restarts.

## What each stop sends, and its exit status

From `ShutdownMode` and the table in
[`crates/pathvectord/src/shutdown/policy.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/shutdown/policy.rs),
and `fn stop_for_restart` in
[`crates/pathvector-session/src/fsm/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/mod.rs).
"N" is the RFC 8538 bit with which both speakers say "a NOTIFICATION other
than a Hard Reset should not end Graceful Restart". pathvectord sets it
whenever `graceful_restart_time` is above 0 (`fn build_local_capabilities` in
[`crates/pathvectord/src/daemon/capabilities.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/capabilities.rs)).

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
[`crates/pathvectord/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/bootstrap.rs)
decides it for a requested stop:

| Exit status | Meaning |
|---|---|
| 0 | stopped cleanly within `shutdown_deadline` (5 seconds by default) |
| 3 | `withdraw` only: everything was done, but a peer had not closed its side of the connection by the deadline, so it may not have read the Cease ([ADR-075](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-075--a-stop-gives-its-peers-until-just-before-the-deadline-to-end-their-side-and-a-withdraw-stop-that-cannot-confirm-one-exits-3)) |
| 1 | something was not done in time, or a second stop request abandoned the first |
| 137 | not pathvectord's choice: Docker's code for a process killed by SIGKILL (128 + 9) |

`docker stop` sends SIGTERM and waits 10 seconds before it sends SIGKILL.
pathvectord's default `shutdown_deadline` of 5 seconds is chosen to fit inside
that (`DEFAULT_DEADLINE_SECS` in `policy.rs`).

## Steps

Run from `lab/frr-block`, with `PV_LAB_SPEAKER_IMAGE`, `CLAB_LABDIR_BASE` and
`PATHVECTOR_ADDRESS` exported as in Lab 1. Destroy any lab still deployed
from Lab 2 first.

### Step 0: three configuration files

`shutdown_mode` is a `[daemon]` setting, `"withdraw"` (the default) or
`"retain"` (`pub shutdown_mode` in
[`crates/pathvectord/src/config.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/config.rs)).
Make one copy of the Graceful Restart configuration per mode, with the
setting inserted under `[daemon]`, and check each one:

```sh
mkdir -p /tmp/pv-labs
for mode in withdraw retain; do
  sed "/^\[daemon\]/a shutdown_mode = \"$mode\"" \
    ../common/speaker/pathvectord-gr.toml > /tmp/pv-labs/$mode.toml
done
../../target/debug/pathvectord check /tmp/pv-labs/withdraw.toml
../../target/debug/pathvectord check /tmp/pv-labs/retain.toml
```

This step needs `cargo build -p pathvectord` for the `check` command. Each
check prints `ok (1 peer, 0 warnings)`. **Predict:** what does the check say
for `shutdown_mode = "keep"`? (It refuses it: `unknown variant `keep`,
expected `withdraw` or `retain``, and exits 1.)

### Step 1: stop with `withdraw`

Deploy with the `withdraw` file, wait for the session, and announce the
target:

```sh
PV_LAB_SPEAKER_CONF=/tmp/pv-labs/withdraw.toml containerlab deploy -t topology.clab.yml
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|Remote GR Mode|Received Restart|N bit"
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-pv-frr-block-router ip route show exact 203.0.113.10/32
```

**What you should see:** `BGP state = Established`, `Remote GR Mode:
Restart` and `Received Restart Time(sec): 120` (as in the tutorial), and
`blackhole 203.0.113.10 proto bgp metric 20` in the kernel. Note whether an
`N bit` line appears and what it says: the rest of the lab depends on it.

**Predict:** you are about to send SIGTERM. Using the table above, what will
pathvectord send to FRR? Will FRR keep the route as stale or remove it? What
exit code will the container have?

```sh
docker stop clab-pv-frr-block-speaker
docker inspect --format '{{.State.ExitCode}}' clab-pv-frr-block-speaker
docker logs clab-pv-frr-block-speaker 2>&1 | tail -n 5
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker logs clab-pv-frr-block-fibmon | grep 203.0.113
```

**What you should see (predicted):**

- Exit code `0`, and a last log line `pathvectord stopped` with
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
PV_LAB_SPEAKER_CONF=/tmp/pv-labs/retain.toml containerlab deploy -t topology.clab.yml
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-pv-frr-block-router ip route show exact 203.0.113.10/32
```

**Predict:** same questions. If FRR showed `N bit: True` in step 1, what does
pathvectord send this time? If it did not, what then? Does the route stay?

This time stop the node with containerlab, not with `docker stop`.
`containerlab stop --node speaker` parks the node's links so that
`containerlab start --node speaker` in step 3 can restore them; a plain
`docker stop` destroys the speaker's end of the link, and the speaker's
entrypoint (`lab/common/speaker/entrypoint.sh`) waits for `eth1` before it
runs pathvectord, so a node stopped that way cannot come back with a session.
The tutorial uses this same stop/start pair. Like `docker stop`, it stops the
container, which delivers SIGTERM to pathvectord (an assumption about
containerlab's runtime this lab has not yet confirmed; the `pathvectord
stopped` log line below shows whether a SIGTERM arrived).

```sh
PV_LAB_SPEAKER_CONF=/tmp/pv-labs/retain.toml containerlab stop -t topology.clab.yml --node speaker
docker inspect --format '{{.State.ExitCode}}' clab-pv-frr-block-speaker
docker logs clab-pv-frr-block-speaker 2>&1 | grep -E "closing without a NOTIFICATION|pathvectord stopped"
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-pv-frr-block-router ip route show exact 203.0.113.10/32
```

**What you should see (predicted):**

- Exit code `0`. A `retain` stop never exits 3 (ADR-075, decision 4: a peer
  that keeps our routes keeps them with or without the Cease).
- With "N" exchanged: a plain Cease, and no `closing without a NOTIFICATION`
  line. Without "N": that line, `closing without a NOTIFICATION: Graceful
  Restart without the "N" bit, so the peer keeps our routes as stale (RFC 4724
  §4.2)`, logged from the session task in
  [`crates/pathvector-session/src/transport/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/transport/mod.rs).
- At the router, this course makes **no prediction**, and you should record
  what you see. Over a link that survived, RFC 4724 §4.2 (or RFC 8538 §4 with
  "N") would have FRR keep the route marked `(stale)`, with `Time until
  Graceful Restart stale route deleted:` counting down from 120. But here the
  cable disappears right after the goodbye, and the tutorial recorded FRR
  deleting the route on `Interface down` when the speaker container stops
  (see the caveat). What this step reliably shows is pathvectord's side: which
  goodbye it chose, and its exit status.

If you do see the route kept as `(stale)`: **predict, then wait.** What
happens to it after 120 seconds if pathvectord does not come back? (RFC 4724
§4.2: when the Restart Time the peer announced runs out, the receiver deletes
the stale routes. Run the last two commands again after two minutes.)

### Step 3: bring it back, and see why that is not enough

Start the speaker again. `containerlab start` restores the links that
`containerlab stop` parked in step 2; it would not restore links after a
plain `docker stop`:

```sh
PV_LAB_SPEAKER_CONF=/tmp/pv-labs/retain.toml containerlab start -t topology.clab.yml --node speaker
```

If FRR kept the route as stale in step 2, do this within the 120 seconds to
see the stale route meet the new session. If FRR had already deleted it, the
F bit below is still worth reading.

**Predict:** the new pathvectord process starts with nothing originated
(the route was ephemeral). In its first OPEN, will the Forwarding State ("F")
bit be set? What must FRR then do with the stale route?

```sh
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep -E "BGP state|F bit"
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
pathvector route list-originated
```

**What you should see (predicted):** the session Established again, `F bit:
False`, and `% Network not in table`. The F bit is clear on a new process's
first OPEN unless `forwarding_state_after_restart` or
`forwarding_state_after_crash` allows it (`fn first_open_forwarding` in
[`crates/pathvectord/src/daemon/gr_local.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/gr_local.rs)),
and RFC 4724 §4.2 says a receiver that sees F clear "MUST immediately remove
all the stale routes". Even with F set, the new process sends End-of-RIB once
its initial table is out, and End-of-RIB makes FRR remove whatever is still
stale. Either way, `retain` alone keeps the route only until pathvectord comes
back with an empty table.

Originate the route again and it returns. That is the controller's job after
a restart: replay everything, and only then let End-of-RIB go. pathvectord
supports that with `replay_timeout` and `CompleteReplay`
([ADR-019](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-019--restart-of-the-speaker-a-replay-hold-and-a-bounded-measured-gap),
[ADR-062](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions))
and the F bit after a planned restart
([ADR-027](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
The `pathvector` client has no `CompleteReplay` command, so that part needs a
gRPC client; [chapter 6](../06-api-origination.md) and
[chapter 7](../07-restart.md) explain it.

Destroy the lab before the next step:

```sh
containerlab destroy -t topology.clab.yml --cleanup
```

### Step 4: SIGKILL

```sh
PV_LAB_SPEAKER_CONF=/tmp/pv-labs/retain.toml containerlab deploy -t topology.clab.yml
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
```

**Predict:** SIGKILL cannot be caught, so pathvectord's stop sequence never
runs. What does FRR receive? What exit code will Docker report? Does
`shutdown_mode` matter?

```sh
docker kill clab-pv-frr-block-speaker
docker inspect --format '{{.State.ExitCode}}' clab-pv-frr-block-speaker
docker logs clab-pv-frr-block-speaker 2>&1 | tail -n 3
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Last reset"
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

`docker kill` sends SIGKILL by default.

**What you should see (predicted):**

- Exit code `137`, and no `pathvectord stopped` line: the process had no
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

- `withdraw` and `retain` differ in one thing only: whether pathvectord's
  goodbye asks the router to forget its routes or to hold them
  (`policy.rs`). The router makes the decision, under RFC 4724 and RFC 8538.
- To a Graceful Restart peer without "N", a crash and a `retain` stop look
  alike: the connection ends with no NOTIFICATION
  ([ADR-026](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-026--a-retain-shutdown-closes-a-graceful-restart-peer-without-n-with-no-notification)).
  To a peer with "N", `retain` sends a plain Cease, which RFC 8538 §4 treats
  the same way.
- This topology shows pathvectord's side of a stop (its goodbye, its log, its
  exit status) but not a router holding routes over a link that survives;
  `lab/xrd-restart` covers that.
- Exit status 3 is specific to `withdraw`: it means "I said goodbye, but
  cannot confirm the router read it" (ADR-075). Monitoring should treat it as
  a failure to look into.
- Graceful Restart only buys time. A restarted pathvectord starts empty, so
  the routes survive only if a controller replays them before End-of-RIB.

## Cleanup

```sh
containerlab destroy -t topology.clab.yml --cleanup
rm -r /tmp/pv-labs
```

## Optional extra: the same with Cisco XRd

[`lab/xrd-restart`](https://github.com/dbrucknr/pathvector/blob/main/lab/xrd-restart/README.md)
runs these scenarios and more (a planned restart with the F bit, a crash with
the originated-route store, a slow controller) against Cisco XRd vRouter, with
a script that acts as the controller and judges every verdict from the
router. XRd is licensed by Cisco and its image is not redistributable: you
need your own copy, and nothing in this course depends on it.
