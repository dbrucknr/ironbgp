# Operator's guide: from nothing to a running daemon

> **You'll need to know:** BGP as a network engineer knows it: sessions,
> eBGP, communities, next hops, Graceful Restart. Nothing about ironbgp is
> assumed. Words this book uses in its own sense link to the
> [glossary](glossary.md).

This chapter takes you from an empty Linux host to an `ironbgpd` that holds a
session with your router, announces the routes a controller gives it, is
watched by your monitoring, and can be restarted, upgraded and debugged. It is
written for someone who has never run ironbgp. It is the one place to start;
where a detail lives in a longer reference, it says what you need and links
there.

Every setting, default, metric, log line and command below was checked against
the code on `main`. The procedure in [Bring it up](#5-bring-it-up) was run end
to end against an FRR 10.7.1 router; the outputs shown are from that run.

**Read this first.** ironbgp is under active development. For the deployment
this chapter is built around, the project's own assessment is "pilot candidate":
it can be prepared and tested for a single-peer pilot beside a fallback speaker,
but **the work required before a pilot starts is not finished**
([PRODUCTION_READINESS.md, Current assessment](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#current-assessment)).
[Section 8](#8-limits-and-known-issues) lists what you should know before you
rely on it.

Contents:
[1. What it is](#1-what-ironbgp-is) ·
[2. Install](#2-install) ·
[3. Configure](#3-configure) ·
[4. Secure](#4-secure-it) ·
[5. Bring it up](#5-bring-it-up) ·
[6. Operate](#6-operate-it) ·
[7. Troubleshoot](#7-troubleshooting) ·
[8. Limits](#8-limits-and-known-issues)

**Example values.** Every address and AS number here is from the
documentation ranges; replace them with yours.

| Role | Value |
|---|---|
| The speaker running `ironbgpd`, AS 64496 | `198.51.100.2` |
| The router, AS 64497 | `198.51.100.1` |
| The controller (a program that drives the API) | `192.0.2.20` |
| The monitoring host | `192.0.2.30` |
| The router's discard next hop | `192.0.2.1` |
| The agreed block community | `64496:666` |
| A route the controller originates | `203.0.113.10/32` |

---

## 1. What ironbgp is

ironbgp is a BGP implementation in Rust. What you deploy is two programs:

| Program | What it is |
|---|---|
| `ironbgpd` | The daemon. One process: BGP sessions, the RIBs, best-path selection, optional installation of routes into the Linux kernel, a gRPC management API, Prometheus metrics and HTTP health endpoints. Configured by one TOML file |
| `ironbgp` | The command-line client for the management API: peers, routes, policy, a live dashboard |

A controller talks to the daemon over gRPC, either with the Rust library
[`ironbgp-client`](https://crates.io/crates/ironbgp-client) or with any gRPC
client generated from
[`proto/ironbgp/v1/management.proto`](https://github.com/dbrucknr/ironbgp/blob/main/proto/ironbgp/v1/management.proto).

### Deployment shapes

| Shape | What it looks like | Status |
|---|---|---|
| **API-driven route origination** (this chapter's main example) | A controller adds and removes routes over gRPC; `ironbgpd` announces them to one or a few eBGP routers; the host installs nothing. Typical use: a DDoS block or blackhole speaker, where the routers discard traffic for what is announced | Pilot candidate, qualification pending: finish the readiness items before live use, and qualify more than one peer separately ([assessment](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#current-assessment)) |
| Internal BGP with bounded route counts | iBGP peers, route reflection (`is_rr_client`), confederations | Candidate: needs a soak test and failure drill of your own |
| Receiving routes and forwarding on them | `ironbgpd` learns routes and installs them in the kernel (`fib_install = true`, the default) | Full-table edge use is not yet pilot-ready |
| Sole internet-edge speaker | — | Not ready |

### What is and is not supported

Supported, with the detail in
[RFC_REQUIREMENTS.md](https://github.com/dbrucknr/ironbgp/blob/main/RFC_REQUIREMENTS.md):
IPv4 and IPv6 unicast over IPv4 or IPv6 transport; four-octet AS numbers;
RFC 8212 reject-by-default on eBGP; Graceful Restart (RFC 4724) with the
RFC 8538 "N" bit and stale timer; Route Refresh and Enhanced Route Refresh;
Extended Messages (RFC 8654); route reflection and confederations; BGP Roles
and OTC (RFC 9234); RFC 7606 error handling; the RFC 9687 Send Hold Timer;
RPKI origin validation over RTR; the RFC 7999 BLACKHOLE community, received
under an explicit per-peer agreement; TCP MD5 (Linux) and GTSM;
per-peer maximum-prefix limits; RFC 9003 shutdown messages.

Not supported, or not yet: ADD-PATH ([#330](https://github.com/dbrucknr/ironbgp/issues/330)),
ECMP ([#247](https://github.com/dbrucknr/ironbgp/issues/247)), route flap
damping ([#250](https://github.com/dbrucknr/ironbgp/issues/250)), sending what
each peer was sent or sent us over BMP (sessions and Loc-RIB only so far, [#335](https://github.com/dbrucknr/ironbgp/issues/335)), jitter on
`advertisement_interval` ([#206](https://github.com/dbrucknr/ironbgp/issues/206)), peer groups and
dynamic neighbours ([#245](https://github.com/dbrucknr/ironbgp/issues/245)),
configuration reload ([#244](https://github.com/dbrucknr/ironbgp/issues/244)),
RFC 9072 extended OPEN parameters, AS migration (local-as), route-server mode.

**Policy is deliberately small.** Per peer and direction there is one default
action, `accept` or `reject` (plus `import_default_v6` for IPv6 imports). There
are no prefix lists, community matches or route maps in the configuration
file. RPKI rejection, BGP Role checks and the BLACKHOLE agreement come before
the default. Filtering by prefix or community belongs on the router.

---

## 2. Install

### Host prerequisites

| | |
|---|---|
| Operating system | Linux for anything beyond a lab. Kernel route installation, TCP MD5 and GTSM work only there; sessions, RIB and API also run on macOS ([requirements](deploy/index.md#requirements)) |
| Kernel | `CONFIG_TCP_MD5SIG` if you use TCP MD5 |
| Memory | Measured steady state with one receiving peer: about 473 MiB at 1M IPv4 routes and 1,102 MiB at 3M ([Memory and CPU](deploy/index.md#memory-and-cpu)). Leave headroom for the first full send |
| Ports | BGP 179 (in and out), the management API (default `50051`, loopback), and the health and metrics ports you choose ([ports](deploy/index.md#ports)) |

### Get the binaries

**From source** (recommended: the only tagged release, v0.1.0, predates the
rename to ironbgp by months and does not match this chapter). You need Rust
1.88 or later and `protoc` 3 or later.

```sh
sudo apt-get install -y protobuf-compiler     # or: brew install protobuf
git clone https://github.com/dbrucknr/ironbgp.git
cd ironbgp
cargo build --release -p ironbgpd -p ironbgp
sudo install -m 0755 target/release/ironbgpd target/release/ironbgp /usr/local/bin/
```

Build on a machine of the same architecture and C library as the target, or
cross-compile as the release workflow does (static musl builds,
[RELEASING.md](https://github.com/dbrucknr/ironbgp/blob/main/RELEASING.md)).
Record the commit you built (`git rev-parse HEAD`); the binaries have no
version of their own beyond `0.1.0`.

**Container image.** Every push to `main` publishes
`ghcr.io/dbrucknr/ironbgp:main` and an immutable `ghcr.io/dbrucknr/ironbgp:sha-<commit>`.
Pin the digest in production, after
[verifying it](deploy/index.md#verifying-what-you-downloaded). The image runs `ironbgpd` as its entrypoint,
so its argument is the configuration path:

```sh
docker run -d --name ironbgpd --network host \
  --user "$(id -u ironbgpd):$(id -g ironbgpd)" \
  -v /etc/ironbgpd:/etc/ironbgpd \
  ghcr.io/dbrucknr/ironbgp:main /etc/ironbgpd/ironbgpd.toml
```

Set `health_port = 9180` (or change `IRONBGP_HEALTH_PORT`) for the image's
`HEALTHCHECK`, which then asks `/livez` there. Healthy means started and
answering. A daemon that is not ready is still healthy, and the check's output
names the reasons:

```sh
docker inspect --format '{{json .State.Health}}' ironbgpd
# ... "Output":"healthy, but not ready: rpki_data_unavailable\n" ...
```

To make not ready unhealthy, run the image with `-e IRONBGP_HEALTHCHECK=ready`
(strict mode; it needs `health_port`). Choose by what acts on the verdict:

- **Docker and Compose** only mark an unhealthy container; neither restarts it.
  Compose's `depends_on` with `condition: service_healthy` waits for the daemon
  to be *ready* only in strict mode. By default it waits for it to have started.
- **Docker Swarm**, and some tools that watch for unhealthy containers, replace
  or restart it. Keep the default there: a restart drops every session and
  withdraws every originated route.
- **Kubernetes** does not use the image's `HEALTHCHECK`. Run
  `ironbgpd-healthcheck` as an `exec` liveness probe with `timeoutSeconds: 3`,
  without strict mode.

In either mode, alert on `/readyz`. Without a health listener the check asks the
management API on its default port, `50051`; with another `grpc_port`, set
`IRONBGP_GRPC_PORT` to it. The check runs inside the container and needs no port
published and no address wider than loopback
([details](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#health-and-supervision)).
The directory is
mounted read-write because the daemon writes its
[saved state](#persistent-state) beside the configuration. The image does not
run as root: its own user is `10179:10179`, and `--user` above runs it as the
host's `ironbgpd` user ([below](#user-directories-permissions)) instead, which
owns the directory. Add `NET_ADMIN` only if the container should install kernel
routes; Docker's default capabilities include the one for binding port 179.
Which capabilities the image can use, and when it cannot:
[Privileges](deploy/index.md#privileges). More:
[Topologies](topologies/index.md#ironbgpd-and-gobgp-in-docker-compose).

### User, directories, permissions

Run the daemon as its own unprivileged user:

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin ironbgpd
sudo install -d -o ironbgpd -g ironbgpd -m 0750 /etc/ironbgpd /var/lib/ironbgpd
sudo install -o root -g ironbgpd -m 0640 ironbgpd.toml /etc/ironbgpd/ironbgpd.toml
```

| Path | Holds | Who writes it |
|---|---|---|
| `/etc/ironbgpd/ironbgpd.toml` | The configuration. May hold TCP MD5 passwords in clear text; the daemon never changes its mode, so keep it `0640` | you |
| `/etc/ironbgpd/dynamic_peers.toml` | The **sidecar**: peers added and policy changed over the API. Always beside the configuration file, under this name. Written mode `0600` | the daemon |
| `/etc/ironbgpd/tls/` | Management API certificates and key ([section 4](#4-secure-it)) | you |
| `/var/lib/ironbgpd/` | Optional state: the restart marker and the planned-restart record, if you turn those features on | the daemon |

The daemon replaces its files by writing a new file and renaming it, so what
must be writable is the **directory**: the configuration directory must be
writable by the daemon user, or API changes to peers and policy cannot be
saved (`ironbgpd check` warns; a policy change then fails). The cost is that
the daemon user could also replace the configuration file. Nothing in the code
does.

### Capabilities

| Needed for | Capability |
|---|---|
| Listening on port 179 (`bgp_port`, the default) | `CAP_NET_BIND_SERVICE`. Without a BGP listener the daemon exits at startup. Alternatively set `bgp_port` above 1023: the daemon still dials the router on 179, but the router's own connection attempts then fail |
| Installing kernel routes (`fib_install = true`) | `CAP_NET_ADMIN`. Not needed in the origination profile below |
| TCP MD5, GTSM | none |

### Persistent state

| State | Survives a restart? |
|---|---|
| The configuration file | yes: it is yours |
| Peers added with `AddPeer`, policy changed with `SetImportDefault` / `SetExportDefault` | yes, in the sidecar |
| **Routes originated over the API** | **no**. The controller must send them again after every start ([section 6](#persistence-backup-and-restore)) |
| Routes learned from peers, counters, session state | no; rebuilt from the peers |
| Kernel routes (only with `fib_install = true`) | removed at the next start, using the route journal (`<config>.fib-journal`) |

The full matrix:
[PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#persistence-matrix).

---

## 3. Configure

`ironbgpd` reads one TOML file, given as its only argument: a `[daemon]` table
and one `[[peers]]` table per neighbour. Every table refuses a key it does not
define, so a misspelt setting stops the start with its name and line instead
of being ignored. The complete reference for every key is
[crates/ironbgpd/README.md, Configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#configuration);
what follows is what to decide for a deployment.

### The API-driven origination profile

The controller decides what is announced; `ironbgpd` holds one eBGP session to
the router, announces what it is given, learns nothing, and installs nothing
on its own host.

```toml
# /etc/ironbgpd/ironbgpd.toml: an origination-only speaker.

[daemon]
local_as = 64496
bgp_id   = "198.51.100.2"     # IPv4, non-zero; use an address of this host
hold_time = 90                # the default; negotiated down to the router's

# Install nothing into this host's kernel. See "fib_install" below.
fib_install = false

# Graceful Restart: the router keeps our routes while this daemon restarts or
# after it crashes, until the controller has sent them again. The router must
# be set too: see deploy/graceful-restart.md for both sides and the timers.
graceful_restart_time        = 120
restart_marker               = "/var/lib/ironbgpd/restart-marker"
replay_timeout               = 60
forwarding_state_after_crash = "replay"

# Health (/livez, /readyz) and Prometheus (/metrics). Both are unauthenticated
# and bind 127.0.0.1 unless told otherwise.
health_port  = 9180
metrics_port = 9179
# metrics_address = "198.51.100.2"   # to be scraped from another host; firewall it

# Refuse an origination that would pass these, before anything is applied.
# Below the router's maximum-prefix for this session and within this host's
# memory: reaching either of those loses every block at once.
max_originated_routes_v4 = 1000000
max_originated_routes_v6 = 200000

# Stopping: let the router keep our routes ("withdraw", the default, makes it
# drop them), give the sessions up to 20 s to close, and say why (RFC 9003).
shutdown_mode     = "retain"
shutdown_deadline = 20
shutdown_message  = "ironbgpd: planned stop"

[[peers]]
address   = "198.51.100.1"    # the router
remote_as = 64497

# RFC 8212: an eBGP peer is sent nothing and accepted nothing by default.
export_default = "accept"     # send it every route we originate
import_default = "reject"     # learn nothing from it (the eBGP default, written out)

# We expect no routes from the router. A full table sent by mistake still
# costs memory before import policy drops it, so cap it.
max_prefixes_v4 = 100
max_prefixes_v6 = 100

# The next hop the router is sent: "rewrite" (the default) sends this
# session's own address; "preserve" sends the controller's next hop.
originated_next_hop_v4 = "rewrite"

# Reconnect quickly after a loss, and never give up on the only router.
connect_retry_time    = 5     # default 120
automatic_retry_limit = 0     # default 10; 0 = no bound (see below)
```

`ironbgpd check` reports
`/etc/ironbgpd/ironbgpd.toml: ok (1 peer, 0 warnings)` for this file.

What each decision is, and why it is set this way:

**`fib_install = false`.** With the default, `true`, the daemon writes every
selected route a peer sent into the Linux routing table
`fib_table` (254, `main`) with protocol `bgp` and metric `fib_metric` (20),
and keeps a journal of what it added so the next start can remove it. That is
right when this host forwards traffic on what BGP learns. In the origination
profile it is not:

- There is nothing to install: an originated route is never written to the
  kernel. One that becomes best has the kernel route the daemon added for a
  learned route to the same prefix removed.
- It needs `CAP_NET_ADMIN`, a writable journal (an unwritable one stops the
  start, and later freezes every kernel change and fails `/readyz`), and makes
  `shutdown_mode` and the start's clean-up act on kernel routes.
- The two opt-in settings that let the router keep our routes across a restart
  (`forwarding_state_after_restart`, `forwarding_state_after_crash`) require
  it to be `false`.

With `false` nothing is written to the kernel and no journal is needed. One
thing still matters: **next hops are still resolved against the kernel**. The
daemon reads the routing table `next_hop_table` (by default `254`, the same as
`fib_table`) at startup and follows its changes over netlink. A route whose
`NEXT_HOP` does not resolve in that table is held, listed by
`ListOriginatedRoutes`, and **not advertised**; it is advertised once the
table gains a route to it. So:

- Give each originated route a next hop this host can reach: a connected
  address (this host's own session address is the simplest), or one covered by
  a static or default route. A default route makes nearly everything resolve.
- A `blackhole`, `unreachable` or `prohibit` route covering the next hop makes
  it unresolvable, even beneath a covering unicast route. Do not put the
  discard route on the speaker host.
- Routes installed by BGP (any speaker's) never resolve a next hop.
- When the link a next hop is on is set down, the next hop stops resolving and
  the routes through it are withdrawn, even if the BGP session runs over
  another link. They return with the link. A link that only loses its carrier
  keeps its routes in the kernel, and the next hop still resolves.
- While the snapshot is being resynchronised, `/readyz` reports
  `kernel_fib_tracking_unavailable`: as not ready with `fib_required`, else as
  degraded. That happens after a netlink error, and for a moment each time any
  link goes down or any IPv4 address or nexthop object is removed, because the
  kernel does not say which IPv4 routes went with it. If that keeps happening
  (a flapping link, containers coming and going) the wait before each
  resynchronisation grows from 100 ms to at most 10 s.
- Every 5 minutes one family of the snapshot, IPv4 and IPv6 in turn, is compared
  with the kernel. If they differ without a reported loss, the log has a warning
  with one of the prefixes, `ironbgpd_fib_snapshot_checks_total{result="diverged"}`
  rises, and the table is read again.

Details: [Kernel routing tables](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#kernel-routing-tables).
When would you want `true`? When the host itself forwards on the routes: a
router or a host that learns routes from peers. Then also consider
`fib_required = true` (not ready while kernel integration fails), give the
journal a writable path (`fib_journal`, a tmpfs such as `/run` is enough),
grant `CAP_NET_ADMIN`, and read
[The route journal](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#the-route-journal).

**How the router recognises a block: community or next hop.** The project
prefers an agreed community that the router acts on (here `64496:666`, with the
router setting the discard next hop itself; ADR-018 in
[DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit)).
With `originated_next_hop_v4 = "rewrite"` the router always sees this
session's address as the next hop, whatever the controller gave. If the router
must instead see a next hop the controller chooses, set `"preserve"` on that
peer. That is a deliberate deviation from RFC 4271 §5.1.3, which allows a
third-party next hop toward an eBGP peer only on a shared subnet; the daemon
does not check the subnet ([#351](https://github.com/dbrucknr/ironbgp/issues/351)).
The controller can also demand exactly its next hop
(`NEXT_HOP_REQUIREMENT_EXACT`), which fails the call if any established peer
would be sent something else. A `MULTI_EXIT_DISC` the controller sets on a
route it originates is sent to external peers; one on a learned route is not
(RFC 4271 §5.1.4).

**The Graceful Restart settings and `shutdown_mode = "retain"`.** With the
defaults, the router drops every route at each stop and crash. These keep them,
if the router is set too and the timers fit:
[Set up Graceful Restart](deploy/graceful-restart.md). If no controller will
ever call `CompleteReplay`, leave out `replay_timeout` and
`forwarding_state_after_crash`.

**`max_originated_routes_v4` and `_v6`.** A block list can grow without warning,
during a large attack for example. Three limits can stop it, and only this one
keeps the blocks already in place:

| Reached first | What happens |
|---|---|
| The router's maximum-prefix limit for this session | By default Cisco IOS XR and FRR end the session, drop **every** route from it, both families, and stay down until someone runs `clear bgp` there. Junos only logs; with `teardown` it drops every route and then flaps |
| This host's memory | The process is killed, and **every** originated route goes with it |
| `max_originated_routes_v4` / `_v6` | The call that would pass it is refused whole with `RESOURCE_EXHAUSTED`; every route already originated stays, and withdrawals are still accepted |

So set it **below the router's maximum-prefix limit** (its teardown value; if the
router counts other sources against the same limit, leave room for them), and
**within this host's memory budget**. At 2.9M IPv4 routes that share
their attributes, the process took 122 bytes a route, and about 30 more for each
receiver (measured 2026-12-23 with two). Routes with different attributes take
more. This is not a guarantee: measure the process at your expected peak, with your number of peers
and distinct attribute sets, and leave headroom for a replay. And set it above
the largest table you expect, since reaching it means new blocks are not placed.

The two families are counted apart. `/readyz` reports
`originated_routes_near_limit` from 90 % of a limit
(`originated_routes_warn_percent`), still ready. The file is read at start only.
**Before lowering a limit, check that it covers the whole table**: a running
daemon keeps its routes, but after the restart the controller's replay is refused
past the new limit, and the blocks that do not fit are not placed.

What to set on both sides, so that too many blocks never cost the ones in place
([shown in the lab](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-judge/README.md#the-routers-maximum-prefix-limit-limits)
on FRR, Cisco XRd and Juniper vJunos-router):

- **Here**: both limits below the router's, by more than the largest
  replacement. A controller that announces new blocks before it withdraws the
  old ones needs room for both at once, or the call is refused; it can also
  replace in smaller calls, or withdraw first and leave the addresses uncovered
  for a moment. Keep `automatic_retry_limit = 0`.
- **On the router**, as a second line of defence, an action that keeps the
  session: `maximum-prefix N discard-extra-paths` on IOS XR (not together with
  `soft-reconfiguration inbound`), `accepted-prefix-limit { maximum N;
  drop-excess P; }` on Junos. A dropped block is **not placed, and nothing here
  says so**: it stays missing, even announced again, until the router asks for
  the routes (a soft clear inbound). Where policy requires a teardown, give it a
  time after which the session may return (`restart`, `idle-timeout`).
- **Alert on the session being down**: `/readyz` stays ready. The log lines
  `NOTIFICATION received` and `session down` name the cause, `Cease/Maximum
  Number of Prefixes Reached`; with Graceful Restart on, it may come inside a
  Hard Reset and is then shown in parentheses after it. First withdraw below the
  router's limit; then clear the session there if it does not return.

**`connect_retry_time = 5` and `automatic_retry_limit = 0`.** After a lost
session the daemon dials again after `idle_hold_time` (1 s, doubling to 60 s
for a session that keeps failing). A dial that fails waits
up to `connect_retry_time` before the next (jitter takes off up to a quarter),
120 s by default, so blocks could be missing two more minutes after a router reboot. And after the router refuses
the session with a Cease ten times in a row (say, during maintenance), the
daemon stops trying until someone calls `StartPeer`. With one router per
daemon, `0` keeps it trying; this departs from RFC 4486 §4's SHOULD, so pair
it with a session-down alert
([Pilot, Reconnecting](deploy/pilot.md#reconnecting)
has the reasoning).

**`max_prefixes_v4/_v6`.** Over the limit, the session is closed with Cease /
Maximum Number of Prefixes Reached (inside a Hard Reset where both sides set
"N") and **stays down** until `StartPeer` or a
daemon restart, unless `max_prefixes_restart` (seconds) is set. `AddPeer` takes
the same three settings (`FEATURE_PEER_MAX_PREFIXES`); a peer removed and added
again over the API has only the limits that request gives.

**Settings to add when they apply:**

| If… | Set |
|---|---|
| the router is more than one IP hop away | `ebgp_multihop = <hops>` on the peer. An eBGP session sends at TTL 1 otherwise and never connects |
| the router has only an IPv6 link-local address (`fe80::…`) on the link | nothing in ironbgpd: it cannot dial that address, because there is no setting to name the interface, so the router must open the connection. `check` and the start warn about it, and `AddPeer` adds the peer with a WARN in the daemon's log. Connections from that address are accepted on every interface. Prefer an address that is not link-local |
| the router uses GTSM | `ttl_security_hops = 1` on the peer (instead of `ebgp_multihop`) |
| the router requires TCP MD5 | `md5_password` on the peer ([section 4](#4-secure-it)) |
| you announce IPv6 routes over this IPv4 session | `local_ipv6 = "<this host's IPv6 address>"` in `[daemon]`. Without it an IPv4 session is sent no IPv6 route that needs our address, with a WARN at session up and `ironbgpd_bgp_ipv6_next_hop_missing{peer}` = 1 |
| the controller runs on another host | `[daemon.management]` with mutual TLS ([section 4](#4-secure-it)) |
| BGP must not listen on every address | there is no listen-address setting: `bgp_port` binds every address. Filter with a firewall |

**What you can change without a restart: almost nothing.** There is no
configuration reload and SIGHUP is not handled. Peers can be added and removed
(`AddPeer`, `RemovePeer`) and a peer's import or export default changed at run
time; everything else in the file takes a restart, and every restart loses the
originated routes until the controller replays them.

### Check it

`ironbgpd --help` lists what the program can be asked to do, and
`ironbgpd --version` says which version it is:

```text
ironbgpd: BGP daemon

usage: ironbgpd <config.toml>
       ironbgpd check <config.toml>
       ironbgpd sidecar check   <config.toml>
       ironbgpd sidecar export  <config.toml> <backup-file>
       ironbgpd sidecar restore <config.toml> <backup-file>

commands:
  <config.toml>    run the daemon in the foreground with this configuration
  check            say whether the daemon would start with it; change nothing
  sidecar check    check the saved peers and policy kept beside it
  sidecar export   back them up to a file
  sidecar restore  restore them from such a backup

options:
  -h, --help       print this help
  -V, --version    print the version

environment:
  RUST_LOG         what to log: error, warn, info, debug, trace, or a filter
                   such as info,ironbgpd=debug (default: warnings, errors,
                   sessions, and a summary of originated routes)
  NO_COLOR         set to anything but the empty string: no colour in the log

A file whose name starts with '-' is given as ./-name.
```

Check the configuration before a start:

```sh
ironbgpd check /etc/ironbgpd/ironbgpd.toml
```

It reads and decides everything a start would, including the saved peers in
the sidecar, and binds, starts and writes nothing. Exit `0`: the configuration
may be started (warnings on stderr). Exit `1`: it may not, with every error
listed. A start runs the same check first. What it cannot know: whether the
kernel supports TCP MD5, whether the daemon user may bind port 179, and
whether a directory is writable beyond its permission bits.
([Checking a configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#checking-a-configuration).)

### The other shapes, briefly

- **Several routers.** One `[[peers]]` table each. Each router is sent every
  originated route its export policy allows. With more than one router,
  `automatic_retry_limit = 0` matters less; keep the alert anyway.
- **A forwarding host that learns routes.** Leave `fib_install = true`; set
  `import_default = "accept"` on the peers it should learn from (eBGP rejects by
  default); consider `fib_required = true`, `[daemon.rpki]` for origin
  validation, and a `fib_journal` on tmpfs. See
  [Configuration](deploy/configuration.md#what-to-decide).

  > **Warning.** If such a host also originates routes, give it a route of its
  > own (static, connected or IGP) for every prefix it originates. An
  > originated route is never installed, and while it is selected the daemon
  > also removes the kernel route it had added for a peer's route to that
  > prefix. Packets for the prefix then follow a less specific route. If that
  > is a default route toward the router you advertise the prefix to, they loop
  > between the two until their TTL ends; with no other route they are dropped
  > as unreachable. The daemon logs `an originated route displaced this peer's
  > route` and counts it in
  > `ironbgpd_bgp_fib_displacement_removals_requested_total`.
- **iBGP and route reflection.** Peers with `remote_as = local_as` are internal
  and default to `accept` both ways; `is_rr_client = true` makes one a
  reflector client, `cluster_id` sets the cluster.
- **Receiving RFC 7999 blackholes from a customer.** `blackhole_authorized_prefixes`
  on that peer is the agreement and its scope; nothing is honoured without it
  ([BLACKHOLE routes](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#blackhole-routes-rfc-7999)).

---

## 4. Secure it

### The management API

The API can add peers and announce routes, so access to it is access to your
routing.

| Listener | Who can change state |
|---|---|
| Loopback, plaintext (the default: `127.0.0.1:50051`) | every local user and process that can connect |
| Any address with `[daemon.management.tls]` | only client certificates named in `write_clients`; names in `read_clients` may read |
| Non-loopback with `allow_insecure = true` | **anyone who can reach the port** |
| Non-loopback without either | the daemon refuses to start |

For a controller on another host:

```toml
[daemon]
grpc_port = 50051

[daemon.management]
address = "198.51.100.2"

[daemon.management.tls]
certificate   = "tls/server.pem"       # relative paths are from the config file's directory
private_key   = "tls/server.key"
client_ca     = "tls/client-ca.pem"    # a CA used for nothing but this API
write_clients = ["dns:controller.example"]
read_clients  = ["dns:monitor.example"]
```

A client is identified by a DNS or URI Subject Alternative Name of its
certificate (`dns:<name>`, `uri:<uri>`), never by its Common Name. Writes are
`AddPeer`, `RemovePeer`, `SoftReset`, `StartPeer`, `CompleteReplay`,
`SetImportDefault`, `SetExportDefault`, `ClearStoredPolicy`, `OriginateRoute`,
`OriginateRoutes`, `WithdrawOriginatedRoute`, `WithdrawOriginatedRoutes`,
`OriginateUrgentRoutes` and `WithdrawUrgentRoutes`;
everything else is a read. A refused call is `PERMISSION_DENIED` and logged at
WARN.

Know before you deploy:

- Certificates, keys, the CA and the client lists are **read only at startup**.
  Rotating the server certificate or revoking a client is a restart. There is
  no CRL or OCSP; removing a name is how a certificate is refused. The daemon
  does not warn about its own certificate expiring: monitor it.
- Make the private key readable by the daemon user only.
- Mutual TLS is not a reason to leave the port open: allow `grpc_port` from
  the controller and monitoring hosts only.
- The port serves at most `max_connections` (default 64) connections; one more
  is closed, and those that are open stay. Connections that have not finished
  the TLS handshake are counted apart, at most 32 with the oldest making way,
  so a flood without a certificate takes no place from a client. What that does
  not cover is in
  [Limits on the management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#limits-on-connections-and-requests).

Creating certificates with OpenSSL, the rotation procedures and firewall rules:
[Securing the management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#securing-the-management-api).
The CLI connects with `--address https://198.51.100.2:50051 --tls-ca … --tls-cert … --tls-key …`
(or `IRONBGP_ADDRESS`, `IRONBGP_TLS_CA`, `IRONBGP_TLS_CERT`, `IRONBGP_TLS_KEY`).

### The BGP session

| Protection | Setting | Notes |
|---|---|---|
| TCP MD5 (RFC 2385) | `md5_password = "…"` on the peer, 1–80 bytes | Linux, a kernel with `CONFIG_TCP_MD5SIG`. Where it cannot be enforced the session does not connect (`tcp_md5_enforcement = "required"`, the default); `"best-effort"` connects **unauthenticated** and is for development only. Changing a configured peer's key is a restart ([TCP MD5](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#tcp-md5-authentication-rfc-2385)) |
| GTSM (RFC 5082) | `ttl_security_hops = 1` on the peer | Linux only; configure it on the router too. Cannot be combined with `ebgp_multihop` ([Session TTL](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#session-ttl-ebgp-multihop-and-gtsm)) |
| Unknown sources | none needed | A connection from an address no peer has is closed |
| Firewall | yours | Allow TCP 179 from your routers only |

### Files and the other listeners

- The configuration file and the sidecar can hold MD5 passwords in clear text.
  The daemon writes the sidecar `0600` and tightens an existing one at
  startup; it never touches the configuration file's mode.
- `/metrics` and `/livez`, `/readyz` are plain HTTP with no authentication,
  and the metrics name every peer. They bind `127.0.0.1` unless
  `metrics_address` / `health_address` say otherwise; firewall any wider
  address to the monitoring host.

### On the router

`ironbgpd` filters nothing it sends by prefix. Put guard rails on the router's
neighbour for this speaker: an import filter that accepts only the agreed
scope (prefix lengths, the block community), and a maximum-prefix limit sized
from your peak route count plus headroom. Send this speaker nothing (an export
filter that denies everything), since it learns nothing.

---

## 5. Bring it up

### The systemd unit

To have all of this section and the user and directories above done for you, use the
[Ansible playbook](https://github.com/dbrucknr/ironbgp/blob/main/deploy/ansible/README.md).

```ini
# /etc/systemd/system/ironbgpd.service
[Unit]
Description=ironbgpd BGP daemon
Documentation=https://dbrucknr.github.io/ironbgp/operator-guide.html
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User=ironbgpd
Group=ironbgpd
ExecStart=/usr/local/bin/ironbgpd /etc/ironbgpd/ironbgpd.toml
# The daemon restarts nothing itself: a lost required task ends the process.
Restart=on-failure
RestartSec=5
# More than 2 s above shutdown_deadline (20 s in the example), or the stop
# can be cut short.
TimeoutStopSec=30
# Open file descriptors: above what the listeners and the peers can take.
LimitNOFILE=8192
# Port 179. Add CAP_NET_ADMIN to both lines only with fib_install = true.
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
# The sidecar is written beside the configuration file.
ReadWritePaths=/etc/ironbgpd /var/lib/ironbgpd
SyslogIdentifier=ironbgpd

[Install]
WantedBy=multi-user.target
```

Notes:

- On Red Hat and its rebuilds, `sudo` does not look in `/usr/local/bin`: write
  `sudo /usr/local/bin/ironbgp …`.
- `ExecStartPre=ironbgpd check …` is unnecessary: the start runs the same check
  and exits `1`, having bound and written nothing, if it fails.
- Exit status `3` after `systemctl stop` means a `withdraw` stop could not
  confirm that a peer read its Cease ([Stopping](#stopping-and-exit-codes)).
  systemd records it as a failure; add `SuccessExitStatus=3` if you would
  rather alert on the log line. `Restart=on-failure` does not restart a unit
  you stopped.
- `LimitNOFILE` has to cover the most the daemon can have open: 64 of its own,
  `[daemon.management] max_connections` + 33, 34 for the metrics and health
  ports, and 3 for each peer (with the defaults, 195 + 3 per peer). Below that
  it warns when it starts (`the limit on open file descriptors is lower than
  this configuration can need`), counting the peers it knows then; peers added
  later need room too. systemd's usual soft limit, 1,024, is enough for some
  270 peers.
- Logs go to the journal, each line with its level as its syslog priority.
  The default level is WARN and above plus the session lines (each session up
  or down, each NOTIFICATION) and a summary of origination changes at most
  every 10 s. `Environment=RUST_LOG=info` adds startup, stop and Graceful
  Restart lines and is safe at any table size; `debug` writes a line per
  route and is not ([Logging](deploy/logging.md)).
- With `fib_install = true` and the journal under `/run`, use
  `RuntimeDirectory=ironbgpd` with `RuntimeDirectoryPreserve=yes`: the journal
  must outlive the process so that the next start can remove its routes.

### First start

```sh
sudo -u ironbgpd ironbgpd check /etc/ironbgpd/ironbgpd.toml
sudo systemctl daemon-reload
sudo systemctl enable --now ironbgpd
journalctl -u ironbgpd -f
```

Running `check` as the daemon user also tests that it can read the files.
With `replay_timeout` set, the sessions are held until the controller has
replayed; with the defaults nothing at WARN is logged while waiting. The daemon
is ready (`/readyz` 200) while sessions are held: readiness never waits for
the router or for the replay, by design, so that a controller that waits for a
ready daemon is not locked out.

```console
$ curl -s http://127.0.0.1:9180/readyz
{"status":"ok","live":true,"ready":true,"failed":[],"not_ready":[],"degraded":[]}
$ curl -s http://127.0.0.1:9179/metrics | grep -E '^ironbgpd_(sessions_held|replay_incomplete) '
ironbgpd_sessions_held 1
ironbgpd_replay_incomplete 1
$ ironbgp peer list
ADDRESS           REMOTE-AS  TYPE  STATE          UPTIME   RCV  ACC  ADV
198.51.100.1          64497  —     Idle                —     0    0    0
```

### Originate a test route

Until a controller exists, the CLI can play its part:

```console
$ ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
Originated with next hop 198.51.100.2.
  no established peer has the route yet
note: ephemeral, lost when ironbgpd restarts
$ ironbgp route list-originated
PREFIX               PEER             NEXT-HOP         AS-PATH              ORIGIN  MED
203.0.113.10/32      local            198.51.100.2     —                    IGP     —
daemon instance: ed0c42b30b1fc9e8e00aa44aea6c41b9
```

The CLI cannot call `CompleteReplay`. A controller does
([section 6](#the-grpc-api-for-a-controller)); without one, the sessions start
when `replay_timeout` passes, with a WARN
`replay timeout passed without CompleteReplay: starting BGP sessions with the routes originated so far; End-of-RIB is withheld until CompleteReplay`,
and `/readyz` turns `degraded` with `replay_incomplete` until it is called.
For a first test without a controller, leave out `replay_timeout` and
`forwarding_state_after_crash`.

### Verify the session and the routes

On the speaker:

```console
$ ironbgp peer list
ADDRESS           REMOTE-AS  TYPE  STATE          UPTIME   RCV  ACC  ADV
198.51.100.1          64497  eBGP  Established  00:00:59     0    0    2
$ ironbgp peer get 198.51.100.1
Address:    198.51.100.1
Local AS:   64496
Remote AS:  64497
Type:       eBGP (External)
State:      Established
Uptime:     00:01:04
Hold time:  90s
Received:   0 prefix(es)
Accepted:   0 prefix(es)
Advertised: 2 prefix(es)
Originated next hop: IPv4 rewrite, IPv6 rewrite
```

`ADV` is what the daemon has put in the peer's Adj-RIB-Out, including what is
still waiting to be sent. It is not proof of delivery: BGP acknowledges no
UPDATE. The proof is on the router.

**On an FRR router**, the neighbour configuration used for the run above
recognises the community, sets the discard next hop itself, caps the prefixes
and sends nothing back:

```text
ip route 192.0.2.1/32 blackhole
bgp community-list standard IRONBGP-BLOCK seq 5 permit 64496:666
!
route-map IRONBGP-IN permit 10
 match community IRONBGP-BLOCK
 set ip next-hop 192.0.2.1
exit
route-map IRONBGP-IN deny 100
exit
route-map IRONBGP-OUT deny 100
exit
!
router bgp 64497
 bgp router-id 198.51.100.1
 no bgp default ipv4-unicast
 neighbor 198.51.100.2 remote-as 64496
 neighbor 198.51.100.2 description ironbgpd
 !
 address-family ipv4 unicast
  neighbor 198.51.100.2 activate
  neighbor 198.51.100.2 route-map IRONBGP-IN in
  neighbor 198.51.100.2 route-map IRONBGP-OUT out
  neighbor 198.51.100.2 maximum-prefix 1000
 exit-address-family
exit
```

What it showed:

```console
router# show bgp ipv4 unicast summary
Neighbor        V         AS   MsgRcvd   MsgSent   TblVer  InQ OutQ  Up/Down State/PfxRcd   PfxSnt Desc
198.51.100.2    4      64496         6         5        2    0    0 00:01:02            2        0 ironbgpd

router# show bgp ipv4 unicast 203.0.113.10/32
BGP routing table entry for 203.0.113.10/32, version 1
Paths: (1 available, best #1, table default)
  Not advertised to any peer
  64496
    192.0.2.1 from 198.51.100.2 (198.51.100.2)
      Origin IGP, valid, external, best (First path received)
      Community: 64496:666

router# show ip route 203.0.113.10/32
Routing entry for 203.0.113.10/32
  Known via "bgp", distance 20, metric 0, best
  Status: Installed
    192.0.2.1 (recursive), weight 1
  *   unreachable (blackhole), weight 1

router# show bgp neighbors 198.51.100.2
  BGP state = Established, up for 00:01:02
  Hold time is 90 seconds, keepalive interval is 30 seconds
    Graceful Restart Capability: advertised and received
      Remote Restart timer is 120 seconds
      Peer has restarted (N-bit is set)
    End-of-RIB received: IPv4 Unicast
```

(Trimmed to the relevant lines.) Check: the session is Established with the
negotiated hold time; `PfxRcd` matches what the controller sent; each route
carries the community and is installed toward the discard; the speaker's
Graceful Restart capability shows its restart time and the "N" bit; and
End-of-RIB has been received, which happens only after `CompleteReplay` when
`replay_timeout` is set.

**On a BIRD router**, the same checks are `birdc show protocols all <name>`
(state, capabilities, route counts), `birdc show route protocol <name> all`
(every route with its communities) and `birdc show route 203.0.113.10/32 all`.

Finally, test enforcement itself: traffic to a blocked address should be
dropped and traffic to an unblocked one should not. Nothing on the speaker can
tell you that.

---

## 6. Operate it

### The gRPC API for a controller

Six services, in `proto/ironbgp/v1/management.proto`; the rendered reference is
[Management API reference](gen/api.md), with worked examples in
[The management API](dev/api.md).

| Service | What a controller uses it for |
|---|---|
| `OriginationService` | `OriginateRoute`, `OriginateRoutes` (batch), `WithdrawOriginatedRoute`, `WithdrawOriginatedRoutes` (batch), `OriginateUrgentRoutes` and `WithdrawUrgentRoutes` (up to 1,024 that must go first), `ListOriginatedRoutes` (paged, with `daemon_instance_id`), `GetOriginationLimits`, `GetExportStatus` (per-peer readback) |
| `PeerService` | `ListPeers`, `GetPeer`, `WatchPeers`, `AddPeer`, `RemovePeer`, `SoftReset`, `StartPeer`, `CompleteReplay` |
| `RibService` | `GetBestRoute`, `ListRoutes` (paged), `ListCandidates`, `WatchRoutes` |
| `PolicyService` | `SetImportDefault`, `SetExportDefault`, `ListStoredPolicies`, `ClearStoredPolicy` |
| `RpkiService` | `GetRpkiStatus`, `ValidateRoa` |
| `DaemonService` | `GetFeatures`: which request fields this daemon honours, so a client does not send one an older daemon would silently ignore |

The rules a controller has to build on:

- **Success means local acceptance.** An `OriginateRoute` that returns OK means
  the daemon holds the route, subject to best-path selection, export policy and
  next-hop resolution. It does not mean the router has it.
- **Name the process you write to.** A gRPC channel reconnects by itself, so after
  a restart your next write can succeed on a new process that has none of your other
  routes. Read `daemon_instance_id` (from `ListOriginatedRoutes`, or the first event
  of a watch stream), keep it, and send it with every write as
  `expect_daemon_instance_id`; on a batch, once, not on its entries. Another process
  refuses the write whole, with `FAILED_PRECONDITION` and the status detail
  `WrongDaemonInstance`, which carries its own ID. Then send your whole set again, to
  that ID. Look for the detail: `FAILED_PRECONDITION` without it is something else (an
  exact next hop that cannot be honoured). In `ironbgp-client`:
  `expect_daemon_instance` once, and `ClientError::wrong_daemon_instance()`. An older
  daemon ignores the field: check `GetFeatures` for `FEATURE_EXPECT_DAEMON_INSTANCE`
  (`ironbgp-client` does).
- **Originated routes are lost on every restart.** `daemon_instance_id`
  (returned by `ListOriginatedRoutes`) changes when the process does; a
  controller that sees a new one must send its whole set again.
- **Batches.** `OriginateRoutes` checks every entry first (a bad prefix or next
  hop, or two entries for one prefix that differ, refuses the whole batch with
  `INVALID_ARGUMENT`), then applies them in order a few thousand at a time. It
  is not atomic: others can see the first entries before the last, and a
  cancelled call may have applied a prefix of the batch. A request is limited
  to **4 MiB** encoded; a larger one is refused with `OUT_OF_RANGE` and nothing
  is applied, so split large sets. Responses are a few bytes, whatever the
  batch size.
- **Urgent changes.** `OriginateUrgentRoutes` and `WithdrawUrgentRoutes` are for
  routes that should reach peers soon, while they may still be taking a large
  batch or table. While a peer is owed urgent changes and others, it is sent
  3 UPDATEs of urgent changes, then 1 of everything else. They take at most
  **1,024 entries**; a longer batch is refused whole with `OUT_OF_RANGE`. In
  everything else they are the batch calls. Four things to keep to:
  - Use them only for what cannot wait. If everything is urgent, nothing is.
  - Send them on a gRPC connection of their own: on one that is also carrying a
    large batch, the batch's bytes arrive first.
  - Don't have the same prefix in an ordinary batch at the same time. The last
    change the daemon applies decides what is announced, so an older list still
    being applied can overwrite a newer urgent change.
  - A session that comes back is sent the routes last originated with the urgent
    call first: up to 10,000 for each family, less those withdrawn since. The
    daemon doesn't keep that list over its own restart, so replay those routes
    with the urgent call too, in batches it takes.
  - A router with Graceful Restart keeps your routes while the session is down.
    When it is back, the last 10,000 prefixes of each family withdrawn with the
    urgent call are withdrawn there early, unless they are originated again.
    Any other route withdrawn meanwhile stays on the router until End-of-RIB,
    which follows the whole table.

  In `ironbgp-client`: `originate_urgent_routes` and `withdraw_urgent_routes`,
  which return `ClientError::Unsupported` on an older daemon (gRPC's
  `UNIMPLEMENTED`); use the batch calls there.
- **Over the limit.** A call that would take a family past
  `max_originated_routes_v4`/`_v6` is refused whole with `RESOURCE_EXHAUSTED`,
  and nothing of it is applied. Prefixes already originated do not count again,
  so updating them works at the limit, and so does withdrawing. Sending the same
  call again does not help until something is withdrawn: raise an alarm, since
  these blocks are **not in place**, and send the ones that matter most in calls
  that fit. During a replay, don't call `CompleteReplay` while part of the set
  is refused: End-of-RIB would have the router drop the blocks that are missing.
- **Know the limit before you reach it.** `GetOriginationLimits` returns, for
  each family, `max_routes` (absent if no limit is set), the routes `originated`
  now, and the places held by requests `in_progress`, all as of one instant, with
  the `daemon_instance_id`. Call it when the controller starts and after every
  daemon restart: the limits are read once, when the daemon starts. Check that
  the controller's own limit is below `max_routes`, and that there is one. A
  request fits if it adds at most `max_routes - originated - in_progress` new
  routes, unless another request takes the room first. It is answered while
  batches are being applied and at the limit.
- **A refusal for the limit says so to a program.** It carries the same numbers,
  and how many routes the request `would_add`, in the status detail
  `OriginationLimitExceeded` (in `ironbgp-client`,
  `ClientError::origination_limit_exceeded()`), for each family whose limit it
  would have passed. Check for the detail, not just for the code: gRPC libraries
  also produce `RESOURCE_EXHAUSTED` by themselves, and then you don't know whether
  the call was applied. Never parse the text.
- **`ABORTED`: too many at once.** The daemon works on at most 64
  `OriginateRoute`, 64 `WithdrawOriginatedRoute` and 4 batches of each kind at a
  time, over all connections. One more is refused with `ABORTED` and its
  message is thrown away: nothing of it was applied, so send the same call again
  after a pause. Withdrawals have places of their own, so one is never refused
  because originations are at their limit. `RESOURCE_EXHAUSTED` is the limit on
  originated routes, which sending again does not cure.
- **A connection that fails** tells you nothing about the calls on it: read
  `ListOriginatedRoutes` or send the set again. Reconnect with a growing pause.
  Keep one connection and use it for everything; it may be idle for as long as
  you like.
- **Read the inventory a page at a time.** `ListOriginatedRoutes` with
  `page_size` returns `next_page_token` until the last page; a page also ends
  before 3 MiB. Without `page_size` it returns everything in one message, or
  fails with `FAILED_PRECONDITION` if that is over 4 MiB. `ListRoutes` works the same
  way.
- **Communities** are raw 32-bit values in the API: `64496:666` is
  `64496 × 65536 + 666 = 4226810522`.
- **Prefixes** are canonicalised: `203.0.113.10/24` is `203.0.113.0/24`.
- **Delivery readback.** `GetExportStatus(peer_address, prefixes)` answers, for
  up to 1,024 prefixes, whether the peer is to hold each route (and if not,
  why) and how far the daemon has got (`PENDING`, `QUEUED` with where it waits,
  `SENT`, `NOT_ADVERTISED`). `SENT` means handed to the session, not received.
- **Re-advertisement and MRAI.** By default a changed route goes at once:
  no peer has a MinRouteAdvertisementInterval (RFC 4271 §9.2.1.1), as in FRR
  ([ADR-091](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends)).
  A peer given `advertisement_interval` (seconds, config or `AddPeer`) is sent
  a change to a prefix announced to it less than that long ago only when the
  interval ends, carrying the last route selected. The interval runs from when
  the UPDATE was handed to the session, not from when it was decided, so a
  backlog cannot bring two closer. That holds whatever made the
  change: an update, a lost session, Graceful Restart, an export re-evaluation;
  and the table sent to a new session starts each prefix's interval (#180). A
  first announcement, a withdrawal and an announcement after a withdrawal are
  never held. Leave it
  unset on the sessions to the routers. Before ADR-091 eBGP peers had a fixed
  30 s; `advertisement_interval = 30` gives it back.
  `ironbgpd_bgp_mrai_held_total{peer}` counts what it holds.

**The reconcile loop.** The robust way to drive the daemon is level-triggered:
periodically, and after any error, read what the daemon holds, compare it with
what you want, fix the difference, read again, and only then call
`CompleteReplay`. It recovers from restarts, from lost responses and from
changes it did not make. The full procedure, including what to compare:
[Reconciling originated routes](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes).
A minimal pass with `ironbgp-client` (this is the program used for the run in
[section 5](#5-bring-it-up); it compares prefixes only, where a real controller
compares every attribute):

```rust,ignore
use std::collections::{BTreeMap, BTreeSet};

use ironbgp_client::{
    DaemonClient, IronbgpClient,
    types::{NextHopRequirement, Origin, OriginateRouteParams, Prefix},
};

const BLOCK: u32 = (64496 << 16) | 666; // community 64496:666

fn block(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "198.51.100.2".to_owned(), // the speaker's own session address
        origin: Origin::Igp,
        communities: vec![BLOCK],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: NextHopRequirement::ExportPolicy,
    }
}

async fn reconcile(
    client: &mut IronbgpClient,
    desired: &BTreeMap<Prefix, OriginateRouteParams>,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        // 1. Read the whole inventory and the instance id.
        let before = client.originated_routes().await?;
        // 2. Originate what is missing, withdraw what is extra.
        let held: BTreeSet<Prefix> = before.routes.iter().map(|r| r.prefix.clone()).collect();
        let missing: Vec<_> = desired
            .iter()
            .filter(|(p, _)| !held.contains(p))
            .map(|(_, r)| r.clone())
            .collect();
        let extra: Vec<String> = held
            .iter()
            .filter(|p| !desired.contains_key(p))
            .map(|p| p.to_string())
            .collect();
        if !missing.is_empty() {
            client.originate_routes(missing).await?;
        }
        if !extra.is_empty() {
            client.withdraw_originated_routes(extra).await?;
        }
        // 3. Done only if it now matches, on the same daemon process.
        let after = client.originated_routes().await?;
        let now: BTreeSet<Prefix> = after.routes.iter().map(|r| r.prefix.clone()).collect();
        if after.daemon_instance_id != before.daemon_instance_id
            || now != desired.keys().cloned().collect::<BTreeSet<_>>()
        {
            continue;
        }
        // 4. Release sessions held by replay_timeout; safe after every pass.
        if let Some(id) = &after.daemon_instance_id {
            client.complete_replay(id).await?;
        }
        return Ok(());
    }
}
```

**Watching instead of asking.** Between full passes, a controller can follow the
daemon with `WatchRoutes` (`peer_address = "local"` limits the snapshot to originated
routes) and `WatchPeers`:

1. Open the stream. Its first event carries the `daemon_instance_id`, whatever the event
   is, also when the table is empty. (`ironbgp-client` gives it as `RouteEvent::Instance`
   and `PeerEvent::Instance`.)
2. If it is not the ID you replayed to, the daemon restarted: send the whole set again,
   with the new ID as `expect_daemon_instance_id`, then `CompleteReplay`.
3. Apply the events to your view until the stream ends. It ends when the process does; a
   stream cannot be resumed, so discard the view and go to 1, with a growing pause.
4. Turn on HTTP/2 keepalives in your gRPC client. A host that loses power ends nothing: the
   stream stays open and silent, as it does when nothing changes. `ironbgp-client` sends a
   PING after 30 s of silence while a call is open and gives up 20 s later.
5. Still run a full comparison now and then. It finds what a controller's own mistakes, or
   another writer, changed.

`IronbgpClient::connect("http://127.0.0.1:50051")` connects over loopback;
`IronbgpClient::connect_tls` with a `ClientTls` for mutual TLS
([ironbgp-client](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-client/README.md)).
From another language, generate a client from the `.proto`. For ad hoc calls,
`grpcurl` works; reflection is off, so give it the schema (from a checkout):

```sh
ironbgp_grpc() { grpcurl -plaintext -import-path proto -proto ironbgp/v1/management.proto "$@"; }
ironbgp_grpc -d '{"routes": [{"prefix": "203.0.113.10/32", "next_hop": "198.51.100.2",
  "communities": [4226810522]}]}' 127.0.0.1:50051 ironbgp.v1.OriginationService/OriginateRoutes
ironbgp_grpc -d '{"page_size": 1000}' 127.0.0.1:50051 ironbgp.v1.OriginationService/ListOriginatedRoutes
ironbgp_grpc -d '{"daemon_instance_id": "<from ListOriginatedRoutes>"}' \
  127.0.0.1:50051 ironbgp.v1.PeerService/CompleteReplay
ironbgp_grpc -d '{"address": "198.51.100.1"}' 127.0.0.1:50051 ironbgp.v1.PeerService/StartPeer
```

For a daemon with mutual TLS replace `-plaintext` with
`-cacert ca.pem -cert client.pem -key client.key`.

### The CLI

`ironbgp --help` lists everything; the full reference with sample output is
[crates/ironbgp/README.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/README.md),
and a one-line-per-command list is [Running the daemon and CLI](commands/daemon-cli.md).

| Task | Command |
|---|---|
| Sessions at a glance | `ironbgp peer list` |
| One session in detail | `ironbgp peer get 198.51.100.1` |
| What we originate, and each peer's next hop | `ironbgp route list-originated` |
| The best route for one prefix | `ironbgp route best 203.0.113.10/32` |
| Originate or withdraw one route by hand | `ironbgp route originate <prefix> --next-hop <ip> [--community a:b]`, `ironbgp route withdraw <prefix>` |
| Live view | `ironbgp dashboard`, `ironbgp watch peers`, `ironbgp watch routes` |
| Stored policy changes | `ironbgp policy list`, `ironbgp policy clear <peer> import\|export` |

The CLI has no command for `StartPeer`, `CompleteReplay`, `GetExportStatus`,
`SoftReset` or the batch calls: use the client library or `grpcurl` as above.
`ironbgp route list` reads the whole Loc-RIB, a page at a time, and prints it
when it has all of it; for one prefix use `route best`.

### Metrics and alerts

Scrape `/metrics` (port `metrics_port`). Every series is listed in the
[Metrics reference](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#metrics-reference);
these are the ones to alert on in this profile. Thresholds are starting
points, not tested recommendations.

```promql
# The router session is down (page). With automatic_retry_limit = 0 nothing
# else tells you a router that refuses for ever.
ironbgpd_bgp_session_up == 0

# Sessions flapping
increase(ironbgpd_bgp_sessions_terminated_total[15m]) > 3

# Not ready, and why; degraded, and why
ironbgpd_health_ready == 0
ironbgpd_health_unmet_requirement == 1
ironbgpd_health_degraded == 1

# A restart's sessions were started by the timeout, not the controller
increase(ironbgpd_replay_timeouts_total[1h]) > 0
# End-of-RIB still withheld: the controller has not called CompleteReplay
ironbgpd_replay_incomplete == 1 and ironbgpd_sessions_held == 0

# Routes owed to the router have waited too long
ironbgpd_bgp_outbound_oldest_pending_seconds > 5

# API peer changes not saved: a restart would undo them
increase(ironbgpd_sidecar_write_failures_total[1h]) > 0

# Blocks not placed: refused at max_originated_routes_v4/_v6 (page)
increase(ironbgpd_originated_routes_refused_total[5m]) > 0
# Near that limit
ironbgpd_bgp_originated_routes / ironbgpd_originated_route_limit >= 0.9

# The retry bound stopped a session (only with automatic_retry_limit > 0)
increase(ironbgp_session_automatic_restarts_stopped_total[10m]) > 0

# A lost task (a session task is replaced; a required task ends the process)
increase(ironbgpd_task_failures_total[10m]) > 0
```

Compare `ironbgpd_bgp_originated_routes{afi}` with the controller's desired
count. Also alert on the process exiting (from systemd), on its memory (the
daemon exports no memory metric), and on the controller's own reconcile loop
finding work on several passes in a row. Enforcement latency, from the RPC to
traffic dropping, can only be measured with probes across the router.

A series for `replay_timeout` exists only when it is set; per-peer series are
removed with the peer. More:
[Health and monitoring](deploy/health.md).

### Health and readiness

`/livez` answers 200 until the daemon loses something it cannot run without,
and then the process exits `1`. `/readyz` answers 200 (`ok` or `degraded`, with
reasons) or 503 (`not_ready`, with reasons); the JSON is the same on both.
Ready does **not** mean the router session is up or the replay is done. The
reason codes and what each means: [Health and monitoring](deploy/health.md#reason-codes-you-are-most-likely-to-see).

### Logs

Standard output; under systemd, the journal. Search for these:

| Line | Means |
|---|---|
| `session established peer=… hold_time=…` | the session came up |
| `connection to the peer failed … cause=… next_attempt=…` | a connection failed before the session was up, why, and when the next attempt is due; repeats are limited. See [what to check for each cause](deploy/troubleshooting.md#a-session-wont-establish) |
| `session down peer=… reason=…` | it ended; `reason` is `notification`, `notification_sent`, `unclean`, `send_hold_timer_expired` or `operator_stop` |
| `NOTIFICATION sent` / `NOTIFICATION received` with `notification=Code/Subcode` | why, by name |
| `originated routes changed originated_ipv4=… total_ipv4=…` | the origination summary, at most every 10 s |
| `replay timeout passed without CompleteReplay …` | the controller did not replay in time |
| `log lines were lost … queue_full=… write_failed=…` | the log has a gap: standard output was not read fast enough, or could not be written. Routing is not affected. `ironbgpd_log_lines_dropped_total` counts the same lines ([When the log is not read](deploy/logging.md#when-the-log-is-not-read)) |
| `ironbgpd panicked panic_message=… location=…` | a defect in the daemon. Keep the whole line and report it; `ironbgpd_panics_total` counts them. Running out of memory, a stack overflow and SIGKILL leave no such line ([Panics](deploy/logging.md#panics)) |

Field names and recipes: [Logging](deploy/logging.md).

### Persistence, backup and restore

Keep two files: the configuration and the sidecar `dynamic_peers.toml`. The
daemon has commands for the sidecar; they read and write files only, so run
them as the daemon user:

```sh
sudo -u ironbgpd ironbgpd sidecar check   /etc/ironbgpd/ironbgpd.toml
sudo -u ironbgpd ironbgpd sidecar export  /etc/ironbgpd/ironbgpd.toml /var/lib/ironbgpd/sidecar-backup.toml
sudo -u ironbgpd ironbgpd sidecar restore /etc/ironbgpd/ironbgpd.toml /var/lib/ironbgpd/sidecar-backup.toml
```

`check` reports what is saved, or why a start would refuse the file. `export`
writes a `0600` copy, refuses to overwrite, and is safe while the daemon runs;
the copy holds any passwords. `restore` checks the backup, then replaces the
sidecar: **stop the daemon first**, since a running one does not load it.
A damaged sidecar stops the start, so restoring is also how you recover from
one ([Back up and restore](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#back-up-and-restore)).

Originated routes are not backed up anywhere: the controller is their record.

### Stopping and exit codes

`systemctl stop` sends SIGTERM (SIGINT is the same; a second one ends the
process at once with `1`). Within `shutdown_deadline` the daemon turns
`/readyz` to 503, refuses API changes with `UNAVAILABLE`, discards what it had
not sent, and closes every session:

| `shutdown_mode` | A Graceful Restart router with "N" | without "N" | without Graceful Restart |
|---|---|---|---|
| `withdraw` (default) | Cease / Hard Reset: it flushes our routes | Cease: it flushes | Cease: it flushes |
| `retain` | Cease: it keeps our routes as stale | no NOTIFICATION: it keeps them as stale | Cease: it flushes |

In the run above, which used `withdraw`, the stop logged
`NOTIFICATION sent … notification=Cease/Hard Reset` and the router showed
`Last reset …, Notification received (Cease/Administrative Shutdown/Hard Reset)`
with no prefixes left.

| Exit | Meaning |
|---|---|
| `0` | Clean |
| `1` | Something was not done in time (the `ERROR` line says what), or a second signal |
| `3` | A `withdraw` stop where a peer had not ended its side of the connection by the deadline, so it may not have read the Cease and may keep our routes as stale until its timer ends. Raise `shutdown_deadline` (and `TimeoutStopSec` above it) |

SIGKILL and a crash send no NOTIFICATION: a Graceful Restart router keeps our
routes as stale, as for any lost session. It also does when a required task is
lost, in either `shutdown_mode`. The daemon then exits with `1`, and may first
close its sessions, with Cease subcode 0 where that costs no routes.
([Stopping ironbgpd](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#stopping-ironbgpd).)

### Planned restarts and Graceful Restart

A restart costs the originated routes until the controller replays them. With
the configuration of [section 3](#the-api-driven-origination-profile) and a
router that helps, the router keeps its copy meanwhile. What to set on both
sides, the time budget, how to rehearse it and what goes wrong:
[Set up Graceful Restart](deploy/graceful-restart.md). The procedure for a
pilot:
[Pilot, Planned restart and upgrade](deploy/pilot.md#planned-restart-and-upgrade).

### Upgrades and rollback

An upgrade is a restart with another binary. Versions promise each other
compatibility **from one release to the next and back**, starting with the first
release after v0.1.0:
[Compatibility between versions](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#compatibility-between-versions).

**No upgrade or rollback between two versions has been rehearsed**, since only
one release exists. Below, *tested* means that a test in this repository
exercises the daemon's part of the step, with one version; every other step is
**not rehearsed**.

**Before**, with the old daemon running:

1. Read the [changelog fragments](https://github.com/dbrucknr/ironbgp/tree/main/changelog.d)
   since the version you run: changed defaults and refused settings.
2. Keep the old binary (or image digest) and copy the configuration. Back up the
   sidecar with the **old** binary: `ironbgpd sidecar export <config> <new file>`
   (*tested*).
3. Run the **new** binary's `check` as the daemon's user:
   `sudo -u ironbgpd ./ironbgpd check /etc/ironbgpd/ironbgpd.toml`. It reads the
   configuration, the sidecar and the route journal, and changes nothing
   (*tested*). If it reports an error, stop here: nothing has happened yet.
4. Use none of the new version's settings, in the file or in `AddPeer`, until
   you have decided not to go back.
5. Make sure the router will keep the routes: the running daemon was **started**
   with `shutdown_mode = "retain"`, and the
   [Graceful Restart checks](deploy/graceful-restart.md#verify-it-before-you-rely-on-it)
   pass. If not, every route goes at the stop and returns with the replay.

**Upgrade.** With several speakers announcing the same set, do one at a time, and
the next only after step 4 on the last.

1. Stop the daemon and note the time. The router's restart clock starts here, and
   **covers everything until a session is back, a failed attempt and the rollback
   included** ([The time budget](deploy/graceful-restart.md#the-time-budget)).
   Decide now the time at which you will go back.
2. Replace the binary, and start it.
3. The controller sees a new `daemon_instance_id`, replays its whole set and
   calls `CompleteReplay` (*tested*).
4. Check `ironbgpd --version`, `/readyz` without `degraded`, every session
   `Established`, every dynamic peer and stored policy present
   (`ironbgp peer list`, `ironbgp policy list`), and at the router the whole set,
   none of it stale.

**If the new version does not come up:**

- **It exits with status 1 at once.** The log says why. Stop the unit, or systemd
  goes on trying. A refused configuration or file is left as it was, and uses
  nothing up (*tested*): start the old binary.
- **It starts, but fails later or misbehaves.** Stop it and roll back.
  `forwarding_state_after_crash = "replay"` still sets the F bit after this, if
  the controller replays in time. With
  `forwarding_state_after_restart` alone, a new version that got past its
  configuration and then **failed** has used up the record of your planned stop
  (*tested*), so the router drops the routes when the old version's session
  returns, until they are sent again.

**Rollback:**

1. Run the **old** binary's `check`, with the new daemon still running if it is.
   It refuses what it cannot read:

   | It refuses | Do |
   |---|---|
   | a key or value in the configuration | put the old configuration back |
   | the sidecar, as newer | in step 3, `ironbgpd sidecar restore <config> <backup>` with the **old** binary (*tested*). Peers and policy changed since the backup are lost: make them again |
   | the route journal, by its version | in step 3, remove the kernel routes it names, then the file. Traffic on those routes stops until they are learned again |

2. If the new version's session came up, first let it finish: `CompleteReplay`
   called, and no stale route left at the router. A router that did not exchange
   the "N" bit with us (IOS-XR) otherwise deletes at the second stop every route
   still stale from the first (RFC 4724 §4.2, RFC 8538 §4.1). Skip this if the
   new version is doing harm.
3. Stop the new daemon, put the old binary back, make the repairs, run `check`
   again, and start it.
4. The controller replays again, and you check as in step 4 of the upgrade.

With `fib_install = true` both directions remove the last process's kernel routes
at the start and install them again as they are learned, so this host's
forwarding has a gap, whatever the peers do.

**Never go back to v0.1.0**: it ignores stored policy, and runs without those
restrictions. A version that still had the originated-route store needs its
[leftover file deleted first](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#coming-from-a-version-with-the-originated-route-store).

A controller should check `GetFeatures` before relying on a newer request
field, as `ironbgp-client` does before sending an exact next-hop request or a
`preserve` setting.

---

## 7. Troubleshooting

Start with `ironbgp peer list`, `curl -s http://127.0.0.1:9180/readyz` and
`journalctl -u ironbgpd`. For more detail, run with
`RUST_LOG=info,ironbgpd=debug,ironbgp_session=debug` for a while. The table
below covers the failures this profile meets most; every other known one,
with the exact log line, is in [Troubleshooting](deploy/troubleshooting.md).

| Symptom | Likely cause | Fix |
|---|---|---|
| The daemon exits `1` at start with `failed to parse config … unknown field` | A misspelt key | Fix the key the message names, at the line it gives |
| Exits `1` at start, nothing listening | The management or health port is in use, or no BGP listener could be bound (port 179 without `CAP_NET_BIND_SERVICE`) | Read the error; free the port, grant the capability or change `bgp_port` |
| `ironbgp` says `tcp connect error` | The API listens on `127.0.0.1` only, or another port | Run the CLI on the host, or configure mutual TLS and `--address https://…` |
| `PERMISSION_DENIED` | The client's certificate name is not in `write_clients` | Check the `management request denied` WARN for the names it carried |
| Peer `Idle`, `ironbgpd_sessions_held` is 1 | `replay_timeout` holds sessions until `CompleteReplay` | Expected after a start; the controller must call it, or the timeout starts them |
| Peer stays `Idle`/connecting, router shows no attempt | Firewall, or the router is more than one hop away (eBGP sends at TTL 1) | Check reachability both ways; set `ebgp_multihop` |
| `could not connect: Invalid argument` for a peer at an `fe80::` address | An IPv6 link-local address cannot be dialled: ironbgpd has no setting to name the interface | Have the router open the connection, or use an address that is not link-local on both ends |
| `NOTIFICATION received … OPEN Message Error/Bad Peer AS` | `local_as` / `remote_as` disagree with the router | Compare both ends |
| `refusing to connect to <peer>: TCP MD5 is required but cannot be enforced` | MD5 set, but not enforceable here (not Linux, or no kernel support) | Run on a kernel with MD5, or remove the password on both ends |
| MD5 session never connects | Password mismatch: the kernel drops the unsigned or wrongly signed SYN without a reply | Compare the passwords on both ends |
| Peer `Idle` after many Ceases; `the peer keeps refusing the session with a Cease` | `automatic_retry_limit` reached | Fix the router, then `StartPeer`; consider `automatic_retry_limit = 0` |
| Peer `Idle` after `max-prefix: …` | The router sent more than `max_prefixes_v4/_v6` | Find out why, then `StartPeer` |
| Established, `ADV` is 0 | `export_default` not `accept` on an eBGP peer (RFC 8212) | Set it, or `ironbgp policy set-export <peer> accept` |
| Route in `list-originated` but not advertised | Its next hop does not resolve in `next_hop_table` | Give the host a route to it, or use the session address as next hop; remove any blackhole route covering it |
| Router has our address as next hop, not the controller's | `originated_next_hop_v4 = "rewrite"`, the default | Signal blocks by community, or set `"preserve"` on that peer |
| `OriginateRoute` fails `FAILED_PRECONDITION` | An exact next hop was asked for and some established peer would get another | As above |
| A write fails `FAILED_PRECONDITION`, `expect_daemon_instance_id is not this process's` | The daemon restarted since the controller read the ID; nothing was applied | Have the controller send its whole set again, with the new ID |
| `OriginateRoutes` fails `OUT_OF_RANGE` | The request is over 4 MiB | Split the batch |
| `OriginateUrgentRoutes` or `WithdrawUrgentRoutes` fails `OUT_OF_RANGE` | More than 1,024 entries; nothing of it was applied | Split the batch, or send what can wait with the ordinary calls |
| An origination fails `RESOURCE_EXHAUSTED` naming `max_originated_routes_v4`/`_v6` | The call would pass the limit on originated routes; nothing of it was applied | `ironbgp route limits` shows the limit and the count. Withdraw what is no longer needed. If the table is meant to be that large, raise the limit, and the router's maximum-prefix first |
| A call fails `ABORTED`, `… requests of this kind (…) are in progress` | More calls of that kind at once than the daemon works on; nothing of it was applied | Send it again after a pause; send fewer at once. `ironbgpd_management_requests_refused_total{kind}` counts them |
| `SoftReset` fails `ABORTED`, `… its command queue is full` | That peer's session is not taking commands just now; no ROUTE-REFRESH was sent | Send it again after a pause. If it keeps failing, the session is stuck: see [troubleshooting](deploy/troubleshooting.md) |
| New management connections are closed at once; `management connections closed before they were served` (WARN) | `reason="max_connections"`: that many are open. `displaced`: more than 32 were starting at once | Find the client that opens them (`ss -tn sport = :50051`) and firewall the port; raise `max_connections` only if the clients are yours |
| `/readyz` degraded with `originated_routes_near_limit` | A family is within 10 % of its limit | As above, before originations are refused. Don't restart the daemon |
| A change to an existing route reaches the router seconds late; withdrawals and first announcements are prompt | The peer has an `advertisement_interval` (MRAI); there is none by default | Remove it, or set `0`, on that peer |
| IPv6 routes reach no eBGP peer over an IPv4 session | No `local_ipv6` (`ironbgpd_bgp_ipv6_next_hop_missing` = 1) | Set `local_ipv6` |
| After a stop, a crash or a restart the router has nothing | Originated routes are not saved, and Graceful Restart is not set on both sides | The controller must replay after every start; then [Set up Graceful Restart](deploy/graceful-restart.md#when-it-goes-wrong) |
| `/readyz` degraded with `replay_incomplete` | The timeout started the sessions; no `CompleteReplay` since, so no End-of-RIB | Have the controller finish its replay and call it |
| `/readyz` degraded with `kernel_fib_tracking_unavailable` | The next-hop table snapshot is resynchronising | Usually transient; the log gives the cause. If it keeps coming back, look for a flapping link or netlink errors |
| A stop exits `3`; the router keeps our routes as stale | The router did not end the connection before the deadline | Clear it on the router or wait for its timer; raise `shutdown_deadline` |

When the daemon is not the problem, it is usually the router's import policy,
its maximum-prefix action, or the forwarding of the discard next hop. Check
there.

---

## 8. Limits and known issues

Read these before you depend on ironbgp. The authoritative list of open gates
is [PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md);
issues are on [GitHub](https://github.com/dbrucknr/ironbgp/issues).

**For the origination profile**

- **Originated routes do not survive a restart.** The router can keep its copy
  until the controller has sent them again, only if both sides are set
  ([Set up Graceful Restart](deploy/graceful-restart.md)).
- **The pilot rollback has not been rehearsed** under load
  ([#288](https://github.com/dbrucknr/ironbgp/issues/288)), and vendor router
  software has been run only as virtual routers, never on hardware
  ([#287](https://github.com/dbrucknr/ironbgp/issues/287)). The 24-hour soak at
  scale is outstanding ([#286](https://github.com/dbrucknr/ironbgp/issues/286)).
- **Full-table origination is slow to converge**: about 50 CPU-seconds at 2.9M
  routes and one peer
  ([#509](https://github.com/dbrucknr/ironbgp/issues/509)); memory per route
  is higher than it needs to be ([#506](https://github.com/dbrucknr/ironbgp/issues/506)).
- **A "preserve" next hop is not checked** against the peer's subnet
  ([#351](https://github.com/dbrucknr/ironbgp/issues/351)).

**API and CLI**

- `ironbgp route list` and `ironbgp-client`'s `list_routes` hold the whole
  table in memory, and do not notice a daemon restart between pages.
- `RemovePeer` answers before the removal is applied and saved, so a save
  failure is seen only in the log and `ironbgpd_sidecar_write_failures_total`.
- `AddPeer` cannot make a peer a route reflection client: `is_rr_client` needs the file.
- There is no configuration reload or `UpdatePeer`
  ([#244](https://github.com/dbrucknr/ironbgp/issues/244)): changes are
  restarts.
- Management certificates are read only at startup; no CRL or OCSP.

**Sessions**

- The Send Hold Timer (8 minutes, or twice the hold time) is the only thing
  that closes a session to a router that stops reading, and it is not
  configurable ([#205](https://github.com/dbrucknr/ironbgp/issues/205)).
- `advertisement_interval` has no jitter
  ([#206](https://github.com/dbrucknr/ironbgp/issues/206)). KEEPALIVEs and
  repeated dials do: each interval is cut by up to a quarter at random
  (RFC 4271 §10). The first dial after a start or a lost session has none.
- A dead session task is replaced and reported, not prevented
  ([ADR-032](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)); a
  lost required task ends the process, and after some of them without
  NOTIFICATIONs
  ([ADR-120](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).

**With `fib_install = true` only**

- A route that is selected but not in the kernel is still advertised
  ([#317](https://github.com/dbrucknr/ironbgp/issues/317)); kernel
  routes are removed at every start rather than kept across a restart
  ([#314](https://github.com/dbrucknr/ironbgp/issues/314)).

**Where to go next**

| For | Read |
|---|---|
| Every configuration key | [crates/ironbgpd/README.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#configuration) |
| What survives a restart, the reconcile loop, the replay hold | [PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md) |
| Describing your deployment, and running beside an existing speaker: go/no-go, rollout, rollback | [Pilot](deploy/pilot.md) |
| Why it behaves as it does | [DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md) |
| A hands-on course with a lab router | [Learn ironbgp](learn/index.md) |
