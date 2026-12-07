# xrd: pathvectord against Cisco XRd vRouter

Issue #287. pathvectord originates a full IPv4 table to Cisco XRd vRouter
(IOS XR in a container), and the lab measures the router's side: how long XR
takes to absorb the table into BGP, its RIB and its FIB (CEF), how long an
urgent single route takes to be installed while it does, whether a second
session gives those routes a faster lane, and what the router container
costs in CPU and memory.

What this shows and does not show is in [Scope](#scope). The results are in
[Results](#results).

```text
 host: measure.py ── pathvector CLI, grpcurl ──► bulk, urgent  :51200 (gRPC)
                  └─ docker exec xr_cli ───────► router         (CLI)
                  └─ /sys/fs/cgroup, /proc ────► router         (CPU, memory)

 management network pv-xrd-mgmt, 198.51.100.0/24 (RFC 5737)
   bulk    198.51.100.2   AS 64496  pathvectord: the table, and urgent routes on the same session
   urgent  198.51.100.3   AS 64496  pathvectord: urgent routes only, on a second session
   router  198.51.100.10  AS 64497  XRd vRouter, MgmtEth0/RP0/CPU0/0
   prometheus 198.51.100.20, 127.0.0.1:9090   both daemons' /metrics and procmon sidecars
```

Lab values only: RFC 5398 AS numbers, RFC 5737 addresses, RFC 6598
`100.64.0.0/10` for the table and RFC 2544 `198.18.0.0/15` for urgent routes,
and the lab block community `64496:666`.

## Why the sessions run over the management interface

XRd vRouter takes its data-plane ports only as PCI devices bound to
`vfio-pci` (or `uio`): it refuses to start with an interface given by its
Linux name ("XRd vRouter does not support specifying interfaces by linux
interface name"). A containerlab link is a veth pair, so it cannot be a
vRouter data port. A lab with data ports needs a VM or physical NICs, an
IOMMU and `vfio-pci`.

This lab measures the control plane, which needs no data port. XRd attaches
the container's `eth0` to `MgmtEth0/RP0/CPU0/0`, in the default VRF, and both
BGP sessions run over it. The speakers are on the same network, one hop away,
so no `ebgp_multihop` is needed. The router accepts only routes with the block
community and sets their next hop to discard (`set next-hop discard`, RFC 5635
§3.2), so every route is installed in the RIB and CEF via `Null0`, as a
blocking router would install it, without depending on the management
interface's forwarding. With no data port there is no packet to forward, so
nothing here measures forwarding.

### containerlab's `cisco_xrd` kind and vRouter

containerlab's documentation for the `cisco_xrd` kind says it supports only
XRd Control Plane, because vRouter needs PCI interfaces
(<https://containerlab.dev/manual/kinds/xrd/>, checked 2026-12-07 with
containerlab 0.83.0). The kind does deploy vRouter with two overrides in
`topology.clab.yml`, both found by starting it:

| Variable | The kind sets | vRouter | The lab sets |
|---|---|---|---|
| `XR_INTERFACES` | `linux:Gi0-0-0-N,xr_name=...` for each link | refuses `linux:` | empty, and the router has no links |
| `XR_MGMT_INTERFACES` | `linux:eth0,xr_name=Mg0/RP0/CPU0/0,chksum,snoop_v4,snoop_v6` | refuses `xr_name` ("Invalid XR_MGMT_INTERFACES entry ... Supported mgmt flags on this platform are: chksum, snoop_v4, snoop_v6, snoop_v4_default_route, snoop_v6_default_route") | `linux:eth0,chksum,snoop_v4` |

The kind still renders the startup configuration as a template, mounts it as
XRd's first-boot configuration, and gives it a persistent `/xr-storage`.

## Host setup

### Getting XRd

XRd is Cisco software under Cisco's licence. It is not redistributable:
**never commit the image, push it to any registry, or use it in CI.** Each
user obtains it themselves:

1. Sign in to <https://software.cisco.com> with a Cisco account that is
   entitled to XRd, and download the XRd vRouter release (this lab was run
   with 25.2.21). The download is a tarball holding the image archive, its
   signature, Cisco's signing certificate (`IOS-XR-SW-XRd.crt`) and a README.
2. Check the signature. Cisco's README gives its own procedure; with OpenSSL:

   ```sh
   # The image was signed with the key in Cisco's certificate:
   openssl smime -verify -binary -inform DER -in <image>.signature \
       -content <image> -certfile IOS-XR-SW-XRd.crt -nointern -noverify > /dev/null
   # expect: Verification successful

   # The certificate was issued by Cisco: see who issued it, fetch that
   # sub-CA and Cisco's root CA from https://www.cisco.com/security/pki/,
   # and check the chain.
   openssl x509 -in IOS-XR-SW-XRd.crt -noout -subject -issuer -dates
   openssl verify -CAfile <cisco-root-ca.pem> -untrusted <cisco-sub-ca.pem> IOS-XR-SW-XRd.crt
   # expect: IOS-XR-SW-XRd.crt: OK
   ```

   The first command alone only shows that the image matches the certificate
   shipped beside it; the second ties that certificate to Cisco's CA. Convert
   a DER `.cer` from Cisco's page with `openssl x509 -inform DER -in x.cer -out x.pem`.
3. Load it and note the tag:

   ```sh
   docker load -i <image>      # prints e.g. "Loaded image: ios-xr/xrd-vrouter:25.2.21"
   ```

The lab takes the tag from `PV_LAB_ROUTER_IMAGE`. There is no default: the
lab does not name an image it does not ship.

### Host settings

Measured on Linux 7.2 (x86-64, 32 logical CPUs, 125 GiB of RAM), Docker
29.10.1, containerlab 0.83.0, XRd vRouter 25.2.21.

| Setting | Needed | Check | Expect |
|---|---|---|---|
| 2 MiB hugepages | 3 GiB free for each vRouter (its data plane's default; `PV_XRD_HUGEPAGE_MB`, at least 1024) | `grep HugePages_ /proc/meminfo` | `HugePages_Total: 1536`, and `HugePages_Free: 1536` before the lab starts |
| `fs.inotify.max_user_instances` | 64000 (`host-check`: enough for 16 XRd) | `sysctl fs.inotify.max_user_instances` | `= 64000` |
| `fs.inotify.max_user_watches` | `host-check` counts about 4,000 per XRd | `sysctl fs.inotify.max_user_watches` | here `1048576`, the distribution's default |
| hyperthreaded CPUs | the CPUs given to XRd must be hyperthread sibling pairs (see [CPU](#cpu)) | `cat /sys/devices/system/cpu/cpu0/topology/thread_siblings_list` | two CPUs, e.g. `0-1` |
| CPU extensions | SSE4.1, SSE4.2, SSSE3 (what Cisco's `host-check` tests) | `grep -o -w -E 'sse4_1\|sse4_2\|ssse3' /proc/cpuinfo \| sort -u` | all three |
| memory | about 4 GiB for an idle vRouter and more with the table; see [Results](#results) | `free -g` | |
| kernel modules | none for this lab. `vfio-pci` is needed only for PCI data ports, which this lab does not use | | |

Set them at runtime (as root):

```sh
sysctl -w vm.nr_hugepages=1536
sysctl -w fs.inotify.max_user_instances=64000
```

To keep them across reboots, create `/etc/sysctl.d/90-xrd.conf`:

```text
vm.nr_hugepages = 1536
fs.inotify.max_user_instances = 64000
```

and apply it with `sysctl --system`. On a host with fragmented memory the
kernel may allocate fewer hugepages than asked at runtime; check
`HugePages_Total` afterwards, or reserve them at boot (`hugepages=1536` on
the kernel command line).

What happens when one is missing:

Every start-up check that fails ends the same way: `docker logs
clab-pv-xrd-router` shows an `[ERROR  ]` line with the reason, then "XRd hit
a critical error during initialization and has aborted launch", and the
container exits with status 1. Seen on this host:

- **A CPU without a hyperthread sibling in the container's set:** "CPU
  sibling detection failed as cpuset 16 in
  /sys/devices/system/cpu/cpu16/topology/thread_siblings_list contains less
  than 2 siblings". The container had every CPU of a hybrid CPU, before the
  topology set `cpu-set`.
- **containerlab's management flags:** "Invalid XR_MGMT_INTERFACES entry"
  (above).

Not reproduced here, but checked by XRd's start-up the same way: no
hugepages, or fewer free than `PV_XRD_HUGEPAGE_MB`. inotify limits that are
too low are not checked at start-up; Cisco's `host-check` and containerlab's
XRd page both ask for them to be raised.

XRd also warns, at every start, that the host's socket buffer settings
(`net.core.rmem_default`, `rmem_max`, `wmem_default`, `wmem_max`,
`optmem_max`, `netdev_max_backlog`) and `net.ipv4.udp_mem` are below its
production minimums: "They may be used in a lab deployment ... Lower values
may result in XR IPC loss and unpredictable behavior, particularly at higher
scale." The results here were measured **without** raising them. Cisco's
minimums, if you want to:

```text
net.core.netdev_max_backlog = 300000
net.core.optmem_max = 67108864
net.core.rmem_default = 67108864
net.core.rmem_max = 67108864
net.core.wmem_default = 67108864
net.core.wmem_max = 67108864
net.ipv4.udp_mem = 1124736 10000000 67108864
```

### Cisco's host check

Cisco's `host-check` (<https://github.com/ios-xr/xrd-tools>, `scripts/host-check`,
Apache-2.0) is the authoritative check:

```sh
curl -fsSLO https://raw.githubusercontent.com/ios-xr/xrd-tools/main/scripts/host-check
python3 host-check -p xrd-vrouter
```

On the host above, with the settings applied, it passes everything this lab
needs. Three results are expected and do not matter here:

- `FAIL -- Interface kernel driver` (`vfio-pci` not loaded) and `SKIP` for
  IOMMU and PCI devices: needed for PCI data ports only.
- `FAIL -- Hugepages`, "only 1GiB hugepages are supported for XRd deployment
  use cases": 2 MiB pages work for a lab. Run while a vRouter is up, it also
  reports the hugepages that vRouter holds as unavailable.
- `ERROR -- Linux Security Modules` when run without root (it cannot read
  `/sys/kernel/security`).

### CPU

The container gets the CPUs in `PV_XRD_CPUSET` (default `0-7`, containerlab's
`cpu-set`), and XR divides them itself. On the host above it gave the control
plane CPUs 0 and 2, the data plane's main thread CPU 4, and one packet thread
CPU 6 (`docker exec clab-pv-xrd-router python3 /opt/cisco/xrd-python/show_status.py`).

vRouter reads the hyperthread siblings of every CPU it is given and refuses to
start if one has none. On a hybrid CPU, where some cores have no hyperthreads
(efficiency cores), give it hyperthreaded cores only. Choose CPUs other work on
the host does not use, or the measurement shares them.

## Running it

```sh
# pathvectord, release build: a debug daemon's timings describe the build.
docker build --target pathvectord -f tools/pathvector-e2e/Dockerfile.pathvectord \
    --build-arg CARGO_PROFILE=release -t pathvector-lab:xrd .
cargo build --release -p pathvector          # the CLI measure.py drives blocks with

cd lab/xrd
export PV_LAB_SPEAKER_IMAGE=pathvector-lab:xrd
export PV_LAB_ROUTER_IMAGE=<the XRd vRouter tag you loaded>
export CLAB_LABDIR_BASE=/tmp                 # containerlab's lab directory
containerlab deploy -t topology.clab.yml
```

XR takes about two minutes to boot. `MgmtEth0/RP0/CPU0/0` comes up about 32 s
after its configuration is applied (its carrier delay), then both sessions
establish. Check from the host:

```sh
docker exec clab-pv-xrd-router /pkg/bin/xr_cli "show bgp ipv4 unicast summary"
# 198.51.100.2 and 198.51.100.3 with a prefix count (0) in the last column
```

Measure, in increasing table size (the table on `bulk` only grows):

```sh
export PV_XRD_CLI=$(git rev-parse --show-toplevel)/target/release/pathvector
./measure.py idle --n 40 --out <dir>/idle               # urgent routes, no table load
./measure.py absorb --count 100000 --out <dir>/100k
./measure.py absorb --count 1000000 --out <dir>/1m
./measure.py absorb --count 2900000 --out <dir>/2.9m
containerlab destroy -t topology.clab.yml --cleanup
```

A run that stops withdraws the urgent routes it originated. If one is
killed instead, `./measure.py clear` withdraws whatever urgent routes either
speaker still originates; `absorb` refuses to start while `urgent` has any.
`./measure.py report <dir>...` prints the tables below from the runs'
`result.json` and `blocks.json`.

Prometheus (<http://127.0.0.1:9090>) holds both daemons' metrics and their
process and socket figures (`procmon.py`, from [`../observe`](../observe/README.md))
for the run.

## How it measures

`measure.py absorb --count N`:

1. Shuts the router's session to `bulk` (`neighbor 198.51.100.2 shutdown`,
   applied with XR's own ZTP helper) and waits until the router holds no
   route from it, in the RIB and in CEF. CEF trails the RIB on withdrawal as
   on installation (by about 20 s for a million routes), so an empty RIB is
   not an empty FIB; the first version of measure.py took it for one, and
   its next run waited for a CEF count it could never reach.
2. Tops `bulk` up to N originated /32s with the block community.
3. Starts the session (`no shutdown`) and, from then until the router has
   absorbed the table, originates an urgent /32 every 0.25 s, alternately on
   `bulk` (the table's session) and on `urgent` (a second session to the same
   router, from a second pathvectord).
4. Polls the router (`show bgp ipv4 unicast summary`, `show route ipv4
   summary`, `show cef ipv4 summary`, about 0.5 s a poll) until BGP, the RIB
   and CEF each hold the table, and samples the router container's cgroup
   (CPU time, memory) and each of its processes' CPU time from `/proc`, every
   0.25 s.
5. Waits until the router holds exactly the table plus every urgent route on
   every layer, then reads, from the router:
   - the time it logged the session up (`%ROUTING-BGP-5-ADJCHANGE ... Up`);
   - for 200 table routes evenly spaced from the first to the last, their
     RIB `Installed` and CEF `Updated` times;
   - for each urgent route, its RIB `Installed` and CEF `Updated` times, and
     that it is the best BGP route with the block community, installed via
     Null0.
6. Withdraws the urgent routes and checks the router no longer holds them.

**Absorb time** is given two ways, both from the router. From the polls: the
first poll at which each layer held N routes, bracketed by the poll before it.
From the router's timestamps: the latest RIB and CEF time among the 200
sampled routes, measured from the session's up time. The polls give the upper
bound, the samples a lower bound and the shape.

**Urgent route latency** is the router's RIB or CEF timestamp minus the host
time just before the RPC was sent. The router container shares the host's
kernel and clock, so the two are on one clock (checked: XR's `show clock`
and the host's agree to the millisecond). Only routes sent between the
session's up time and the last sampled table route's CEF time count as
"during the absorb": a route on `bulk` sent before the session was up waited
for the session, not the table.

The latency includes pathvectord's side: the CLI's RPC, the daemon queueing
the route behind its own table walk to `bulk` (ADR-022), and the wire. On
the `urgent` session pathvectord has nothing else to send, so the difference
between the two sessions is where the table's queue is.

Every verdict comes from the router. A count that never reaches its target, a
route missing or not installed via Null0, a router time earlier than the RPC
that caused it, or a CLI answer that does not parse stops the run with the
reason and exit status 1; any urgent routes still originated are withdrawn.

### Timestamps the router gives, and one it does not

- `show route ipv4 <p> detail`: `Installed Dec  7 20:47:49.968`, to the
  millisecond.
- `show cef ipv4 <p> detail`: `Updated Dec  7 20:47:49.970`, to the
  millisecond.
- `show bgp ipv4 unicast <p>`: `Last Modified: Dec  7 20:47:49.879`. **Not
  usable**: in every run every value had the same milliseconds (`.879` in
  the first), so XR's BGP stamps it from a clock that advances once a second.
  It read up to 0.48 s *before* the RPC that created the route. measure.py
  records it but judges nothing by it.

### Negative controls

`measure.py idle --control <name>` breaks one thing; the run must stop with
the reason.

| Control | Breaks | Must stop on |
|---|---|---|
| `no-community` | urgent routes sent without the block community, so the router's policy drops them | the route oracle: "not a best BGP route with 64496:666 on the router" |
| `late-clock` | each RPC time recorded 1 s late, so the router's install time reads before it | the time-order check: "router times out of order" |

## Results

2026-12-07. pathvectord at `3ac8aa86`, **release build**
(`--build-arg CARGO_PROFILE=release`). XRd vRouter 25.2.21 on CPUs 0-7 of
an x86-64 host with 32 logical CPUs (8 hyperthreaded cores and 16 without),
125 GiB of RAM, Linux 7.2, Docker 29.10.1, containerlab 0.83.0. The host
was shared with other work; its 1-minute load during each run is in the
table. XR gave its control plane CPUs 0 and 2. Socket buffers at the host's
defaults (XRd's warning above). Three runs of each size, in increasing order;
urgent routes every 0.25 s, alternating sessions. Lab defaults otherwise.

### 1. Absorb time

Seconds after the router logged the session up. "Polls" brackets the moment
the router's count first reached the table: after the poll before, by the
end of the poll that saw it. "Last sampled" is the latest RIB or CEF
timestamp among 200 table routes spread over the table.

| Routes | BGP (polls) | RIB (polls) | RIB, last sampled | CEF (polls) | CEF, last sampled | Host load |
|---|---|---|---|---|---|---|
| 100,000 | 0.5–1.3 s | 0.5–1.3 s | 0.49 s | 1.3–2.0 s | 1.77 s | 3.2 |
| 100,000 | 0.0–0.9 s | 0.0–0.9 s | 0.45 s | 1.6–2.4 s | 1.75 s | 3.8 |
| 100,000 | 0.8–1.6 s | 0.8–1.6 s | 0.58 s | 1.6–2.3 s | 1.73 s | 4.2 |
| 1,000,000 | 1.1–2.5 s | 3.9–5.0 s | 4.63 s | 22.0–22.9 s | 22.43 s | 8.6 |
| 1,000,000 | 1.1–2.4 s | 3.8–4.9 s | 4.43 s | 21.9–22.8 s | 22.08 s | 3.5 |
| 1,000,000 | 2.3–3.5 s | 4.9–6.1 s | 4.88 s | 22.6–23.5 s | 22.73 s | 7.0 |
| 2,900,000 | 3.3–4.5 s | 13.1–14.2 s | 13.45 s | 89.3–90.5 s | 89.55 s | 8.6 |
| 2,900,000 | 3.1–4.4 s | 12.7–13.7 s | 12.66 s | 71.3–72.5 s | 71.84 s | 5.3 |
| 2,900,000 | 3.4–4.7 s | 12.2–13.2 s | 12.37 s | 71.7–72.9 s | 71.92 s | 4.7 |

- **BGP** received 2.9M routes in 3–5 s: pathvectord and the session are not
  the limit.
- **RIB** took 4.3–4.9 s per million (12.4–13.5 s for 2.9M).
- **CEF**, XR's FIB, is the narrowest stage by far: 22 s for 1M, 72–90 s for
  2.9M, 32,000–45,000 routes a second. The sampled routes reached CEF
  in table order, at an even rate, after the RIB: a route's place in the
  table decides when it is forwarded.

### 2. Urgent routes during the absorb

Latency from the RPC to the router's RIB `Installed` and CEF `Updated` times,
for routes sent between the session coming up and the table's last sampled
CEF time; all runs of a size pooled. Idle, with no table load: RIB 3.5–3.8 ms
p50 and ≤ 6.4 ms max, CEF 5.7–6.4 ms p50 and ≤ 9.4 ms max (2 × 40 routes).

| Routes | Session | n | RIB p50 | RIB p99 | RIB max | CEF p50 | CEF p99 | CEF max |
|---|---|---|---|---|---|---|---|---|
| 100,000 | bulk (same) | 12 | 3 ms | 477 ms | 477 ms | 703 ms | 1,727 ms | 1,727 ms |
| 100,000 | urgent (second) | 9 | 4 ms | 223 ms | 223 ms | 953 ms | 1,470 ms | 1,470 ms |
| 1,000,000 | bulk (same) | 132 | 4 ms | 4,222 ms | 4,604 ms | 11,149 ms | 22,017 ms | 22,465 ms |
| 1,000,000 | urgent (second) | 132 | 4 ms | 4,345 ms | 4,476 ms | 10,975 ms | 22,206 ms | 22,272 ms |
| 2,900,000 | bulk (same) | 456 | 4 ms | 11,956 ms | 13,206 ms | 38,789 ms | 87,264 ms | 89,311 ms |
| 2,900,000 | urgent (second) | 456 | 4 ms | 11,924 ms | 12,949 ms | 38,659 ms | 87,007 ms | 89,053 ms |

**An urgent route is forwarded only once the whole table is.** In all nine
runs, every urgent route sent during the absorb, on either session, has a
CEF `Updated` time 0–13 ms after the last sampled table route's, with one
exception: a route on the second session sent 15 ms after the first session
came up, before the table reached the RIB, was in CEF 0.3 s later. A route
sent while the RIB was still taking the table (its first 0.5–13 s) was
installed in the RIB 0–3 ms after the table's last sampled route; one sent
after that was in the RIB within milliseconds but waited in CEF behind the
table. Its CEF latency is the time left in the absorb: p50 is about half of
it, max all of it.

### 3. A second session is not a faster lane

The two sessions' figures are the same within the noise, at every size. XR
serialises the RIB and FIB updates of all its BGP sessions: a second session,
from a second speaker, gives an urgent route no way past the table. Whatever
gives urgent routes priority has to keep the table from being in XR's queue
in front of them: not to resend it (Graceful Restart, which this lab did not
test), or to send them first.

### 4. The router's resources

From the container's cgroup and `/proc`, during the absorb (the session's
no-shutdown to the poll that saw CEF complete).

| Routes | XR CPU | of it `vpe_main` | mean cores | top control-plane processes (CPU s) | memory before → peak |
|---|---|---|---|---|---|
| 100,000 | 16.8–18.3 s | 11.7 s | 1.6 | fib_main 1.2, dpc_rm_svr 0.7 | 3.9 → 4.0 GiB |
| 1,000,000 | 68.6–71.9 s | 29.5–31.1 s | 2.3–2.4 | fib_main 13.9–17.3, dpc_rm_svr 6.8–7.6, rib_mgr 3.1–3.2, bgp-io-control 1.7–1.9 | 3.9–5.2 → 6.1 GiB |
| 2,900,000 | 200.7–236.7 s | 81.6–99.9 s | 2.5 | fib_main 53.8–61.3, dpc_rm_svr 20.1–20.3, rib_mgr 10.2–10.9, bgp-io-control 4.5–5.2 | 4.8–6.8 → 10.4 GiB |

- `vpe_main`, the data plane, uses one full core all the time, busy-polling,
  even with no data port (11.7 s of CPU in the 11.5 s of a 100,000-route run). The rest is the
  control plane.
- `fib_main` (CEF) uses about 0.7 of a core during the 2.9M absorb, so CEF
  is not simply short of CPU; `dpc_rm_svr` (the data-plane controller) about
  0.25.
- Memory is the container's cgroup `memory.current` (not including
  hugepages); it does not return to the idle figure after the table is
  withdrawn, so "before" grows across runs. With 2.9M routes, `fib_main`'s
  RSS was 4.3 GiB, `dpc_rm_svr` 2.0 GiB, `bgp-io-control` 1.3 GiB, `rib_mgr`
  1.1 GiB. The data plane also holds 2.8 GiB of hugepages from start.

Raw evidence (CLI answers, polls, samples, per-route timestamps) is kept by
the operator, not committed.

## Scope

- One XRd vRouter release in a container on one shared host. It runs the IOS
  XR control plane (BGP, RIB, CEF) that physical routers run, but its FIB is
  software, and a hardware router programs a forwarding ASIC after CEF:
  hardware FIB programming time and table capacity are not measured here.
- No data-plane traffic: vRouter cannot take a veth as a data port. Whether a
  route blocks traffic is not tested here; the lab's FRR and cEOS topologies
  do that.
- The table is /32s in one range with one set of attributes, so XR packs
  many prefixes in each UPDATE. A table with varied attributes would take
  more UPDATEs and more of XR's time.
- The urgent routes' latency includes pathvectord and the CLI. It is
  end-to-end from the RPC, not XR alone.
- XRd's socket buffer warnings (above) were not acted on.
