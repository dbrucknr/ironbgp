# Lab

containerlab topologies that judge `ironbgpd` from outside: by what a
receiving router holds and by whether packets arrive (#276, #277). The
testcontainers suite in `ironbgp-e2e` is unchanged; this adds routed
topologies with traffic.

Nothing here proves anything about hardware forwarding, scale, or a
deployment's router. A container lab makes later results reproducible and
shows that the harness can fail.

To watch a soak live in Grafana (daemon, host and the flow diagram), use
`just lab-soak-dashboard RUN_DIR` ([`soak/`](soak/README.md)).

For a session two router hops away, eBGP multihop and RFC 5082 GTSM against
cEOS (#338), use [`ceos-multihop/`](ceos-multihop/README.md).

For Cisco XRd vRouter (#287): how long IOS XR takes to absorb a full table
into BGP, RIB and CEF, how fast an urgent route is installed meanwhile, on the
same session and on a second one, and what the router costs, use
[`xrd/`](xrd/README.md). Its README covers getting XRd and setting up the host
(hugepages, inotify, CPUs).

To judge every route rather than counts or traffic, per address family, in
normal operation, under load and in edge cases (flips, overlaps, batch
boundaries, a controller disconnecting, export policy changes, a session
reset, a daemon restart), against FRR (#287), use
[`frr-judge/`](frr-judge/README.md); against Cisco XRd, from its BMP Loc-RIB
and its RIB and CEF, [`xrd-judge/`](xrd-judge/README.md)
(`--router xrd`); against Juniper vJunos-router, from Junos's JSON, its
forwarding table and pings through it,
[`vjunos-judge/`](vjunos-judge/README.md) (`--router vjunos`).

For hours of loads, steady changes, bursts and quiet against one router,
judged for lost routes, leaked traffic, latency, memory growth and log lines
(#286), use [`soak/`](soak/README.md).

For what the router does with ironbgpd's routes when ironbgpd stops or the
router resets the session (#283), run the judge with `--graceful-restart`
([`frr-judge/`](frr-judge/README.md#graceful-restart---graceful-restart)).

## Topologies: `frr-block` and `ceos-block`

The two are the same lab with a different receiving router: FRR 10.7.1
(`frr-block`) or Arista cEOS (`ceos-block`, tried with 4.32.0F). Node names,
addresses, probes and sidecars are identical.

```text
                runner (host) --gRPC--> speaker: ironbgpd, AS 64496
                                          | eth1 198.51.100.2/24, 2001:db8:100::2/64
                                          |   one eBGP session, IPv4 + IPv6 unicast
                                          | eth1 198.51.100.1/24, 2001:db8:100::1/64
 source --eth1--------------eth2-- router: FRR or cEOS, AS 64497 --eth3-----------eth1-- sink
 192.0.2.130/25         192.0.2.129/25                        203.0.113.1/24       203.0.113.10, .11 /24
 2001:db8:300::2/64     2001:db8:300::1/64                    2001:db8:200::1/64   2001:db8:200::10, ::11 /64

 sidecars in the router's network namespace:
   fibmon   `ip -ts monitor route`: every kernel route change, timestamped
   capture  tcpdump of eth1 (speaker link) and eth3 (destination link)
```

`203.0.113.10` and `2001:db8:200::10` are the targets; `.11` and `::11` are
controls that are never blocked. Addresses and AS numbers are from the
documentation ranges (RFC 5737, RFC 3849, RFC 5398). Deployment values never
go in this directory.

Files:

| Path | What |
|---|---|
| `frr-block/topology.clab.yml`, `ceos-block/topology.clab.yml` | the topologies; every value can be overridden from the environment |
| `frr-block/router/frr.conf`, `ceos-block/router/ceos.cfg` | the receiving router |
| `*/router/controls/` | the router configurations of the negative controls |
| `common/speaker/` | `ironbgpd.toml`, `ironbgpd-gr.toml` (the same with Graceful Restart; `IRONBGP_LAB_SPEAKER_CONF` selects it), and the entrypoint that addresses `eth1` first |
| `common/hosts/probe.py` | sequence-numbered UDP probe sender and sink (also a TCP listener) |
| `common/hosts/capture.sh` | the capture sidecar |

cEOS is not redistributable. Import your own image (`docker import
cEOS-lab-<version>.tar.xz ceos:<version>`) and pass its tag with
`--router-image`; the run records the image ID. The runner refuses to run
cEOS without `--router-image`, and stops before deploying if that image, or
the ironbgpd image, is not available locally. The `ceos:4.32.0F` default
in the topology is only the tag the import command above gives that version,
for deploying by hand.

Every other image is pinned by digest, and the digests are multi-platform
indexes: FRR (`linux/amd64`, `arm64`, `ppc64le`, `s390x`) and
`nicolaka/netshoot` (`linux/amd64`, `arm64`). containerlab pulls them on
the first deploy.
`tools/ironbgp-lab/tests/portable.rs` (part of `cargo test`) fails if a file
under `lab/` or `tools/ironbgp-lab/` names a host path, or if a topology
deploys an image that is neither pinned by digest nor supplied by the user.

### How the router turns a route into a block

Recognition by community, as [#277] specifies and ADR-018 prefers: the
router's import route-map matches the lab block community `64496:666`, sets
the next hop to a discard address (`192.0.2.1`, `2001:db8:ffff::1`), and a
static route sends that address to a blackhole ([RFC 5635] §3.2). zebra
resolves the BGP route through it and installs a kernel `blackhole` route
for the target (checked: `show ip route` reports the resolving next hop as
`blackhole`, and the kernel holds `blackhole 203.0.113.10 proto bgp`).
Everything else from the speaker is rejected. FRR needs
`disable-connected-check` on the session, because the discard address is not
on the link to the speaker.

cEOS is configured the same way (`ip route 192.0.2.1/32 Null0` and a
route-map that sets the next hop); it needs no connected check override.
cEOS-lab forwards through the Linux kernel of its container, so the same
kernel oracle and route monitor apply: it installs
`blackhole 203.0.113.10 proto gated scope nowhere`.

This is the lab's choice, not a deployment decision: how a deployment's
router recognises a block (next hop, community, or both, and which
community) is still open in [#279]. The well-known BLACKHOLE community of
[RFC 7999] is deliberately not used.

## Running it

Requirements: Linux, Docker, containerlab run as root or as a member of the
`clab_admins` group, and Rust. Tested with containerlab 0.83.0, Docker
29.10.1 and Linux 7.2 (x86-64); older versions may work but are untested.
Each run records the versions it ran with.

**macOS is not supported.** Nobody has run the lab there, in a virtual machine
or otherwise. What is known:

- containerlab needs a Linux kernel, so it would have to be a Linux VM with
  Docker, containerlab, Rust and this checkout in it.
  [containerlab's guide](https://containerlab.dev/macos/) describes one. The
  runner has to be in the VM too: it reaches the containers by their addresses.
- On Apple silicon the FRR and `netshoot` images have `arm64` builds. The
  published ironbgpd image is `amd64` only, and the XRd and vJunos images are
  for x86-64.

Not known: whether the ironbgpd image builds and runs on `arm64`, whether such
a VM's kernel has all the lab uses (`drop-session` needs `ss -K`), and whether
its clock and scheduling are steady enough for the deadlines.

From a fresh clone nothing else is needed: `just lab` builds the ironbgpd
image, containerlab pulls the pinned images, and evidence goes to the
system's temporary directory unless `--out` or `IRONBGP_LAB_OUT` says otherwise.
The runner finds the topology from the repository root, so it can be started
from any directory in the checkout.

```sh
just lab            # build a uniquely tagged ironbgpd image, one run
just lab-controls   # the same image: a passing run, then every control
just lab --router ceos --router-image ceos:4.32.0F --cycles 10
```

Or by hand, after building an image:

```sh
docker build --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
    -t ironbgp-lab:$(git rev-parse --short HEAD)-$(date +%s) .
cargo run -p ironbgp-lab -- run --speaker-image <that tag> [--cycles 10]
cargo run -p ironbgp-lab -- run --speaker-image <that tag> --control no-discard
cargo run -p ironbgp-lab -- controls --speaker-image <that tag>
```

Every run gets a unique lab name (`ironbgp-lab-<time>-<pid>`), so runs do not
collide, and writes its evidence to `$IRONBGP_LAB_OUT/<name>` (default
`$TMPDIR/ironbgp-lab/<name>`); a directory inside the repository is
refused. The exit status is 0 only for a pass.

The handbook's [containerlab tutorial](https://dbrucknr.github.io/ironbgp/tutorials/containerlab/index.html)
walks through this lab by hand, command by command.

Deploy, test and cleanup are one command because teardown must not depend on
the operator remembering it. To deploy by hand for debugging:

```sh
cd lab/frr-block
IRONBGP_LAB_NAME=dbg IRONBGP_LAB_SPEAKER_IMAGE=<tag> CLAB_LABDIR_BASE=/tmp containerlab deploy -t topology.clab.yml
# ...
IRONBGP_LAB_NAME=dbg CLAB_LABDIR_BASE=/tmp containerlab destroy -t topology.clab.yml --cleanup
```

### CI

CI's End-to-end job runs, on every pull request and on `main`, against
`frr-block` and the ironbgpd image it has just built:

- `just demo`'s script, and again with a router that refuses the route, which
  must fail;
- `run --cycles 10`, which must pass;
- `run --fault kill-sink`, which must fail, on `harness.helpers`.

Both run directories are uploaded as the artifact `lab-evidence`, whether the
job passed or not, and kept for 30 days. The job's summary page shows what
`ironbgp-lab records` says about them.

## What a run asserts, and from where

The scenario declares every assertion before it starts. A run passes only if
each declared assertion produced at least one result and every result passed
(`tools/ironbgp-lab/src/verdict.rs`). A missing observation, a timeout, output
that does not parse, a helper that dies, an empty capture, or a failed
collection or teardown is a failure with a reason, never a pass.

Oracles are the receiving router and the traffic. `ironbgpd`'s API is only
the driver; its own RIB and logs count for nothing.

| Assertion | Read from |
|---|---|
| `harness.deploy` | `containerlab deploy` |
| `session.established` | the router: `show bgp summary json`, Established in IPv4 and IPv6 unicast (readiness; no sleeps) |
| `api.reachable` | the API answers and nothing is originated yet |
| `harness.probes_started` | the sink and sender logged their first lines |
| `baseline.router_clean` | the router: no BGP route and no kernel route for any target or control |
| `baseline.traffic`, `baseline.tcp` | the probes: every probe arrives for 2 s; TCP connects to all four addresses |
| `api.originate`, `api.withdraw` | the RPC returned OK within 15 s (the driver, not an oracle); a stalled daemon fails the call, and the run still collects evidence and tears down |
| `router.bgp.block_present` | the router: `show bgp <afi> unicast <prefix> json` holds the prefix, best and valid, AS_PATH exactly `64496` (RFC 4271 §5.1.2), community `64496:666`, learned from the speaker |
| `router.fib.discard_present` | the router's kernel: `ip -j route show exact <prefix>` is one `blackhole` route |
| `router.control_untouched` | the router: no BGP or kernel route for the control address |
| `deadline.fib_block`, `deadline.fib_unblock` | the `fibmon` log: the kernel event's own timestamp minus the RPC send time, within `block_latency` / `unblock_latency` (provisionally 5 s) |
| `traffic.target_blocked` | the probes: target probes stop within `block_latency` of the RPC, and none arrives after the first loss until the withdrawal |
| `router.bgp.block_absent`, `router.fib.discard_absent` | the router after the withdrawal |
| `router.session_continuous` | the router (`show bgp neighbors <peer> json`, `show ip bgp neighbors <peer> \| json`), read before the block and after the route is gone: still Established, the same established count, the same TCP ports, an uptime that did not go back. Losing the session also removes the route, so without this a speaker that closed the session instead of withdrawing would pass every absence check |
| `traffic.target_restored` | the probes: the first target probe after the withdrawal arrives within `unblock_latency`, and none after it is lost |
| `traffic.control_unaffected` | the probes: no control probe lost, in either family, for the whole run |
| `final.tcp` | TCP connects to all four addresses again |
| `harness.probe_stream` | both logs parse, every destination was sent probes, no send errors, both helpers logged a clean stop |
| `harness.helpers` | the sender and sink exited 0 when stopped, not before |
| `harness.nodes_running` | every container is still running, exit code 0, no restarts |
| `harness.captures` | both packet captures hold packets |
| `harness.fib_monitor` | the route log parses and is not empty |
| `harness.collection`, `harness.teardown` | every evidence file was written, and [the record](#the-record) made from them is complete and valid (a run without one fails even after the verdict); `containerlab destroy` succeeded and no container of the lab remains |

Deadlines are judged from recorded event times (the kernel's netlink event,
the probe's send and receive times), not from when the runner looked. All
containers share the host clock.

## Negative controls

`ironbgp-lab controls` runs a passing baseline, then each of these. Each
must fail, and on the named assertion: failing for some other reason would not
show that the oracle for that defect works. The named assertion must have run
and failed; a result that is missing (because the deploy or an earlier step
broke) does not count, and fails the sweep with the reason. The one exception
is `skip-assertion`, whose run must show its target missing and nothing else
(`judge_case` in `tools/ironbgp-lab/src/scenario.rs`).

| Control | Defect | Must fail on |
|---|---|---|
| `deny-import` | the router's import policy denies everything | `router.bgp.block_present` |
| `no-fib-install` | a `table-map` keeps BGP routes out of the FIB | `traffic.target_blocked` |
| `no-discard` | the block is installed toward the sink, not the discard address | `traffic.target_blocked` |
| `no-session` | the router expects another AS, so the session never establishes | `session.established` |
| `no-community` | the block is originated without the block community | `router.bgp.block_present` |
| `drop-session` | at each unblock the speaker's BGP connection is killed (`ss -K`) just before the withdrawal, so the route goes with the session | `router.session_continuous` |
| `kill-sender`, `kill-sink` (faults) | a probe helper is killed after the first block | `harness.helpers` |
| `kill-capture`, `kill-fibmon` (faults) | a sidecar is killed after the first block | `harness.nodes_running` |
| `skip-assertion` (fault) | one declared assertion is never recorded | `traffic.control_unaffected` (missing) |
| `incomplete-record` (fault) | the router's version is lost before the record is made; every assertion has passed | `harness.collection` |
| `invalid-record` (fault) | the image's ID is replaced by something that is not one; every assertion has passed | `harness.collection` |

Only a control declared not applicable to a router may be skipped, and it is
listed as `NOT APPLICABLE`: cEOS has no counterpart of FRR's `table-map`
filter, so `no-fib-install` is FRR only. Any other control whose router
configuration is missing is listed as `MISSING` and fails the sweep. The
topology is found from the repository root, so the sweep gives the same answer
from any directory in the checkout.

## Evidence

Each run directory holds `record.json` ([below](#the-record)), `run.json`
(commit and changed files, host, tools, image, parameters, environment),
`identity.json` (what the record says about the run, found out before anything
is deployed), `images.json` (every node's image reference and ID),
`results.json` (schema `ironbgp-lab.run/1`: every assertion result with its
time and evidence, failures, per-cycle RPC times and latencies), `topology/`
(the files deployed), `observations/` (the raw router output each assertion was
decided from), `logs/` (every container), `router/` (running config, BGP and
route tables, version), `probes/` (sender and sink logs), `captures/` and the
containerlab deploy and destroy output.

### The record

Every run of this lab, of the [route judge](frr-judge/README.md) and of the
[soak](soak/README.md) ends by writing `record.json`: the same small file for
all three, schema `ironbgp-lab.record/1`. It says what ran, against what, what
each assertion found, and the SHA-256 of every file in the run directory: the
captures and logs can be deleted, and a copy somebody kept can still be told to
be the one
([ADR-118](../DECISIONS.md#adr-118--one-small-record-per-lab-run-kept-with-the-release-it-is-about)).

A run whose record is incomplete or invalid fails, and leaves `record-error.txt`
in place of the record. What is needed before the run is found out before
anything is deployed. A run that broke early has a record too, which says so;
one that was killed (`SIGKILL`) has none, and `records` below reports it.

`Record::read` in `tools/ironbgp-lab/src/record.rs` is the check, wherever a
record is read. Every field must be there, `null` where the table allows it,
and no other.

| Field | What it holds |
|---|---|
| `schema` | `ironbgp-lab.record/1`. Another set of fields is another number |
| `identity` | what was known before the run: the next seven rows |
| `what` | `run` (the lab's unique name), `category` (`interoperability`, `enforcement`, `recovery` or `sustained-load`), `suite` (`block`, `judge` or `soak`), `scenario`, `scenario_version`, `implementation` (`frr`, `ceos`, `xrd` or `vjunos`), `workload` (how much was asked for), `seed` or null, `parameters` (all of them), `control` (the defect put in on purpose, or null), `other_limits` (limits that are not the lab's own) |
| `started` | seconds since the Unix epoch, as is every time here |
| `harness` | the checkout the lab ran from: `commit`, and `dirty` if files differed |
| `speaker` | ironbgpd's image: `image_id`, and `built_from`, the commit in the tag that the `just` recipes give it, or null for any other tag |
| `topology` | `directory` in the repository (null for a topology of your own), `topology_sha256` of `topology.clab.yml`, `configuration_sha256` over every file in the directory and in `common/`, except Markdown |
| `host` | `architecture`, `kernel`, `processors`, `containerlab` and `docker` versions |
| `catalogue_version` | the version of the suite's assertions: below |
| `judged_by` | the checkout that reached the verdicts. Not the harness's when a soak was judged again |
| `recorded` | when the record was made |
| `implementation_version` | what the router says it is, or null if it was never up |
| `images` | by node: `reference` if it names a digest, else null; `id` |
| `passed`, `interrupted` | the verdict; why the run did not get to its end, or null |
| `assertions` | every assertion of the suite: `id`, `outcome` (`pass`, `fail`, `not_applicable`, `not_run`), `reason` (of the first failure, or why it does not apply; else null), `checked` and `failed` (how many times) |
| `measurements` | by name: `unit`, `count`, `p50`, `p99`, `max`. Latencies; the soak adds memory, descriptors, threads and CPU per cycle |
| `files` | every file of the run directory: `path`, `bytes`, `sha256` |

A record that says `passed` must also have the router's version, the images of
speaker and router, and the suite's captures, logs and results, none empty; and
no assertion that failed or was not run.

**Versions.** `catalogue_version` is raised when an assertion is added, removed
or renamed, or what makes it pass changes; `scenario_version` when a scenario
does something else (`tools/ironbgp-lab/src/catalogue.rs`). Results of
different versions are never counted together.

### What the records of a commit show

```sh
just lab-records                             # HEAD, runs in $IRONBGP_LAB_OUT
just lab-records --commit v0.4.0 evidence-v0.4.0.jsonl
```

For each category it lists how many runs of each scenario passed against each
router, apart for each version, router version and set of parameters (the seed
aside), then every scenario and router with no record: the gaps. A record is
shown but not counted if it is a negative control, was judged by other limits or
by a checkout with uncommitted changes, or was made with such changes or an
image not built from that commit. The exit status is 1 if a run
directory has no valid record; a gap is not an error.

### Keeping records

Records are kept with the release they are about, as one file:

```sh
just lab-records --commit v0.4.0 --export evidence-v0.4.0.jsonl RUN_DIRS...
gh release upload v0.4.0 evidence-v0.4.0.jsonl
```

The raw files stay where the run left them and may be deleted; CI's expire
after 30 days. Nothing goes in the repository. **A record of your own
environment stays with you:** `--export` leaves out any run on a topology that
is not the repository's. Records hold no host name, path or name of an image of
your own, but do read `parameters` before you publish one.

`ironbgp-lab record --dir RUN_DIR` makes a record again from the run's files,
for example when the disk was full at the end.

## Adding a router

The lab's types (`Family`, `Prefix`, `BgpRoute`, `KernelRoute`) are its own
on purpose, not `ironbgp-types`' or `ironbgp-client`'s: the router's
view is parsed and represented independently of ironbgp's code, so a bug in
its prefix, `AS_PATH` or community handling cannot sit on both sides of a
comparison, and the daemon is reached only through `ironbgp-client`, as a
controller reaches it.

The scenario only sees the `Receiver` trait (`tools/ironbgp-lab/src/router.rs`):
session state per family, the BGP route for a prefix, kernel routes for a
prefix, version and diagnostics. `frr.rs` and `ceos.rs` are the two adapters.
A new router is a topology directory with the same node names and addresses,
its configuration and controls, plus an adapter implementing the trait; the
scenario, probes, verdict and evidence do not change. BIRD and GoBGP (#290)
fit the same way. XRd vRouter does not: it takes data ports only as PCI
devices, not veth links, so there is no traffic to probe, and
[`xrd/`](xrd/README.md) measures its control plane alone. A router whose
forwarding is not the Linux kernel of its container (XRd's data plane may
not be) needs its own `kernel_routes` and its own timestamped route log in
place of the `fibmon` sidecar; the traffic oracle stays the same.

[#277]: https://github.com/dbrucknr/ironbgp/issues/277
[#279]: https://github.com/dbrucknr/ironbgp/issues/279
[RFC 5635]: https://www.rfc-editor.org/rfc/rfc5635.html
[RFC 7999]: https://www.rfc-editor.org/rfc/rfc7999.html
