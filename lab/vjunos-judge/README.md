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

