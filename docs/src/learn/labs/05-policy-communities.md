# Lab 5: Policy and communities

> **Not yet verified.** These steps have not yet been run end to end. Steps
> that repeat the [containerlab tutorial](../../tutorials/containerlab/index.md)
> (originating with `64496:666`, the router's `Inbound filtered` counter)
> were recorded there from real runs; the BLACKHOLE, NO_EXPORT, router
> configuration and export-policy steps are predictions from the code and
> the lab files. Please report any difference.

> **You'll need to know:** [Lab 1](01-hello-bgp.md) and
> [Lab 2](02-originate-withdraw.md), chapters [3](../03-inbound.md) and
> [5](../05-outbound.md) of the course, and
> [Communities and BLACKHOLE](../../bgp/communities.md).

## Goal

Attach [communities](../../glossary.md#community) to a route ironbgpd
originates, and see three different places a route can be stopped:

1. the **router's import policy** drops it (ironbgpd sent it);
2. a **well-known community** makes ironbgpd itself hold it back (it is
   never sent);
3. **ironbgpd's export policy** for the peer rejects it (it is withdrawn).

Then change the router's policy so it honours the well-known
[BLACKHOLE](../../glossary.md#blackhole) community, and refresh the routes
without resetting the session.

## The analogy

A [community](../../glossary.md#community) is a **sticky label** on a route's
road sign. Labels change nothing by themselves; policy on either side reads
them and decides. `NO_EXPORT` is a label that says **"don't pass this on"**
outside your own network, and ironbgpd obeys it before the sign ever
leaves. `BLACKHOLE` (`65535:666`, RFC 7999) is a label that says "please
drop traffic to this address", which a receiver honours only if it has
agreed to.

## Topology

The standard `lab/frr-block` topology, deployed with the observe lab's
speaker configuration so that `grpcurl` can ask the daemon about a prefix:

```text
                       speaker: ironbgpd, AS 64496
                         export policy for 198.51.100.1 (step 5)
                         NO_EXPORT check before sending   (step 3)
                         eth1 198.51.100.2
                            │  eBGP
                         eth1 198.51.100.1
                       router: FRR, AS 64497
                         route-map IRONBGP-IN-V4 (import policy, steps 1, 2 and 4):
                           permit 10  community 64496:666 → next hop 192.0.2.1
                           deny  100  everything else
                         ip route 192.0.2.1/32 blackhole
```

The router's policy is in
[`lab/frr-block/router/frr.conf`](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-block/router/frr.conf)
(between the `block-policy` anchors). A **route-map** is FRR's name for an
ordered list of policy rules, each `permit` or `deny`, matched top to
bottom; a **community-list** is a named set of communities a route-map can
match.

## Steps

Deploy (from `lab/frr-block`):

```sh
export IRONBGP_LAB_SPEAKER_IMAGE=ironbgp-lab:tutorial CLAB_LABDIR_BASE=/tmp
IRONBGP_LAB_SPEAKER_CONF=../observe/speaker/ironbgpd.toml containerlab deploy -t topology.clab.yml
export IRONBGP_ADDRESS=http://clab-ironbgp-frr-block-speaker:51200
ironbgp peer list
```

Wait for `Established`.

### 1. The label the router expects

```sh
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
```

**Predict:** is the route in FRR's table, and with which next hop?

**What you should see:** as in the
[tutorial](../../tutorials/containerlab/index.md#5-exchange-routes):
`Community: 64496:666`, next hop `192.0.2.1` (FRR's `set ip next-hop`
replaced the one ironbgpd sent), and a `blackhole` kernel route. The
community went out exactly as given: the request's communities become the
route's COMMUNITIES attribute (`fn parse_originate_request` in
[`crates/ironbgpd/src/grpc.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc.rs)).

Withdraw it before the next step:

```sh
ironbgp route withdraw 203.0.113.10/32
```

### 2. The well-known BLACKHOLE label, which this router ignores

Originate the same address with BLACKHOLE and a second, informational label
`64496:100`, but without `64496:666`:

```sh
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 \
  --community 65535:666 --community 64496:100
ironbgp peer list
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp neighbors 198.51.100.2" | grep "Inbound filtered"
```

**Predict:** does ironbgpd send it? Does FRR keep it?

**What you should see:** ironbgpd selected it for the router (`ADV 1` in
`ironbgp peer list`, which counts the peer's Adj-RIB-Out): nothing in ironbgpd's export path treats
BLACKHOLE specially. FRR answers `% Network not in table` and its
`Inbound filtered` count rises: route-map `IRONBGP-IN-V4` permits only
`64496:666`, and its `deny 100` drops everything else. The label is there;
this router's policy does not read it. That is what RFC 7999 §3.1 asks of a
network not using it: "The community SHOULD be ignored, if it is received
by a network that it not using it."

### 3. NO_EXPORT: ironbgpd holds the sign back

`NO_EXPORT` is `65535:65281` (`0xFFFFFF01`, RFC 1997). Originate a second
address with both the router's label and NO_EXPORT:

```sh
ironbgp route originate 203.0.113.11/32 --next-hop 198.51.100.2 \
  --community 64496:666 --community 65535:65281
```

**Predict:** what does the command print under "Originated with next hop"?
Will FRR see it?

**What you should see:**

```text
Originated with next hop 198.51.100.2.
  no established peer has the route yet
```

and `% Network not in table` on the router. ironbgpd accepted the route
into its own table but never sent it. RFC 1997 says routes carrying
NO_EXPORT "MUST NOT be advertised outside a BGP confederation boundary",
and the router is an [eBGP](../../glossary.md#ebgp-and-ibgp) peer. The
check is `fn is_export_suppressed` in
[`crates/ironbgp-rib/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/outbound.rs),
applied in `fn finish_export` in
[`crates/ironbgpd/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/outbound.rs)
after the export policy, "regardless of what the export policy decided".
The CLI line comes from `fn originated_lines` in
[`crates/ironbgp/src/output.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/src/output.rs):
the daemon lists the peers whose [Adj-RIB-Out](../../glossary.md#adj-rib-out)
holds the prefix (`fn advertised_next_hops_v4` in
[`crates/ironbgpd/src/daemon/advertised_next_hop.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/advertised_next_hop.rs)),
and here there are none.

Ask the daemon why:

```sh
docker run --rm -i --network clab \
  fullstorydev/grpcurl@sha256:085e183ca334eb4e81ca81ee12cbb2b2737505d1d77f5e33dabc5d066593d998 \
  -plaintext -d '{"peer_address":"198.51.100.1","prefixes":["203.0.113.11/32"]}' \
  clab-ironbgp-frr-block-speaker:51200 ironbgp.v1.OriginationService/GetExportStatus
```

**What you should see:** `"eligibility": "EXPORT_ELIGIBILITY_SUPPRESSED"`
and `"suppression": "EXPORT_SUPPRESSION_EXPORT_POLICY"`, which the API
defines as "The peer's export policy rejects it, a well-known community
forbids it (RFC 1997), or it may not be sent to this peer at all"
(`enum ExportSuppression` in
[`proto/ironbgp/v1/management.proto`](https://github.com/dbrucknr/ironbgp/blob/main/proto/ironbgp/v1/management.proto)).

Compare with step 2: there the sender's view (`ADV 1`) said "in the outbox",
the router's `Inbound filtered` count showed it arrived, and only the router
knew it was dropped. Here the sender itself withheld it. Always
check both ends.

```sh
ironbgp route withdraw 203.0.113.11/32
```

### 4. Teach the router to honour BLACKHOLE

Add a rule to the router's import policy that treats BLACKHOLE like the lab
label. The route from step 2 is still originated.

```sh
docker exec clab-ironbgp-frr-block-router vtysh \
  -c 'conf t' \
  -c 'bgp community-list standard IRONBGP-RFC7999 seq 5 permit 65535:666' \
  -c 'route-map IRONBGP-IN-V4 permit 20' \
  -c 'match community IRONBGP-RFC7999' \
  -c 'set ip next-hop 192.0.2.1'
```

**Predict:** does `203.0.113.10/32` appear on the router now, without
anything else?

**What you should see:** not yet. FRR applies a changed inbound policy to
routes it receives from now on; the route it already filtered is gone from
its view. Ask the speaker to send everything again with a
**ROUTE-REFRESH** ([glossary](../../glossary.md#route-refresh)), a message
that asks a peer to re-send its routes without resetting the session
(RFC 2918). Both sides advertised the capability (the tutorial's
`Route refresh: advertised and received`):

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "clear bgp ipv4 unicast 198.51.100.2 soft in"
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
docker exec clab-ironbgp-frr-block-router ip route show exact 203.0.113.10/32
ironbgp peer list
```

**What you should see:** the route present with `Community:` showing the
BLACKHOLE value (FRR may print it as `blackhole`) and `64496:100`, next hop
`192.0.2.1`, a `blackhole` kernel route, and the session's `UPTIME` not
reset. FRR may also add `no-advertise` to the route: RFC 7999 §3.2 says a
receiver "SHOULD add the NO_ADVERTISE or NO_EXPORT community" to a
BLACKHOLE route so it does not spread. ironbgpd answers the refresh with
a table walk for that peer (`EXPORT_WALK_REFRESH` in the API; the handler
is in
[`crates/ironbgpd/src/daemon/route_refresh.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/route_refresh.rs)).

### 5. ironbgpd's own export policy

ironbgpd's policy for a peer has a default action, `accept` or `reject`,
that applies to anything no policy term decides. The lab configures
`export_default = "accept"` for the router, because RFC 8212 makes an eBGP
peer's export reject everything by default. Change it at run time:

```sh
ironbgp policy set-export 198.51.100.1 reject
ironbgp policy list
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

**Predict:** does the session reset? What happens to the route on the
router?

**What you should see:** the route disappears from FRR (`% Network not in
table`), and the session stays Established. ironbgpd re-evaluates its
table against the new policy and sends a withdrawal for every route the
peer should no longer have, with no reset (soft reconfiguration; the CLI's
own help says so). `ironbgp policy list` shows the saved change: it is
stored by the daemon and **overrides the configuration file across
restarts**, so put it back:

```sh
ironbgp policy clear 198.51.100.1 export
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

The route returns.

A limitation to know: ironbgpd's configuration has no per-community
policy terms of its own. The policy engine supports first-match terms
([`crates/ironbgp-policy/src/term.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-policy/src/term.rs),
`struct Policy`), but the daemon installs only its built-in terms (for
example RFC 9234 route-leak prevention, in
[`crates/ironbgpd/src/daemon/peering.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/peering.rs))
and the per-peer default actions, set by `import_default`,
`import_default_v6` and `export_default` in the configuration or by
`ironbgp policy`.

## What it teaches

- **A label changes nothing until a policy reads it.** BLACKHOLE travelled
  untouched through ironbgpd and was ignored by the router until the
  router's policy was changed.
- **Three filters, three places, three symptoms.** Router import policy:
  ironbgpd says advertised, the router's `Inbound filtered` rises.
  Well-known community: ironbgpd never puts the route in the peer's
  outbox. Export policy: ironbgpd withdraws it.
- **Policy changes apply without a reset.** On the router, a ROUTE-REFRESH
  re-delivers the routes; on ironbgpd, `set-export` re-walks the table.

## The automated versions

- [`tools/ironbgp-e2e/tests/policy.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/policy.rs):
  `no_export_policy_suppresses_advertisement_to_peer`,
  `soft_reconfig_export_accept_propagates_to_sink` and their neighbours run
  the export-default and soft-reconfiguration cases against real daemons.
- The unit test
  `test_propagate_prefix_no_export_suppresses_ebgp_but_allows_ibgp` in
  [`crates/ironbgpd/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/outbound.rs)
  proves the NO_EXPORT rule for both kinds of peer. Run it with
  `cargo test -p ironbgpd test_propagate_prefix_no_export_suppresses_ebgp_but_allows_ibgp`.
- `just lab-controls` runs the lab with the router's import policy replaced
  by [`router/controls/deny-import.conf`](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-block/router/controls/deny-import.conf),
  and checks that the harness notices the block did not happen
  ([lab/README.md](https://github.com/dbrucknr/ironbgp/blob/main/lab/README.md)).

## Cleanup

```sh
ironbgp route withdraw 203.0.113.10/32
ironbgp policy list          # should print no saved changes
containerlab destroy -t topology.clab.yml --cleanup
```

The router's configuration change lived only in the running container, so
destroying the lab discards it.
