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
- [Pilot](pilot.md) is how to describe a route-origination deployment, its
  failure policy and its latency targets, and how to run ironbgpd beside an
  existing daemon: go/no-go, rollout and rollback.

The pages in this part:

| Page | Covers |
|---|---|
| [Configuration](configuration.md) | The settings to decide, a checked example, management-API security, saved state |
| [Set up Graceful Restart](graceful-restart.md) | Keeping our routes at the router through a restart or a crash: both sides, the timers, how to verify |
| [Limit how fast a peer is sent routes](send-rate-limit.md) | `send_rate_limit`: what it does, who should leave it off, how to measure the number for your router |
| [Health and monitoring](health.md) | `/livez`, `/readyz` and their reason codes, metrics, alerts, logs, stopping |
| [Pilot](pilot.md) | Running beside an existing daemon: describing the deployment, go/no-go, rollout, rollback |
| [Troubleshooting](troubleshooting.md) | Symptom → how to confirm → cause → fix, for the failures seen so far |

## Requirements

### Operating system and kernel

| | Linux | Other platforms (e.g. macOS) |
|---|---|---|
| BGP sessions, RIB, policy, management API | yes | yes |
| Installing routes in the kernel (rtnetlink) | yes: `fib_table`, `next_hop_table`, the [route journal](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#the-route-journal) | no: the daemon warns, installs nothing and reports `kernel_fib_unavailable`. `fib_required = true` makes startup fail there |
| TCP MD5 (RFC 2385) | yes, with a kernel built with `CONFIG_TCP_MD5SIG` | no |

A peer with `md5_password` on a host that cannot enforce it (no
`CONFIG_TCP_MD5SIG`, or not Linux) is refused by default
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

### Verifying what you downloaded

> **Only the image's commands have been run against ironbgp's own files**
> (2026-12-24, the first image published this way). No release has been tagged
> since. Images pushed earlier, and v0.1.0, have no provenance, SBOM or checksums,
> and the `gh` commands below fail on them.

Each published image and release file has a signed record of the workflow run
and commit that built it (GitHub's
[artifact attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations)).
Checking it needs the [GitHub CLI](https://cli.github.com), logged in (`gh auth login`).

The container image:

```sh
gh attestation verify oci://ghcr.io/dbrucknr/ironbgp:main \
  --repo dbrucknr/ironbgp \
  --signer-workflow dbrucknr/ironbgp/.github/workflows/publish.yml
```

It prints the image's digest. A tag can move, so deploy what was checked:
`ghcr.io/dbrucknr/ironbgp@sha256:<digest>`.

A release's archives, for the version in `TAG`:

```sh
TAG=v0.2.0
gh release download "$TAG" --repo dbrucknr/ironbgp \
  --pattern "*-$TAG-x86_64-unknown-linux-musl.*" --pattern SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify "ironbgpd-$TAG-x86_64-unknown-linux-musl.tar.gz" \
  --repo dbrucknr/ironbgp \
  --signer-workflow dbrucknr/ironbgp/.github/workflows/publish.yml \
  --source-ref "refs/tags/$TAG"
```

`SHA256SUMS` alone finds a damaged download, not a replaced one: whoever could
replace an archive could replace it too. The attestation finds both.

**What is inside.** An SBOM (SPDX JSON) lists the Rust crates in the binaries,
and for the image its Debian packages. Each release archive has its own beside
it, `<archive name>.spdx.json`. The image's is attested:

```sh
gh attestation verify oci://ghcr.io/dbrucknr/ironbgp:main \
  --repo dbrucknr/ironbgp \
  --predicate-type https://spdx.dev/Document/v2.3 \
  --format json --jq '.[0].verificationResult.statement.predicate' > ironbgp.spdx.json
```

It does not list C code compiled into a crate, such as jemalloc and AWS-LC,
other than by the crate that carries it.

**Known vulnerabilities.** A release is not published while a High or Critical
finding in it has a fix. Those without one are listed in the summary of the
workflow run. `:main` is only reported on, and scanned again every week
([ADR-115](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).

### Privileges

| Needed for | Capability | Without it |
|---|---|---|
| Listening on BGP port 179 (`bgp_port`, the default) | `CAP_NET_BIND_SERVICE` (or root) | no BGP listener can bind, and the daemon exits at startup. Use a port above 1024 only where the peer can dial it |
| Writing kernel routes (`fib_install = true`, the default, on Linux) | `CAP_NET_ADMIN` | every install fails (EPERM), and each is logged; with `fib_required = true` the daemon is not ready |
| TCP MD5, GTSM (`IP_MINTTL`), reading the kernel's routes for next hops | none | — |

Nothing else needs privilege: the daemon writes only its own state files
(below) and listens on unprivileged ports otherwise.

**The container image does not run as root.** It runs `ironbgpd` as its
entrypoint, as user and group `10179:10179` (`ironbgpd`), from
`/var/lib/ironbgpd`. Its binary carries the two capabilities above as file
capabilities that are permitted but not effective
(`cap_net_admin,cap_net_bind_service=p`), and the daemon makes effective,
at startup, those the container runtime leaves it. A runtime's `--cap-add` or
`cap_add` alone gives a process that is not root nothing to use, so this is
what lets the grant work:

| Run with | The daemon holds |
|---|---|
| Docker's defaults | `CAP_NET_BIND_SERVICE` only: enough unless it should install kernel routes |
| `--cap-add=NET_ADMIN` (`cap_add: [NET_ADMIN]`) | both: for `fib_install = true` |
| `--cap-drop=ALL` | none. Fine with `fib_install = false` and a container network, where Docker makes every port unprivileged (`net.ipv4.ip_unprivileged_port_start = 0`). With `--network host` it cannot bind 179, so add back `NET_BIND_SERVICE` |

A grant the runtime does not make cannot be raised, and the daemon logs at
INFO (`RUST_LOG=info`) which of the two it holds (`effective capabilities`). It
warns at startup, at the default log level, of one that its configuration needs
and it does not hold (`the daemon does not hold CAP_NET_ADMIN`). Missing one
fails as in the table above. Limits:

- `--security-opt no-new-privileges` (in Kubernetes,
  `allowPrivilegeEscalation: false`): the daemon keeps the capabilities only if
  what starts it holds them. Docker's runtime (runc) does, so this works while
  `ironbgpd` is the container's own command, as in the image. Started by
  another process in the container, such as `--init` or a shell script (with or
  without `exec`), it holds neither. So set the option, and leave the image's
  entrypoint as it is. Other runtimes, Kubernetes' among them, were not tested:
  look for the warning. If a capability is missing, use `fib_install = false` and
  a container network, or run the daemon as root with only what it needs:
  `--user 0 --cap-drop=ALL --cap-add=NET_BIND_SERVICE --cap-add=NET_ADMIN`. Root
  without other capabilities cannot open the image user's `/etc/ironbgpd`, so
  mount the configuration somewhere else, in a directory root can write to.
- systemd's `NoNewPrivileges=yes` withholds file capabilities too. Grant them
  with `AmbientCapabilities=`, as the unit in the
  [operator's guide](../operator-guide.md#the-systemd-unit) does; the
  installed binary needs no file capabilities.
- Another user (`--user <uid>:<gid>`, `runAsUser`) keeps the capabilities.
  The user must own the directories below.

The daemon keeps its state beside its configuration file unless told
otherwise (the route journal, the planned-restart record, the originated-route
store, and the sidecar of dynamic peers, which has no setting). The image's
user owns two directories for that:

| Directory | For |
|---|---|
| `/etc/ironbgpd` | The configuration file, mounted on its own (`-v ./ironbgpd.toml:/etc/ironbgpd/ironbgpd.toml:ro`), with the state beside it. That state lasts as long as the container |
| `/var/lib/ironbgpd` | A volume, for state that must outlive the container: `restart_marker` (required with Graceful Restart), and the sidecar if the configuration lives here too |

A host directory mounted over either must be writable by `10179:10179`
(`chown 10179:10179 <dir>`), or the container run as the directory's owner.
The configuration file must be readable by the same user. The e2e suite runs
the image this way (`tools/ironbgp-e2e/tests/image_user.rs`).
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
[2026-12-22-remeasure.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/results/2026-12-22-remeasure.md):
ironbgpd at commit `5c71cc0`, release build with jemalloc, on a 13th Gen
Intel Core i9-13900K (governor `performance`; the measurement confined to 16
of its 32 threads) with 125.6 GiB of RAM, originating routes through its API
and sending them to **one** BIRD receiver over loopback. Steady-state memory
after the table was sent, median of 3 runs:

| Family | Routes | Steady RSS | Bytes per route |
|---|---|---|---|
| IPv4 | 1M | 352 MiB | 352 |
| IPv4 | 3M | 848 MiB | 291 |
| IPv6 | 1M | 465 MiB | 471 |
| IPv6 | 3M | 1,089 MiB | 375 |

A second receiver added 92 MiB at 2.9M IPv4 routes (829 → 921 MiB) in the
same report.

Bytes per route are (RSS − the empty process's RSS) / routes, so they fall
as the table grows. These are for one attribute set, one receiver and a
synthetic prefix mix; more than two receiving peers, more distinct
attributes, or routes learned from peers (Adj-RIB-In) cost more and have not
been measured in this shape. Leave headroom for the peak during the first send, which the
same file reports. Per-run CPU time (`originate_cpu_s`, `dump_cpu_s`) is in
[capacity.csv](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/results/capacity.csv),
rows dated 2026-12-22 with scenario `R-main`. For everything measured and not
yet measured, see [Performance results](../performance/index.md).
