# Lab 2: Originate and withdraw

> **You'll need to know:** [Lab 1](01-hello-bgp.md), and ideally
> [chapter 5](../05-outbound.md) and [chapter 6](../06-api-origination.md) of
> the course.

> **Verification status.** Every command on this page is taken from the
> [containerlab tutorial](../../tutorials/containerlab/index.md), sections 5
> and 6, whose output was recorded from real runs of this lab; the automated
> harness (`just lab`, described in
> [lab/README.md](https://github.com/dbrucknr/pathvector/blob/main/lab/README.md))
> checks the same block and unblock on every run. This page arranges them as
> predict-then-observe steps; it has not itself been run end to end as
> written.

## Goal

Announce a route in each address family through the `pathvector`
command-line client, follow it from pathvectord's API to the router's BGP
table, its routing table and its Linux kernel, see it stop traffic to one
address, and take it away again. About 15 minutes on a deployed lab.

## The analogy

An [UPDATE](../../glossary.md#update) is a road sign: "to reach
`203.0.113.10`, go via me". [Originating](../../glossary.md#origination) a
route means pathvectord puts up a sign of its own, rather than passing on one
it was given. A [withdrawal](../../glossary.md#withdrawal) takes the sign
down. The sign also carries a sticky label, the
[community](../../glossary.md#community) `64496:666`. pathvectord does not
know what the label means; the router's policy does, and in this lab it
means "send this traffic nowhere".

## Topology

The whole lab this time, because the traffic hosts matter:

```text
                your shell ── pathvector CLI ── gRPC ──┐
                                                       ▼
                                  speaker: pathvectord, AS 64496
                                    eth1 198.51.100.2   2001:db8:100::2
                                       │  eBGP session
                                    eth1 198.51.100.1   2001:db8:100::1
 source ── eth1 ───────── eth2 ── router: FRR, AS 64497 ── eth3 ───────── eth1 ── sink
 192.0.2.130          192.0.2.129                     203.0.113.1          203.0.113.10 (target)
 2001:db8:300::2      2001:db8:300::1                 2001:db8:200::1      203.0.113.11 (control)
                                                                           2001:db8:200::10, ::11

 fibmon: shares the router's network stack and prints every kernel route change
```

The sink has two addresses per family. `.10` / `::10` is the target; `.11` /
`::11` is a control that must never be affected.

## Steps

Start from a deployed lab with nothing originated: Lab 1 up to step 5, or
Lab 1 with its cleanup's `withdraw` but not its `destroy`. Run from
`lab/frr-block` with `PATHVECTOR_ADDRESS` set as in Lab 1.

### Step 1: traffic flows before any route

**Predict:** the router has a connected route to `203.0.113.0/24` on `eth3`.
Will a ping from the source to the target get through?

```sh
docker exec clab-pv-frr-block-source ping -c 3 -i 0.2 203.0.113.10
```

**What you should see:** `3 packets transmitted, 3 received, 0% packet
loss`, with `ttl=63`: the packet crossed one router.

### Step 2: originate in both families

**Predict:** for IPv6 you will pass `--next-hop ::`, which means "pathvectord
itself". Which IPv6 address will pathvectord actually send as the
[next hop](../../glossary.md#next-hop)? (Look at `local_ipv6` in
[`lab/common/speaker/pathvectord.toml`](https://github.com/dbrucknr/pathvector/blob/main/lab/common/speaker/pathvectord.toml);
the session itself runs over IPv4.)

```sh
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
pathvector route originate 2001:db8:200::10/128 --next-hop :: --community 64496:666
pathvector route list-originated
```

**What you should see:**

```text
Originated with next hop 198.51.100.2.
  peer 198.51.100.1 is sent next hop 198.51.100.2
note: ephemeral, lost when pathvectord restarts
Originated with next hop ::.
  peer 198.51.100.1 is sent next hop 2001:db8:100::2
note: ephemeral, lost when pathvectord restarts
PREFIX               PEER             NEXT-HOP         AS-PATH              ORIGIN  MED
203.0.113.10/32      local            198.51.100.2     —                    IGP     —
2001:db8:200::10/128 local            —                —                    IGP     —
```

- The IPv6 route is sent with `2001:db8:100::2`. pathvectord's own next hop
  is the session's local address in the route's family; this session has
  only an IPv4 address, so it falls back to `local_ipv6`
  ([ADR-076](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-076--our-own-next-hop-is-the-sessions-local-address-in-the-routes-family-local_ipv6-and-the-router-id-are-fallbacks-and-a-missing-ipv6-next-hop-is-reported)).
- **Ephemeral** means the route lives only in pathvectord's memory
  (the `EPHEMERAL` note in
  [`crates/pathvector/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector/src/main.rs)).
  Lab 3 shows what that means for a restart.
- The CLI calls the `OriginateRoute` RPC; the daemon's handler is
  `fn originate_route` in
  [`crates/pathvectord/src/grpc.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/grpc.rs),
  which puts the route into the [Loc-RIB](../../glossary.md#loc-rib) through
  `fn originate_route` / `fn originate_route_v6` in
  [`crates/pathvectord/src/daemon/origination.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/origination.rs).
  From there it goes out to each peer as [chapter 5](../05-outbound.md)
  describes.

### Step 3: the router's three tables

**Predict:** the router keeps three views of a route: its BGP table (what BGP
learned), its routing table (what it chose to use), and the Linux kernel's
table (what actually forwards packets, the [FIB](../../glossary.md#fib)).
Will the route be in all three? What next hop will the kernel use?

```sh
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-pv-frr-block-router vtysh -c "show ip route 203.0.113.10/32"
docker exec clab-pv-frr-block-router ip route show exact 203.0.113.10/32
docker exec clab-pv-frr-block-router ip -6 route show exact 2001:db8:200::10/128
```

**What you should see:** the BGP entry from Lab 1 (AS_PATH `64496`,
community `64496:666`, next hop `192.0.2.1`); `show ip route` with
`Known via "bgp"`, `Status: Installed` and `unreachable (blackhole)`; and in
the kernel:

```text
blackhole 203.0.113.10 proto bgp metric 20
blackhole 2001:db8:200::10 dev lo proto bgp metric 20 pref medium
```

The router's import policy in
[`lab/frr-block/router/frr.conf`](https://github.com/dbrucknr/pathvector/blob/main/lab/frr-block/router/frr.conf)
accepts a route from the speaker only if it carries `64496:666`, and sets its
next hop to `192.0.2.1` (IPv4) or `2001:db8:ffff::1` (IPv6). A static route
sends those addresses to a blackhole, a
[discard route](../../glossary.md#discard-route). This is remote triggered
black hole filtering (RFC 5635), explained in
[Why blocking by route works](../../start/index.md#why-blocking-by-route-works).

### Step 4: traffic stops, for one address only

**Predict:** the target and the control are on the same host and the same
link. Which pings succeed now?

```sh
docker exec clab-pv-frr-block-source ping -c 3 -i 0.2 -W 1 203.0.113.10
docker exec clab-pv-frr-block-source ping -c 3 -i 0.2 -W 1 2001:db8:200::10
docker exec clab-pv-frr-block-source ping -c 3 -i 0.2 -W 1 203.0.113.11
```

**What you should see:** 100% loss to both targets, 0% loss to the control.
A `/32` is the most specific route there is, so it wins over the connected
`/24` for that one address
([longest-prefix match](../../glossary.md#longest-prefix-match)), and leaves
the other addresses alone.

### Step 5: take the signs down

**Predict:** after the withdrawals, will FRR keep anything about the route?
How many lines for `203.0.113` will `fibmon` have logged in total?

```sh
pathvector route withdraw 203.0.113.10/32
pathvector route withdraw 2001:db8:200::10/128
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-pv-frr-block-router ip route show exact 203.0.113.10/32
docker logs clab-pv-frr-block-fibmon | grep 203.0.113
docker exec clab-pv-frr-block-source ping -c 3 -i 0.2 -W 1 203.0.113.10
```

**What you should see:** `% Network not in table`; no kernel route (the
command prints nothing); two `fibmon` lines for this round, one adding the
`blackhole` route and one `Deleted blackhole …`, each with its own
timestamp; and the ping gets through again. If you also did Lab 1's step 6
on this deployment, `fibmon` shows that round's pair too.

`pathvector route withdraw` calls `fn withdraw_originated_route` in
[`crates/pathvectord/src/grpc.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/grpc.rs),
which removes the route from the Loc-RIB (`fn withdraw_originated_route` in
[`crates/pathvectord/src/daemon/origination.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/origination.rs));
each peer that had been sent it is then sent a withdrawal.

### Step 6: what does "advertised" prove?

**Predict:** originate the target again, but *without* the community. Will
pathvectord say it advertised the route? Will the router have it?

```sh
pathvector route originate 203.0.113.10/32 --next-hop 198.51.100.2
pathvector peer list
docker exec clab-pv-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-pv-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Inbound filtered"
pathvector route withdraw 203.0.113.10/32
```

**What you should see:** `ADV 1` in `pathvector peer list`, but `% Network
not in table` at the router, and `Inbound filtered: 1`. The router received
the route, so pathvectord did send it, and the router's import policy threw
it away. (`ADV` on its own only says the route is in pathvectord's outbox for
that peer, the Adj-RIB-Out (`fn sync_advertised` in
[`crates/pathvectord/src/daemon/peer.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/peer.rs));
it can rise before the UPDATE is handed to the session. `Inbound filtered`
is what proves it arrived.) The
sender's view alone would have told you the block worked.
[Chapter 6](../06-api-origination.md) makes the same point about what
`GetExportStatus` can and cannot prove.

## What it teaches

- Originating a route is a management request; what happens to it at the
  router is decided by the router's policy, not by pathvectord.
- A route has to reach three places at the router (BGP table, routing table,
  kernel) before it affects traffic. Check the one that matters for your
  question: here, the kernel and the pings.
- Withdrawing is as visible as announcing: the route leaves all three
  places, and traffic flows again.
- "Advertised" means "sent", not "accepted". Always check the receiver.

## Cleanup

Make sure nothing is left originated, then destroy the lab unless you are
going on to Lab 3 (which redeploys with a different configuration anyway):

```sh
pathvector route list-originated
containerlab destroy -t topology.clab.yml --cleanup
```
