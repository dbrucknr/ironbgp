# xrd-judge: every route, judged at Cisco XRd

The [frr-judge](../frr-judge/README.md) lab, with Cisco XRd vRouter as the
receiving router (#287). Everything but the router reader is the same: the
driver and its ledger, the expected state folded from it, the session
capture decoded by tshark, the verdicts, the scenarios and the negative
controls. Read that README first; this one says only what differs.

```text
runner (host) --gRPC--> speaker: ironbgpd, AS 64496, 198.51.100.2, 2001:db8:100::2
   ^                      |   one eBGP session, IPv4 and IPv6 unicast,
   |                      |   over the management network
   |                    router: XRd vRouter, AS 64497, 198.51.100.1, 2001:db8:100::1
   +---- BMP, tcp 11019 --+   (RFC 7854 pre-policy Adj-RIB-In, RFC 9069 Loc-RIB)
 198.51.100.254, the management network's gateway
                        capture: tcpdump of the session (tcp port 179), in the speaker's namespace
```

The speaker's namespace (its management address) belongs to the `netns`
node, which the speaker and the capture join, and its state directory is
`speaker-state/` in the run directory: both outlive the speaker's
container, which `host-loss` destroys (frr-judge's README, "Host loss").

XRd vRouter takes no veth as a data port, so the session runs over XR's
management interface, as in [`../xrd`](../xrd/README.md). Getting XRd, host
settings (hugepages, inotify, CPUs) and why are in that README.

**XRd is Cisco's software under Cisco's licence.** Never commit the image,
push it to any registry, or use it in CI. Figures from XRd runs (latencies,
durations) stay out of this repository; verdicts and procedures may go in.

## How it reads the router

| Record | From | What it is |
|---|---|---|
| `bmp/conn-N.raw` | XRd's BMP client, to a listener in the runner | every BMP message XRd sent, as received |
| `router/final-bmp.json` | the runner | the stream folded: Loc-RIB and pre-policy counts, Peer Up/Down, End-of-RIB markers, problems |
| `router/installed-<f>-*` | `show route <f> summary`, `show cef <f> summary`, and `show bgp`, `show route`, `show cef` per sampled prefix | what XR installed |
| `captures/session.pcap` | tcpdump in the speaker's namespace | the session, as in frr-judge |

**The selected table is Loc-RIB.** RFC 9069 §5: "The Loc-RIB contains all
routes selected by the BGP Decision Process as described in Section 9.1 of
[RFC4271]." Its messages carry "Peer Type: Set to 3 to indicate Loc-RIB
Instance Peer" (§5.1). The judge folds every Route Monitoring message of peer
type 3, last change wins, into the table `judge.rib.*` compares with the
ledger. Loc-RIB "MUST use a 4-byte ASN encoding" (§5.4.1).

**What XR received is the pre-policy Adj-RIB-In.** RFC 7854 §5:
"Pre-policy routes MUST have their L flag clear in the BMP header". The
judge folds the speaker's peer-type-0 messages with the L flag clear; a
Peer Down ("used to indicate that a peering session was terminated",
§4.9) empties it. A route XR received and did not select is one its
import policy refused (the lab has one peer, so nothing else displaces
the speaker's route): that is the table `judge.refusal.*` compares, as
FRR's `filtered-routes` is in frr-judge. XR keeps refused routes for BMP
only with `soft-reconfiguration inbound always` (`router/xrd.cfg`).

XRd 25.2.21 will not monitor Loc-RIB and pre-policy at once: it refuses
`route-monitoring local-rib` beside `route-monitoring inbound pre-policy`
("'route-monitoring local-rib' can be configured only with
route-monitoring inbound post-policy"). So a run monitors Loc-RIB (with
post-policy, which the judge ignores); once the router has settled, the
runner reads Loc-RIB, then switches XR to pre-policy monitoring, which
XR answers with a full pre-policy dump, and reads that
(`router/final-pre-bmp.json`). It waits until the stream has grown and
been quiet for 20 s, longer than XR's 15 s route-monitoring advertisement
interval (`show bgp bmp server 1`).

**BMP framing is read here; BGP is read by tshark.** The runner reads only
BMP's common header (RFC 7854 §4.1: version 3, length, type) and per-peer
header (§4.2: peer type, the V and L flags, the peer address). Each Route
Monitoring PDU ("Following the common BMP header and per-peer header is a
BGP Update PDU", §4.6) is written to a pcap of its own, one message per
frame, and decoded by the same tshark decoder as the session
(`tools/ironbgp-lab/src/judge/bmp.rs`, `wire.rs`). Nothing of ironbgp's own
codec reads either view.

**When the read is complete.** RFC 7854 §3.3: once the router "has sent all
the routes for a given peer, it MUST send an End-of-RIB message for that
peer". The runner reads the stream once XR's `show bgp summary` counts
match the ledger, the stream has been quiet for 2 s and the folded Loc-RIB
matches the ledger, or at the latency limit, as `harness.settle` does in
frr-judge; XR batches Loc-RIB changes on its 15 s advertisement interval,
so the comparison is repeated every 15 s. A stream that ends inside a
message fails `harness.router_read`. A new BMP connection starts with a
full dump (§3.3), so only the last connection is folded.

XRd sends Loc-RIB's IPv4 routes in MP_REACH_NLRI with an IPv4 next hop
(RFC 4760), so the shared decoder accepts AFI 1 there; it reads the session
as before.

**The session.** XRd can reset a session it has just established while it
finishes booting (seen in the lab: a TCP reset, no NOTIFICATION, about a
second after Established). The runner starts a scenario once XR has
reported the session Established in both families for 20 s, and takes the
sessions XR had by then ("Connections established" in `show bgp
neighbor`) as the starting count `judge.sessions` adds the scenario's resets
to. A startup configuration XR refused fails `session.established` at once
(`show configuration failed startup`).

**`restart` waits for the session after the SIGTERM restart.** After
ironbgpd's Cease, XRd reset the speaker's first reconnection and came back
on the next connect retry, later than the scenario's 3 s soak, so the
SIGKILL came before the second session existed and the run had one session
fewer than it counts. The scenario now waits for the session (both
routers) before the soak.

**Scenarios that differ at XRd.** `router-restart` restarts XR's BGP
process with `process restart bgp`. `partition-short` and `partition-long`
cut the veth link of the FRR lab with `tc`; here the session runs over the
management bridge with the controller's API and XR's BMP, so only BGP is
cut: a `tc` filter drops TCP port 179, either way, on the egress of the
speaker's eth0 (from the capture sidecar, which shares its namespace) and
of XR's eth0 (from a one-shot netshoot container in XR's namespace, with
`NET_ADMIN`). Both drop before the capture's tap, so `judge.partition`
still sees only what crossed. The hold time is XR's (`show bgp neighbor`,
"Hold time is ...").

`corrected-peer` gives XR's neighbour `local-as 64511 no-prepend
replace-as` and takes it away again (`router.rs`, `wrong_peer_as`), and
makes it passive with `session-open-mode passive-only`.

`host-loss` silences the speaker's side the same way, BGP alone, from the
`netns` node, and leaves XR's side as it is. The capture shares the `netns`
node's namespace, so it records the whole run, the router's messages to the
lost host included.

**Graceful Restart** (`--graceful-restart`, frr-judge's README) adds
`bgp graceful-restart` with XR's default timers to `router/xrd.cfg`
(`IRONBGP_LAB_ROUTER_CONF` names the file written to the run directory).
XR does not advertise RFC 8538's "N" bit, so after a hold-timer expiry
(`partition-long`, `host-loss`) RFC 4724 §4 has it remove the speaker's
routes, where FRR keeps them. `judge.gr.retained` reads FRR's table during the outage and
does not run here.

**The maximum-prefix scenarios** (`--scenario limits`, frr-judge's README)
write the limit into `router/xrd.cfg`. `limit-discard` leaves
`soft-reconfiguration inbound` out, which Cisco says cannot be combined with
`discard-extra-paths`.

**What XR installed** is judged in two more verdicts, per family:

| Verdict | Fails when |
|---|---|
| `judge.installed.<f>` | the BGP routes in `show route <f> summary`, or CEF's routes from the RIB in `show cef <f> summary` less the RIB's non-BGP routes, differ from the accepted routes the ledger expects; or any of `--samples` (20) prefixes, spread over that set, is not in `show bgp` as the best path from the speaker, in `show route` from BGP, and in `show cef`, each via the speaker's address |

The CEF count is as [`../xrd/measure.py`](../xrd/measure.py) takes it.

## Running it

Requirements: as for frr-judge (Linux, Docker, containerlab, Rust), plus an
XRd vRouter image you obtained and loaded yourself
([`../xrd/README.md`](../xrd/README.md#getting-xrd): download, verify the
signature and the certificate chain, `docker load`), and the host settings
in that README. Only one XRd vRouter fits in the hugepages it sets up, so
nothing else using XRd may run at the same time; the management network's
name and subnet (`198.51.100.0/24`) are fixed.

From a clean checkout:

```sh
export IRONBGP_LAB_ROUTER_IMAGE=<the XRd vRouter tag you loaded>   # e.g. ios-xr/xrd-vrouter:25.2.21
just lab-judge --router xrd --router-image "$IRONBGP_LAB_ROUTER_IMAGE"                     # low
just lab-judge --router xrd --router-image "$IRONBGP_LAB_ROUTER_IMAGE" --scenario all
just lab-judge --router xrd --router-image "$IRONBGP_LAB_ROUTER_IMAGE" --scenario load --routes 200000
just lab-judge-controls --router xrd --router-image "$IRONBGP_LAB_ROUTER_IMAGE"           # baseline, then each control
```

or, with an ironbgpd image already built (`just lab-judge` builds one):

```sh
cargo run -p ironbgp-lab -- judge --router xrd --router-image <tag> \
    --speaker-image <ironbgpd tag> --scenario low,overlap --out <dir outside the repo>
```

Each scenario deploys the lab afresh, so each pays XR's boot (a few minutes;
`--session-timeout` defaults to 900 s for XRd). The runner binds
`198.51.100.254:11019` for BMP once the management network is up; a host
firewall must let XRd reach it.

Every run writes its directory as frr-judge does. Keep runs against XRd out
of the repository: `--out` (or `IRONBGP_LAB_OUT`) defaults to
`$TMPDIR/ironbgp-lab`.

## Negative controls

`just lab-judge-controls --router xrd ...` runs the same cases as frr-judge
(its README, "Negative controls"): `low` with the `drop`, `community`,
`delay` and `duplicate` controls, `flap` with
`withdrawal-lost-before-reset`, `policy-reject` with
`session-lost-after-empty`, and `controller-restart` with
`reconcile-resent`, `corrected-peer` with `no-retry` (the partition
controls are FRR only), and with
`--graceful-restart` the Graceful Restart controls but `gr-withdraw-stop`
(the host-loss controls included). The neighbour shutdown is made at XR
(`router.rs`, `shutdown_neighbor`). Each baseline must pass, and each
control must fail its verdict in both families with nothing but judge
verdicts failing. At XRd `drop` also fails `judge.installed.*` (the RIB
and CEF lack the routes never sent), which is that verdict's control in
the lab. The parsers of XR's answers and the BMP framing and fold have unit
tests, one of them on a stream XRd sent (`bmp.rs`,
`tests/fixtures/judge-xrd-bmp*`).

## Files

| Path | What |
|---|---|
| `topology.clab.yml` | the topology: the management network (fixed name and subnet, gateway `.254`), the `netns` node holding the speaker's namespace, the speaker, XRd, the capture. `IRONBGP_LAB_SPEAKER_STATE` has no default: the runner sets it |
| `router/xrd.cfg` | XR: accept all from the speaker except the refused ranges, `soft-reconfiguration inbound always`, BMP to the runner with Loc-RIB |
| `speaker/entrypoint.sh` | runs ironbgpd and starts it again when it exits, logging each start |
| `capture.sh` | tcpdump of the session on the speaker's eth0, in the `netns` node's namespace |
| `tools/ironbgp-lab/src/judge/router.rs` | the router reader: FRR or XRd, XR's CLI, the BMP listener, the installed checks |
| `tools/ironbgp-lab/src/judge/bmp.rs` | BMP framing, the pcap of its BGP PDUs, the fold |

Not in CI: XRd is never used there.
