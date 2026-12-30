# vjunos-judge: every route, judged at Juniper vJunos-router

The [frr-judge](../frr-judge/README.md) lab, with Juniper vJunos-router (a
virtual MX) as the receiving router (#287). Everything but the router reader
is the same: the driver and its ledger, the expected state folded from it,
the session capture decoded by tshark, the verdicts, the scenarios and the
negative controls. Read that README first; this one says only what differs.

```text
runner (host) --gRPC--> speaker: ironbgpd, AS 64496, in netns's namespace
   |                      | eth1 198.51.100.2/24, 2001:db8:100::2/64
   |                      |   one eBGP session, IPv4 and IPv6 unicast
   |                      | ge-0/0/0 198.51.100.1/24, 2001:db8:100::1/64
   +------- SSH ------> router: vJunos-router, AS 64497
                          | ge-0/0/1                    | ge-0/0/2, default route
                        source                        sink
                        192.0.2.130                   203.0.113.10, and every
                        2001:db8:300::2               address of the scenarios
                          capture: tcpdump of eth1, in the router container's namespace
```

`source` and `sink` exist only for the forwarding probes (below).

**vJunos-router is Juniper's software under Juniper's licence.** Never
commit the image, push it to any registry, or use it in CI. Figures from
runs against it (latencies, durations, memory) stay out of this repository,
its issues and its PRs; verdicts and procedures may go in.

## Getting and building the image

1. Download the vJunos-router `.qcow2` from Juniper's download page,
   <https://support.juniper.net/support/downloads/?p=vjunos-router>.
   containerlab's documentation says no Juniper account is needed. This lab
   was run with 26.2R1.7.
2. Clone <https://github.com/srl-labs/vrnetlab> and put the file in its
   `juniper/vjunosrouter/` directory.
3. Build. **On an Intel host run `make docker-image`, not plain `make`**:
   plain `make` first runs a third-party privileged container that edits
   the qcow2 so that it boots on AMD hosts. The result is
   `vrnetlab/juniper_vjunos-router:<version>`.

The host needs KVM (`/dev/kvm`); vrnetlab gives the VM 4 CPUs and 5 GB of
memory. Junos boots in minutes, once per scenario.

## How it reads the router

Every read is a Junos command over SSH with `| display json | no-more`
(`tools/ironbgp-lab/src/judge/junos.rs`):

| Record | Command | What it is |
|---|---|---|
| `router/final-rib-<f>.json` | `show route table inet.0 all detail` (`inet6.0`) | the whole table, every protocol, hidden routes included: what Junos selected, and what it refused and why |
| `router/final-received-<f>.json` | `show route receive-protocol bgp 198.51.100.2 table inet.0 all detail` | the speaker's routes as received, before the import policy, refused ones included |
| `router/outage-<n>-rib-<f>.json`, `-received-<f>.json` | the same two commands | the tables read while the session was down, with Graceful Restart; `outage-reads.json` says when |
| `router/installed-<f>.json`, `-summary.json` | `show route forwarding-table family inet table default`, and its `summary` | the forwarding table, and Junos's count of it |

**Why the CLI's JSON and not BMP.** Each of these replies states its own
size, so one reply shows whether it is whole. A BMP stream has no such
count: that it is complete has to be inferred from End-of-RIB markers and
silence, as [xrd-judge](../xrd-judge/README.md) must. It also says nothing
of the forwarding table, or of why a route was refused.

**When a read counts as whole.** Junos's CLI exits 0 over SSH even for a
refused command, and prints the error where the answer would be. So the
exit status shows only that SSH carried the reply. A read is accepted when:

1. the reply is one JSON document, closed, with nothing after it, about the
   table asked for;
2. it holds as many destinations, routes, active routes and hidden routes
   as that table's own header counts (`destination-count`,
   `total-route-count`, `active-route-count`, `hidden-route-count`). This
   is why the whole table is read and not only BGP's routes: the header
   counts the table even when the command filters it;
3. the second reply, made separately, names exactly the prefixes the first
   has from the speaker, with the table's total unchanged.

Anything else is an error and fails `harness.router_read`, and the run with
it. An element given twice in a route is an error too.

**What is compared.** A selected route's attributes come from the table;
its next hop from the route as received, because the import policy replaces
it with `discard`. A selected route that does not discard, whose attributes
in the table differ from those received, or that has a community or path
attribute the reader does not know, fails `judge.rib.attrs.*`. A route
counts as refused only with Junos's reason "Rejected by import policy"; one
hidden for another reason, or held and not selected, fails
`judge.rib.set.*`. Nothing of ironbgp's own codec reads any of it.

## Two more checks: the forwarding table and traffic

| Verdict | Fails when |
|---|---|
| `judge.installed.<f>` | the forwarding table's routes from the routing process are not exactly the accepted routes the ledger expects, each with a discard next hop (`dscd`), plus the lab's default route (Junos adds an IPv6 multicast group of its own); or the reply does not hold as many as Junos's summary counts |
| `judge.forwarding.<f>` | an address under an accepted route (up to `--samples`, 20, spread over the set) answers a ping sent from `source` through the router, or an address whose block was refused or withdrawn, or one that never had one, does not answer |

The probes are ICMP echo at the end of the run: they show that blocks stop
traffic through the virtual forwarding plane and that removed ones no longer do. They do not
measure how fast, and a virtual forwarding plane is not a hardware one.

## What differs in a run

- **The import policy** (`router/vjunos.conf`) accepts by community
  (`64496:*`, which every route of the scenarios has), sets `next-hop
  discard`, and refuses the ranges `model.rs` declares refused; a unit test
  compares the two.
- **Readiness.** Junos can establish the IPv4-carried session before the
  link's IPv6 address has passed duplicate address detection. Until it has,
  Junos hides every IPv6 route ("Protocol nexthop is not on the
  interface"), and accepts them by itself afterwards. A scenario starts once
  the session has been Established for 20 s and the link's IPv6 route is
  active. The sessions Junos had by then are the count `judge.sessions`
  starts from.
- **`router-restart`** is `restart routing`: the routing process, BGP's.
- **The partitions and `host-loss`** cut the link as in frr-judge (`tc` on
  eth1 in the capture's namespace, which is the router container's).
- **`corrected-peer`** sets and deletes `local-as 64511` on the neighbour,
  which is `passive` for the run. A configuration change is accepted only
  when Junos answers `commit complete`.

## Junos as a Graceful Restart helper

`router/vjunos.conf` configures no Graceful Restart, so this is what Junos
26.2R1 does by default. `--graceful-restart` changes only the speaker here.

Two sources. The judge's runs show ironbgpd and Junos together: the OPENs in
the capture, and the table read while the speaker is down
(`judge.gr.retained.*`). What Junos does with an OPEN or an End-of-RIB that
ironbgpd never sends was observed once (2026-12-18) with a scripted speaker:
three routes, each case below played to the router, and its received routes and
forwarding table read about once a second.

**Junos helps without being configured to.** Its OPEN carries the Graceful
Restart capability with the "N" bit of RFC 8538, Restart Time 120 s and no
address family. RFC 4724 §3 gives that form to a speaker that can help a
restarting peer and does not preserve its own forwarding state. `show bgp
neighbor` gives "Stale routes from peer are kept for: 300".

| What the speaker does | What Junos does with its routes | The rule |
|---|---|---|
| Dies (connection closed, no NOTIFICATION), never advertised Graceful Restart | removes them at once | RFC 4271 §8.2.2 |
| Dies, having advertised it | keeps them, marked `Stale`, still discarding in the forwarding table | RFC 4724 §4.2 |
| ... and does not return | removes them when the Restart Time **the speaker advertised** has passed | §4.2, "within the "Restart Time" that the peer advertised previously" |
| ... and returns with the Forwarding State bit clear, or without the address family, or without the capability | removes them as the OPEN arrives, before any update | §4.2, "MUST immediately remove all the stale routes" |
| ... and returns with the bit set | keeps them; a route announced again stops being stale | §4.2 |
| ... then sends End-of-RIB | removes those still stale, at once | §4.2 |
| ... and never sends End-of-RIB | removes those still stale 300 s after the **old session ended**, although the new session is up | RFC 8538 §4.1's stale timer |
| ... and dies again before End-of-RIB | keeps them all, the ones already stale included | RFC 8538 §4.1, "N" exchanged |
| Sends a Cease that is not a Hard Reset, "N" exchanged | keeps them, stale | RFC 8538 §4 |
| Sends the same Cease without having advertised "N" | removes them at once | RFC 4724 §4 |
| Sends a Hard Reset | removes them at once | RFC 8538 §3.2 |
| Goes silent until Junos's Hold Timer expires | keeps them, stale, whether or not the speaker had advertised "N" | RFC 8538 §4 |

Routes the import policy refused are kept and marked the same way, hidden.

So a SIGKILL of ironbgpd with Graceful Restart on leaves every block in
place at Junos. What decides whether they survive the return is the
Forwarding State bit in the new OPEN: ironbgpd sets it once the controller
has called `CompleteReplay` before the session comes up (ADR-073), and the
`restart`, `speaker-outage` and `host-loss` runs show that the table is kept
and ends as the controller's, with nothing stale. Without the bit the router
drops every block and waits for the new table.

**Compared with the other two routers this repository judges:**

| | Junos 26.2R1 | FRR 10.7.1 ([frr-judge](../frr-judge/README.md)) | XRd 25.2.21 ([xrd-judge](../xrd-judge/README.md)) |
|---|---|---|---|
| Helper | by default | configured in the lab (`bgp graceful-restart`) | configured in the lab |
| "N" bit (RFC 8538) | yes | yes | no |
| After its Hold Timer expires (a partition, a lost host) | keeps the routes | keeps them | removes them |
| After a Cease that is not a Hard Reset | keeps them | keeps them | removes them |
| Returns with the Forwarding State bit clear | removes them at once | not recorded here | schedules the purge, and removes only the paths still stale when it runs |
| Upper bound on stale routes | 300 s by default, from the old session's end | 360 s in the lab | 360 s in the lab |

## What a Junos operator should set

From what the lab showed; none of it is needed for the scenarios to pass.

- **Graceful Restart must be turned on at ironbgpd**
  (`graceful_restart_time`, 0 by default). Junos needs nothing to help, but
  with nothing advertised it drops every block the moment ironbgpd stops.
- **Two timers bound an outage at Junos.** It waits for the session as long
  as ironbgpd's `graceful_restart_time` says, and for End-of-RIB 300 s of
  its own, counted from the moment the old session ended. The outage, the
  controller's replay and the whole initial update must fit in the second:
  a route not announced again by then is removed. `stale-routes-time`, under
  `protocols bgp graceful-restart`, raises it.
- **Consider `routing-options graceful-restart` for the router's own
  restarts.** Without it, `restart routing` sent the speaker a Cease and
  the blocks left the forwarding table until the session was back. With it, the
  forwarding table held every block at each read, one every second or two,
  across the same command (the scripted speaker, one run each). The `restart`,
  `router-restart` and `speaker-outage` scenarios also pass with that line
  added to `vjunos.conf`. **Committing it resets the BGP sessions with a Hard
  Reset**, so every block is gone until the table is sent again: do it before
  the router depends on the blocks.
- **An import policy must accept by community and set `next-hop discard`**
  itself. Junos does nothing with a blackhole community on its own, and a
  route accepted without it is forwarded toward the speaker.
- **`show route receive-protocol bgp <speaker> hidden`** lists what the
  policy refused; `show route ... all detail` gives the reason.
- **`prefix-limit`**: above ironbgpd's own limit, and with `drop-excess`, not
  `teardown`, which removes every block and then flaps
  ([frr-judge](../frr-judge/README.md#the-routers-maximum-prefix-limit-limits)).

## Running it

Requirements: as for frr-judge (Linux, Docker, containerlab, Rust), plus KVM,
an SSH client and the image above.

```sh
export IRONBGP_LAB_ROUTER_IMAGE=<the tag you built>   # e.g. vrnetlab/juniper_vjunos-router:26.2R1.7
just lab-judge --router vjunos                        # low
just lab-judge --router vjunos --scenario all
just lab-judge --router vjunos --scenario limits      # the maximum-prefix limit
just lab-judge --router vjunos --graceful-restart --scenario restart,host-loss
just lab-judge-controls --router vjunos               # baselines and controls
```

The runner makes an SSH key for each run, puts its public half in the copy of
`vjunos.conf` in the run directory, and deletes the private half with the
lab. `--session-timeout` defaults to 900 s, for Junos's boot.

Junos refuses new SSH connections past a limit per minute (`system services
ssh rate-limit`, 150 by default), so the runner starts at most two a second.
A refused connection fails the read.

`--out` (or `IRONBGP_LAB_OUT`) must be outside the repository. Keep runs
against vJunos-router there.

## Negative controls

`just lab-judge-controls --router vjunos` runs frr-judge's cases (its README,
"Negative controls"), the partition ones included, and three for what is new
here; `--graceful-restart` runs the Graceful Restart ones.

| Control | Defect | Must fail |
|---|---|---|
| `keep` (`--mutant keep:2`) | the driver records every withdrawal of every 2nd prefix per family and never sends it, so the router is left with routes nobody wants | `judge.rib.set.*` (extra routes; `judge.installed.*` and `judge.forwarding.*` can fail too) |
| `short-read-cut` (`--mutant short-read:1`) | the final reply of `show route` is cut in half | `harness.router_read` |
| `short-read-route` (`--mutant short-read:2`) | the final reply is well-formed JSON with one route taken out; only Junos's own counts can show it | `harness.router_read` |

A missing route is `drop`'s and a wrong attribute `community`'s, as at FRR.
The reader's unit tests (`junos.rs`) use replies from Junos 26.2R1
(`tools/ironbgp-lab/tests/fixtures/vjunos-26.2R1`, lab addresses only), cut at
many points, short of a route, with a wrong count, and with each attribute
changed.

## Files

| Path | What |
|---|---|
| `topology.clab.yml` | the topology. `IRONBGP_LAB_ROUTER_IMAGE`, `IRONBGP_LAB_ROUTER_CONF` and `IRONBGP_LAB_SPEAKER_STATE` have no defaults: the runner sets them |
| `router/vjunos.conf` | Junos: the import policy, the static defaults to the sink, the run's key placeholder |
| `../frr-judge/speaker/entrypoint.sh`, `../frr-judge/capture.sh` | frr-judge's, used as they are |
| `tools/ironbgp-lab/src/judge/junos.rs` | the reader: SSH, the JSON, the completeness checks, the forwarding table and the probes |

Not in CI: the image is never used there.
