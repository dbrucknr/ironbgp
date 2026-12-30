# Configuration

> **You'll need to know:** [eBGP and iBGP](../glossary.md#ebgp-and-ibgp),
> [Autonomous System (AS)](../glossary.md#autonomous-system-as) numbers, and the
> [requirements](index.md) of the host.

`ironbgpd` reads one TOML file, given as its only argument. It has a
`[daemon]` table for this speaker and one `[[peers]]` table per router it talks
to. Write the file, run `ironbgpd check` on it, and only then start the
daemon: the check makes the same decisions a start would, without touching
anything.

Every field, its default and its rules are in
[crates/ironbgpd/README.md, Configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#configuration).
This page is the short list of what to decide for a deployment; the
[Operator's guide](../operator-guide.md#3-configure) walks through a complete,
annotated configuration for the origination profile. What a
pilot sets differently, and why:
[Pilot, Configure for the pilot](pilot.md#configure-for-the-pilot).

## Minimal

```toml
[daemon]
local_as = 64500
bgp_id   = "192.0.2.10"

[[peers]]
address   = "192.0.2.1"
remote_as = 64501
```

This starts, but an eBGP peer with no policy is neither accepted from nor sent
anything (below).

## A starting point for a route-originating speaker

One eBGP peer (the router) that should receive the routes a
[controller](../glossary.md#controller) originates, and from which nothing is
expected in return:

```toml
[daemon]
local_as          = 64500
bgp_id            = "192.0.2.10"
hold_time         = 90
health_port       = 9180
metrics_port      = 9179
shutdown_mode     = "withdraw"
shutdown_deadline = 20
shutdown_message  = "ironbgpd: planned stop"
fib_install       = false               # only if this host forwards nothing itself
max_originated_routes_v4 = 1000000      # below the router's maximum-prefix limit
max_originated_routes_v6 = 200000

[[peers]]
address         = "192.0.2.1"           # the router
remote_as       = 64501
export_default  = "accept"              # RFC 8212: an eBGP peer is sent nothing otherwise
import_default  = "reject"              # the eBGP default, written out
max_prefixes_v4 = 100                   # we expect few or no routes from this peer
max_prefixes_v6 = 100
```

Every value is illustrative. `ironbgpd check` accepts both examples on this
page, with warnings: for this one, that Graceful Restart is off, so the router
drops every route at each stop and crash
([how to set it up](graceful-restart.md)). A fuller example, with Graceful Restart,
is in the
[operator's guide](../operator-guide.md#the-api-driven-origination-profile).

## What to decide

| Decision | Setting | Default | Why it matters |
|---|---|---|---|
| Who we are | `local_as`, `bgp_id` | required | `bgp_id = "0.0.0.0"` is refused. Some peers refuse a loopback identifier. It is never sent as a next hop: IPv4 routes that need our address go only over sessions with an IPv4 local address (`ironbgpd_bgp_ipv4_next_hop_missing{peer}` is 1 for one without) |
| IPv6 next hop | `local_ipv6` | none | Needed for IPv6 routes over an IPv4 session: a session over IPv6 is sent its own local address. Without it, **an IPv4 session is sent no IPv6 route to an eBGP peer**, and `ironbgpd_bgp_ipv6_next_hop_missing{peer}` is 1 |
| What we accept | `import_default` per peer | eBGP `reject`, iBGP `accept` | RFC 8212: an eBGP peer's routes are dropped unless policy accepts them |
| What we send | `export_default` per peer | eBGP `reject`, iBGP `accept` | RFC 8212: an eBGP peer is sent **nothing** unless policy allows it. The most common reason a new deployment advertises nothing |
| Next hop of originated routes | `originated_next_hop_v4` / `_v6` per peer | `rewrite` | `rewrite` sends an eBGP peer the session's own address (RFC 4271 §5.1.3); `preserve` sends the next hop the controller asked for ([ADR-018](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit)) |
| How soon a changed route goes | `advertisement_interval` per peer | none (`0`) | RFC 4271 §9.2.1.1 MRAI: with a value set, a change to a route announced to the peer less than this long ago waits for the rest of the interval. Leave it unset toward the routers of an API-driven deployment. **Changed:** before ADR-091 eBGP peers had a fixed 30 s; `30` restores it ([ADR-091](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends)) |
| How fast the peer is sent routes | `send_rate_limit` per peer | none | For a router that takes routes faster than it installs them. Leave it unset until you have measured it: [Limit how fast a peer is sent routes](send-rate-limit.md) |
| Kernel routes | `fib_install`, `fib_required`, `fib_table`, `next_hop_table`, `fib_journal` | install into table 254; not required | Whether this host forwards on the routes; the journal must be writable ([Kernel routing tables](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#kernel-routing-tables)) |
| Stopping | `shutdown_mode`, `shutdown_deadline`, `shutdown_message` | `withdraw`, 5 s, none | Whether kernel routes, and a Graceful Restart peer's copy of ours, survive a stop ([Health and monitoring](health.md#stopping)) |
| Restarts and crashes | `graceful_restart_time`, `restart_marker`, `shutdown_mode`, `replay_timeout`, `forwarding_state_after_crash` | off | **With the defaults the router drops every route we originated at each stop and crash**: [Set up Graceful Restart](graceful-restart.md) |
| Reconnection | `idle_hold_time`, `connect_retry_time`, `automatic_retry_limit` per peer | 1 s, 120 s, 10 | How fast a lost session comes back, and when automatic restarts stop ([Automatic restarts](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#automatic-restarts)) |
| Authentication | `md5_password` per peer, `tcp_md5_enforcement` | none, `required` | See [Requirements](index.md#operating-system-and-kernel) |
| Distance to the peer | `ebgp_multihop` or `ttl_security_hops` per peer | eBGP: TTL 1; iBGP: the OS default; GTSM off | **An eBGP peer more than one router hop away never connects without `ebgp_multihop`.** `ttl_security_hops` is RFC 5082 GTSM (TTL 255, low-TTL segments dropped; Linux only). The two cannot be combined ([Session TTL](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#session-ttl-ebgp-multihop-and-gtsm)) |
| Observability | `health_port`, `metrics_port` and their addresses | off, loopback | See [Health and monitoring](health.md) |

## A prefix limit on peers you don't expect routes from

A route-originating speaker usually expects nothing, or very little, from its
peers. A peer that suddenly sends a full table still costs memory even when
`import_default = "reject"` drops the routes, because they are kept in the
Adj-RIB-In before policy. Set a limit:

| Setting | Meaning |
|---|---|
| `max_prefixes_v4`, `max_prefixes_v6` | Checked against that family's Adj-RIB-In after each UPDATE. When exceeded, the session is closed with a Cease / Maximum Number of Prefixes Reached [NOTIFICATION](../glossary.md#notification) (RFC 4486 §4). The two are independent |
| `max_prefixes_restart` | Seconds after such a Cease before the session is started again. Absent or `0`: the session **stays down**, even if the peer connects, until `StartPeer` or a daemon restart |
| `automatic_retry_limit` | After that many consecutive limit restarts the session stays down until `StartPeer`. A session that stays up for an hour starts the count again |

`ironbgpd check` warns about a limit of `0` (the first prefix of that
family tears the session down) and about `max_prefixes_restart` without a
limit. **There is no combined `max_prefixes` field**: use the two per-family
fields.

**A misspelt key is refused.** Every table refuses a key it does not define,
so `ironbgpd check` and a start stop with the key's name, its table and its
line, for example
``failed to parse config ironbgpd.toml: unknown field `max_prefix` in [[peers]], expected one of …``,
instead of leaving the limit off.

## Management API

The gRPC API can change routing, so treat access to it as access to the
router.

| Listener | Who can change state |
|---|---|
| Loopback, plaintext (the default) | every local user and process that can connect |
| Any address with `[daemon.management.tls]` | only client certificates listed in `write_clients`; `read_clients` may only read |
| Non-loopback with `allow_insecure = true` | **anyone who can reach the port** |
| Non-loopback without either | the daemon refuses to start |

```toml
[daemon.management]
address = "192.0.2.10"

[daemon.management.tls]
certificate   = "tls/server.pem"
private_key   = "tls/server.key"
client_ca     = "tls/client-ca.pem"
write_clients = ["dns:controller.example"]
read_clients  = ["dns:monitor.example"]
```

`[daemon.management] max_connections` (default 64) is the most connections
served at once; one more is closed. The process's limit on open files
(`LimitNOFILE`) has to leave room for BGP beside them
([The systemd unit](../operator-guide.md#the-systemd-unit)).

The files must exist and agree, or `check` and startup fail; relative paths
are from the configuration file's directory. Creating certificates, rotating
them and firewalling the port:
[Securing the management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#securing-the-management-api).
The CLI connects with `--tls-ca`, `--tls-cert`, `--tls-key` and an `https://`
address ([Running the daemon and CLI](../commands/daemon-cli.md)).

## Check before every start

```sh
ironbgpd check /etc/ironbgpd/config.toml
```

Exit status 0 means the configuration may be started; warnings, if any, are
on stderr. Exit status 1 lists every error found. The check reads the saved
peers in the sidecar too, since the daemon runs both together, and the route
journal if there is one. It cannot know
whether the kernel supports TCP MD5 or route writes, or whether the daemon's
user may bind port 179; those show up at startup
([Checking a configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#checking-a-configuration)).

## Saved state

Peers added and policy changed through the API are saved in a sidecar file
beside the configuration and survive a restart; **originated routes do not**,
so the controller must replay them after every start. Back up and restore the
sidecar with `ironbgpd sidecar export` / `restore`. What survives, and how a
controller reconciles its routes:
[crates/ironbgpd/PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md).
The sidecar (`dynamic_peers.toml`) and, by default, the route journal
(`<config>.fib-journal`) live beside the configuration file, and are replaced
by writing a new file and renaming it, so it is the **directory** that must be
writable. If the sidecar cannot be replaced, `check` warns, `AddPeer` and
policy changes are refused, and a `RemovePeer` lasts only until the next start
(`ironbgpd_sidecar_write_failures_total`). With
`fib_install = true` an unusable journal stops the start; point `fib_journal`
at a writable path (a tmpfs such as a directory under `/run` is enough), for
example when the configuration is mounted read-only.
