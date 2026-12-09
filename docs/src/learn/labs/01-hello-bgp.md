# Lab 1: Hello BGP

> **You'll need to know:** [chapter 1](../01-bgp.md) and
> [chapter 2](../02-session.md) of the course, and the set-up in
> [the containerlab tutorial](../../tutorials/containerlab/index.md#2-install-and-prerequisites)
> (Linux, Docker, containerlab, Rust and `protoc`).

> **Verification status.** Every command on this page is taken from the
> [containerlab tutorial](../../tutorials/containerlab/index.md), sections 2
> to 5, whose output was recorded from real runs of this lab. This page
> arranges them as predict-then-observe steps; it has not itself been run end
> to end as written. Output shown here is the tutorial's, trimmed.

## Goal

Bring up pathvectord next to one FRR router, watch the BGP
[session](../../glossary.md#session) reach Established, read what the two
sides agreed in their [OPEN](../../glossary.md#open) messages, and see one
[route](../../glossary.md#route) arrive at the router. About 20 minutes, most
of it the first image build.

## The analogy

A BGP session is a phone call. Before anyone talks about routes, both sides
introduce themselves (OPEN: "I am AS 64496, this is my ID, and these are the
features I support") and agree how often to say "still there?"
([KEEPALIVE](../../glossary.md#keepalive)) and how long to wait for an answer
before hanging up (the [hold time](../../glossary.md#hold-time)). Once both
are happy the call is *Established*, and they can start putting up road signs:
[UPDATE](../../glossary.md#update) messages saying "to reach these addresses,
go via me".

## Topology

[containerlab](https://containerlab.dev) is a tool that builds a network out
of containers and virtual cables. This lab is `lab/frr-block` in the
repository. Only the top half matters today:

```text
   your shell ── pathvector CLI ── gRPC (management network) ──┐
                                                               ▼
                          speaker: pathvectord, AS 64496
                            eth1 198.51.100.2   2001:db8:100::2
                               │
                               │  one eBGP session (TCP port 179)
                               │  IPv4 and IPv6 routes
                               │
                            eth1 198.51.100.1   2001:db8:100::1
                          router: FRR, AS 64497
                               │
               (source and sink hosts on the router's other links:
                used in Lab 2, ignored here)
```

[eBGP](../../glossary.md#ebgp-and-ibgp) means the two speakers are in
different [autonomous systems](../../glossary.md#autonomous-system-as): AS
64496 and AS 64497, both reserved for documentation.

## Steps

All commands run from the repository root unless a step says otherwise.

### Step 1: build the speaker image and the client

```sh
docker build --target pathvectord -f tools/pathvector-e2e/Dockerfile.pathvectord -t pathvector-lab:tutorial .
cargo build -p pathvector
export PATH="$PWD/target/debug:$PATH"
```

The first build compiles pathvectord inside Docker and takes several minutes.

### Step 2: deploy

**Predict:** containerlab starts one container per node. How many containers
will the lab have? (Count the nodes in `lab/frr-block/topology.clab.yml`.)

```sh
cd lab/frr-block
export PV_LAB_SPEAKER_IMAGE=pathvector-lab:tutorial CLAB_LABDIR_BASE=/tmp
containerlab deploy -t topology.clab.yml
export PATHVECTOR_ADDRESS=http://clab-pv-frr-block-speaker:51200
```

**What you should see:** a table of six containers, all `running`:
`capture`, `fibmon`, `router`, `sink`, `source` and `speaker`, each named
`clab-pv-frr-block-<node>`. `PATHVECTOR_ADDRESS` points the `pathvector`
client at the speaker's management API (port 51200 is `grpc_port` in
[`lab/common/speaker/pathvectord.toml`](https://github.com/dbrucknr/pathvector/blob/main/lab/common/speaker/pathvectord.toml)).

The speaker container's entrypoint,
[`lab/common/speaker/entrypoint.sh`](https://github.com/dbrucknr/pathvector/blob/main/lab/common/speaker/entrypoint.sh),
waits for `eth1`, gives it its addresses, and then `exec`s pathvectord. So
pathvectord is the container's main process: when it exits, the container
stops. Lab 3 depends on that.

### Step 3: is the call up?

**Predict:** in FRR's summary, the `State/PfxRcd` column shows either a state
name (the call is still being set up) or a number (it is Established, and the
number counts the [prefixes](../../glossary.md#prefix) received). pathvectord
has been told to announce nothing yet. What will the column say?

```sh
docker exec clab-pv-frr-block-router vtysh -c "show bgp summary"
```

`vtysh` is FRR's command-line shell; `-c` runs one command.

**What you should see:** one neighbour, `198.51.100.2`, AS `64496`, with `0`
in `State/PfxRcd`, once for IPv4 unicast and once for IPv6 unicast: the
session is Established and nothing has been received. If you see `Idle`,
`Active` or `Connect`, wait a few seconds and run it again: the lab's
configuration retries a failed connection every 5 seconds
(`connect_retry_time = 5`).

### Step 4: what did the OPENs agree?

**Predict:** pathvectord offers a hold time of 90 seconds (its default,
`fn default_hold_time` in
[`crates/pathvectord/src/config.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/config.rs));
FRR's configured hold time is 180. RFC 4271 §4.2 says the session uses the
smaller of the two. What hold time and keepalive interval will FRR report?

```sh
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2"
```

**What you should see** (trimmed):

```text
  BGP state = Established, up for 00:00:09
  Hold time is 90 seconds, keepalive interval is 30 seconds
  Configured hold time is 180 seconds, keepalive interval is 60 seconds
  Neighbor capabilities:
    4 Byte AS: advertised and received
    Extended Message: advertised and received
    Route refresh: advertised and received
    Address Family IPv4 Unicast: advertised and received
    Address Family IPv6 Unicast: advertised and received
    Graceful Restart Capability: advertised and received
      Remote Restart timer is 0 seconds
  Graceful restart information:
    End-of-RIB send: IPv4 Unicast, IPv6 Unicast
    End-of-RIB received: IPv4 Unicast, IPv6 Unicast
```

- **Hold time 90, keepalive 30.** pathvectord takes the smaller offer
  (`self.config.hold_time.min(peer.hold_time)`, in the hold-time negotiation
  of [`crates/pathvector-session/src/fsm/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/mod.rs)),
  and sends a KEEPALIVE every third of it (`fn keepalive_interval`, the
  interval RFC 4271 §10 suggests).
- **Capabilities** are the optional features listed in OPEN
  ([capability](../../glossary.md#capability), RFC 5492). pathvectord's list
  is built by `fn build_local_capabilities` in
  [`crates/pathvectord/src/daemon/capabilities.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/capabilities.rs):
  IPv4 and IPv6 unicast, route refresh, four-byte AS numbers, extended
  messages and Graceful Restart, in that order.
- **Restart timer 0.** This configuration sets no `graceful_restart_time`, so
  pathvectord sends the Graceful Restart capability with no address families:
  it wants [End-of-RIB](../../glossary.md#end-of-rib) markers, but does not
  ask the router to keep its routes if the call drops. Lab 3 changes that.
- **End-of-RIB sent and received** in each family: each side has said "that
  is my whole table" (RFC 4724 §2). Neither had any routes, so the marker was
  all they sent.

### Step 5: the same session, from pathvectord's side

**Predict:** `RCV` counts routes received from the peer, `ACC` the prefixes
whose best path came from that peer, and `ADV` the routes in its outbox (its
Adj-RIB-Out). What are they now?

```sh
pathvector peer list
docker logs clab-pv-frr-block-speaker
```

**What you should see:**

```text
ADDRESS           REMOTE-AS  TYPE  STATE          UPTIME   RCV  ACC  ADV
198.51.100.1          64497  eBGP  Established  00:00:12     0    0    0
```

and, among the log lines:

```text
INFO pathvectord::daemon::peer: session established peer=198.51.100.1 remote_as=64497 hold_time=90 peer_type=ebgp rib_prefixes=0
INFO pathvectord::daemon::route: received IPv4 End-of-RIB marker (RFC 4724 §2) peer=198.51.100.1
INFO pathvectord::daemon::route: received IPv6 unicast End-of-RIB marker (RFC 4724 §2) peer=198.51.100.1
```

The first line is logged by `fn on_established` in
[`crates/pathvectord/src/daemon/peer.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/peer.rs);
the End-of-RIB lines by the UPDATE handling in
[`crates/pathvectord/src/daemon/route.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/route.rs),
which recognises an End-of-RIB marker before any other processing.

### Step 6: one road sign

**Predict:** you are about to ask pathvectord to announce `203.0.113.10/32`
with the [community](../../glossary.md#community) `64496:666`. When FRR shows
the route, what will its [AS_PATH](../../glossary.md#as_path) be: empty,
`64496`, or `64496 64497`?

```sh
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

**What you should see:**

```text
Originated with next hop 198.51.100.2.
  peer 198.51.100.1 is sent next hop 198.51.100.2
note: ephemeral, lost when pathvectord restarts
```

and at the router:

```text
BGP routing table entry for 203.0.113.10/32, version 1
Paths: (1 available, best #1, table default)
  Not advertised to any peer
  64496
    192.0.2.1 from 198.51.100.2 (198.51.100.2)
      Origin IGP, valid, external, best (First path received)
      Community: 64496:666
```

The AS_PATH is `64496`: a route pathvectord originates has an empty AS_PATH
in its own table, and pathvectord adds its own AS when it sends the route to
an eBGP peer (RFC 4271 §5.1.2; `fn prepare_outbound` in
[`crates/pathvector-rib/src/outbound.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/src/outbound.rs)).
The router does not add its own AS to routes it receives; it would add 64497
only when passing the route on. The next hop `192.0.2.1` is not the one
pathvectord sent: FRR's import policy rewrote it. Lab 2 explains why.

## What it teaches

- A session has two halves: the call (OPEN, capabilities, hold time) and the
  conversation (UPDATEs). Both sides report the same session; when they
  disagree about whether it is up, believe the router.
- The negotiated hold time is the smaller of the two offers, and the
  keepalive interval is a third of it.
- End-of-RIB is how each side says "you now have my whole table", even when
  the table is empty.
- An originated route leaves pathvectord with pathvectord's AS in front of
  its AS_PATH.

## Cleanup

Withdraw the route, and destroy the lab if you are not going on to Lab 2
(Lab 2 starts from this state):

```sh
pathvector route withdraw 203.0.113.10/32
containerlab destroy -t topology.clab.yml --cleanup
```

`--cleanup` also removes containerlab's working directory. After it,
`docker ps -aq --filter label=containerlab | wc -l` prints `0` if no other
lab is running on the machine.
