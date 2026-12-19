# Deploying ironbgp

> **You'll need to know:** what a [BGP](../glossary.md#bgp) [session](../glossary.md#session)
> is and how to start the daemon ([Start here](../start/index.md),
> [Running the daemon and CLI](../commands/daemon-cli.md)).

`ironbgpd` is one process that keeps BGP sessions with routers, holds the
[routes](../glossary.md#route) it learns or [originates](../glossary.md#origination),
and can write them into the Linux kernel's routing table (the
[FIB](../glossary.md#fib)). To deploy it you need a Linux host with a couple of
privileges, a few open ports, and enough memory for the table. This page lists
those requirements; the next pages cover configuration, monitoring and fixing
problems.

**New to ironbgp? Read the [Operator's guide](../operator-guide.md) first.**
It walks through a whole deployment in order; the pages in this part are the
detail it links to.

This part is for whoever runs `ironbgpd` on a real host: what the host needs,
which settings matter, how to tell whether the daemon is healthy, and what to
do when it is not. It summarises and links; the configuration reference is
[crates/ironbgpd/README.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md),
and that file wins if the two ever disagree.

Building and starting the daemon on a development machine is covered on
[Running the daemon and CLI](../commands/daemon-cli.md).

Before a deployment:

- [PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md)
  says what has and has not been shown, and which gates are still open. Read
  its [current assessment](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#current-assessment)
  first.
- [PILOT_RUNBOOK.md](https://github.com/dbrucknr/ironbgp/blob/main/PILOT_RUNBOOK.md)
  is the go/no-go list, configuration review, rollout, rollback and planned
  restart procedure for running ironbgpd beside an existing daemon.
- [ROUTE_ORIGINATION_PROFILE.md](https://github.com/dbrucknr/ironbgp/blob/main/ROUTE_ORIGINATION_PROFILE.md)
  describes the route-origination deployment the project is preparing for,
  its failure policy and its latency targets.

The pages in this part:

| Page | Covers |
|---|---|
| [Configuration](configuration.md) | The settings to decide, a checked example, management-API security, saved state |
| [Set up Graceful Restart](graceful-restart.md) | Keeping our routes at the router through a restart or a crash: both sides, the timers, how to verify |
| [Health and monitoring](health.md) | `/livez`, `/readyz` and their reason codes, metrics, alerts, logs, stopping |
| [Troubleshooting](troubleshooting.md) | Symptom → how to confirm → cause → fix, for the failures seen so far |

## Requirements

### Operating system and kernel

| | Linux | Other platforms (e.g. macOS) |
|---|---|---|
| BGP sessions, RIB, policy, management API | yes | yes |
| Installing routes in the kernel (rtnetlink) | yes: `fib_table`, `next_hop_table`, the [route journal](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#the-route-journal) | no. `fib_required = true` makes startup fail there |
| TCP MD5 (RFC 2385) | yes, IPv4 peers, with a kernel built with `CONFIG_TCP_MD5SIG` | no |

A peer with `md5_password` on a host that cannot enforce it (no
`CONFIG_TCP_MD5SIG`, not Linux, or an IPv6 peer) is refused by default
(`tcp_md5_enforcement = "required"`); `"best-effort"` connects
unauthenticated with a warning. Docker Desktop's LinuxKit kernel is one such
host. Details:
[TCP MD5 authentication](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#tcp-md5-authentication-rfc-2385).

Even with `fib_install = false`, an originated route's [next hop](../glossary.md#next-hop) must resolve
in the host's routing table (`next_hop_table`), or the route is held but not
advertised ([Kernel routing tables](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#kernel-routing-tables)).

### Building

Rust 1.88 or later and `protoc` 3 or later to build from source
([Prerequisites](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#prerequisites)).
Release binaries and the `ghcr.io/dbrucknr/ironbgp` container image are
built by `.github/workflows/publish.yml`. The only release so far, v0.1.0,
predates the rename and carries the old program names; build from source, or
use the image's `:main` or `:sha-<commit>` tag
([RELEASING.md](https://github.com/dbrucknr/ironbgp/blob/main/RELEASING.md)).

### Privileges

| Needed for | Capability | Without it |
|---|---|---|
| Listening on BGP port 179 (`bgp_port`, the default) | `CAP_NET_BIND_SERVICE` (or root) | no BGP listener can bind, and the daemon exits at startup. Use a port above 1024 only where the peer can dial it |
| Writing kernel routes (`fib_install = true`, the default, on Linux) | `CAP_NET_ADMIN` | every install fails (EPERM), and each is logged; with `fib_required = true` the daemon is not ready |
| TCP MD5 | none | — |

The container image runs `ironbgpd` as its entrypoint; add `NET_ADMIN`
(`cap_add`) only when it should install kernel routes.
[Topologies](../topologies/index.md#ironbgpd-and-gobgp-in-docker-compose)
has a Compose example.

### Ports

| Listener | Setting | Default | Notes |
|---|---|---|---|
| BGP | `bgp_port` | `179`, every address | Inbound sessions; the daemon also dials each peer's `port` (default 179) |
| gRPC management API | `grpc_port`, `[daemon.management] address` | `50051` on `127.0.0.1` | The container image exposes the same port. A non-loopback address needs mutual TLS ([Configuration](configuration.md#management-api)) |
| Health (`/livez`, `/readyz`) | `health_port`, `health_address` | off; `127.0.0.1` | The container image's `HEALTHCHECK` expects `9180` |
| Prometheus `/metrics` | `metrics_port`, `metrics_address` | off; `127.0.0.1` | Conventional port `9179`. No authentication; firewall any wider address |
| RPKI (RTR) | `[daemon.rpki]` | not configured | Outbound connection to the cache |

### File descriptors

Nothing in the code or documentation sets or requires a file-descriptor
limit, and none has been measured for a deployment. What uses descriptors:
one TCP socket per peer session (plus a short-lived second one during a
connection collision), the BGP, management, health and metrics listeners,
one connection per management client and per `Watch*` stream, the RTR
connection, netlink sockets for the kernel, and the journal and sidecar files.
The soak harness records descriptor counts over time and fails a run whose
count grows ([tools/ironbgp-loadtest/README.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md)).
The usual default limit (1024) leaves room for a handful of peers; raise it
if you expect many peers or management clients.

### Logs

The daemon logs to standard output. With `RUST_LOG` unset it logs WARN and
above, the session lines (each session up or down, each NOTIFICATION) and a
summary of origination changes at most every 10 s;
`RUST_LOG=info` adds startup, stop and other lifecycle lines. Neither writes a
line per route. Capture standard output (the journal, or the container
runtime's log driver) and rotate it. Details: [Logging](logging.md).

### Memory and CPU

The only figures to size from are recorded results, each tied to a commit,
host and workload. The current ones are in
[2026-12-11-remeasure.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/results/2026-12-11-remeasure.md):
ironbgpd at commit `c6866d0`, release build with jemalloc, on a 13th Gen
Intel Core i9-13900K (governor `performance`; the measurement confined to 16
of its 32 threads) with 125.6 GiB of RAM, originating routes through its API
and sending them to **one** BIRD receiver over loopback. Steady-state memory
after the table was sent, median of 3 runs:

| Family | Routes | Steady RSS | Bytes per route |
|---|---|---|---|
| IPv4 | 1M | 352 MiB | 354 |
| IPv4 | 3M | 853 MiB | 293 |
| IPv6 | 1M | 456 MiB | 462 |
| IPv6 | 3M | 1,080 MiB | 372 |

A second receiver added 85 MiB at 2.9M IPv4 routes (838 → 923 MiB) in the
same report.

Bytes per route are (RSS − the empty process's RSS) / routes, so they fall
as the table grows. These are for one attribute set, one receiver and a
synthetic prefix mix; more than two receiving peers, more distinct
attributes, or routes learned from peers (Adj-RIB-In) cost more and have not
been measured in this shape. Leave headroom for the peak during the first send, which the
same file reports. Per-run CPU time (`originate_cpu_s`, `dump_cpu_s`) is in
[capacity.csv](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/results/capacity.csv),
rows dated 2026-12-11 with scenario `R-main`. For everything measured and not
yet measured, see [Performance results](../performance/index.md).
