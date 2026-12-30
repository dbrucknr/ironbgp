# ironbgp

The command-line management tool for `ironbgpd`. Connects to a running daemon over its
gRPC management API and provides subcommands for inspecting peers, adding and removing peers
at runtime, querying the Loc-RIB, changing routing policy, and displaying a live TUI dashboard.

---

## Installation

```bash
# Build from the workspace root
cargo build -p ironbgp --release

# The binary is at
./target/release/ironbgp

# Or run directly without installing
cargo run -p ironbgp -- <SUBCOMMAND>
```

---

## Global options

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--address <URL>` | `IRONBGP_ADDRESS` | `http://127.0.0.1:50051` | Daemon gRPC endpoint |
| `--tls-ca <FILE>` | `IRONBGP_TLS_CA` | — | CA that signed the daemon's certificate |
| `--tls-cert <FILE>` | `IRONBGP_TLS_CERT` | — | Client certificate |
| `--tls-key <FILE>` | `IRONBGP_TLS_KEY` | — | Private key for `--tls-cert` |
| `--tls-server-name <NAME>` | `IRONBGP_TLS_SERVER_NAME` | host in `--address` | Name expected in the daemon's certificate |

```bash
# A remote daemon needs mutual TLS
ironbgp --address https://10.0.0.2:50051 \
  --tls-ca ca.pem --tls-cert operator.pem --tls-key operator.key peer list

# Or set once in the environment
export IRONBGP_ADDRESS=https://10.0.0.2:50051
export IRONBGP_TLS_CA=ca.pem
export IRONBGP_TLS_CERT=operator.pem
export IRONBGP_TLS_KEY=operator.key
ironbgp peer list
ironbgp route list
```

The `--tls-ca`, `--tls-cert` and `--tls-key` flags go together and need an `https://`
address. The daemon's gRPC port is configured via `grpc_port` in `ironbgpd.toml`
(default `50051`), and by default it listens on `127.0.0.1` only — see
[Securing the management API](../ironbgpd/README.md#securing-the-management-api).
See [crates/ironbgpd/README.md](../ironbgpd/README.md) for the full daemon configuration reference.

---

## Commands

### `peer list`

Print a table of all configured BGP peers and their current session state.

```bash
ironbgp peer list
```

Example output:

```
ADDRESS          REMOTE-AS  TYPE  STATE        UPTIME    RCV  ACC  ADV
10.0.0.1             65001  eBGP  Established  00:03:45    5    4    3
10.0.0.2             65003  eBGP  Idle         —           0    0    0
```

| Column | Description |
|---|---|
| `ADDRESS` | Configured peer IP address |
| `REMOTE-AS` | Remote AS number |
| `TYPE` | `eBGP` (different AS) or `iBGP` (same AS); `—` when idle |
| `STATE` | BGP FSM state — `Established` or `Idle` |
| `UPTIME` | `HH:MM:SS` since the session last reached Established; `—` when idle |
| `RCV` | Routes in Adj-RIB-In (all received prefixes, pre-policy) |
| `ACC` | Routes from this peer that are the current best path in Loc-RIB |
| `ADV` | Routes currently being advertised to this peer (Adj-RIB-Out size) |

---

### `peer get <ADDRESS>`

Print a detailed view of a single peer.

```bash
ironbgp peer get 10.0.0.1
```

```
Address:    10.0.0.1
Local AS:   65002
Remote AS:  65001
Type:       eBGP (External)
State:      Established
Uptime:     00:03:45
Hold time:  90s
Received:   5 prefix(es)
Accepted:   4 prefix(es)
Advertised: 3 prefix(es)
```

A session that came up without BGP capabilities, because the peer refused ours
(RFC 5492 §3), has one more line under `State`; `peer list` marks it at the end
of its row:

```
            no capabilities: IPv4 unicast only; the peer refused ours
```

Exits with an error if the address is not a configured peer.

---

### `peer add <ADDRESS> --remote-as <ASN> [opts]`

Add a new BGP peer at runtime. The session starts immediately; other established
sessions are unaffected. Calling `peer add` for an already-configured peer is a no-op.
It prints `Peer … added.` once the daemon has added and saved the peer. If the daemon refuses
it (it cannot be saved, its TCP MD5 key cannot be installed, or the same address is still being
removed) the command prints the reason, exits 1, and nothing is added.

```bash
# Minimal — import/export policy defaults to RFC 8212 (reject for eBGP, accept for iBGP)
ironbgp peer add 10.0.0.3 --remote-as 65003

# Explicit policy overrides
ironbgp peer add 10.0.0.3 --remote-as 65003 \
    --import-default accept \
    --export-default accept

# Non-standard port and TCP MD5 authentication (RFC 2385)
ironbgp peer add 10.0.0.3 --remote-as 65003 \
    --port 1179 \
    --md5-password "s3cr3t"
```

| Argument | Required | Description |
|---|---|---|
| `<ADDRESS>` | ✓ | Peer IPv4 or IPv6 address |
| `--remote-as` | ✓ | Remote AS number. AS 0 and AS 23456 (`AS_TRANS`) are rejected. |
| `--port` | — | TCP port (default: 179) |
| `--import-default` | — | `accept` or `reject`. Omit for RFC 8212 default. |
| `--export-default` | — | `accept` or `reject`. Omit for RFC 8212 default. |
| `--md5-password` | — | RFC 2385 TCP MD5 authentication password, 1–80 bytes |
| `--originated-next-hop-v4`, `--originated-next-hop-v6` | — | `rewrite` (default) or `preserve`: the NEXT_HOP of an IPv4 or IPv6 route this daemon originates, toward this peer. See [`route originate`](#route-originate-prefix---next-hop-address---med-n---exact-next-hop) |
| `--advertisement-interval`, `--max-prefixes-v4`, `--max-prefixes-v6`, `--max-prefixes-restart`, `--hold-time`, `--connect-retry-time`, `--stale-route-time`, `--ebgp-multihop`, `--ttl-security-hops`, `--idle-hold-time`, `--max-idle-hold-time`, `--automatic-retry-limit` | — | A number, as the config key of that name |
| `--role` | — | `provider`, `rs`, `rs_client`, `customer` or `peer`: what this daemon is to the peer (RFC 9234) |
| `--import-default-v6` | — | `accept` or `reject` for IPv6 alone. Omit to follow `--import-default` |
| `--blackhole-authorized-prefixes` | — | The prefixes the peer may blackhole within (RFC 7999), separated by commas |
| `--shutdown-message` | — | RFC 9003 text for an Administrative Shutdown |
| `--confederation-member`, `--next-hop-self` | — | Flags, as the config keys |

An option left out has its default, also when the config file has an entry for the address.
What `ironbgpd check` would warn about is printed to stderr as `warning: …`; the peer is added
and the exit status is 0.

The peer is a positional argument because `--address` is the daemon's endpoint
URL on every subcommand (see [Global options](#global-options)). `peer add --address 10.0.0.3`,
the form earlier releases documented, is refused: `--address` takes a URL, and
the error says to give the peer as `peer add 10.0.0.3`.

An invalid `--md5-password` is reported without quoting it. A value passed on
the command line is still visible in shell history and the process list, and
one that starts with `-` must be written `--md5-password=-…`. Quote a value
that contains spaces: otherwise the shell splits it, and the error names the
leftover part.

---

### `peer remove <ADDRESS>`

Remove a peer at runtime. All routes learned from this peer are withdrawn from the
Loc-RIB before state is cleaned up. Other sessions are unaffected.

```bash
ironbgp peer remove 10.0.0.3
```

Returns an error if the address is not a configured peer.

> **Note:** removal triggers immediate RIB re-convergence. All routes learned from
> this peer are withdrawn from the Loc-RIB, best-path re-selection runs for every
> affected prefix, kernel FIB routes are updated synchronously, and every other
> established peer receives the resulting BGP UPDATEs. For a peer with a large route
> table this causes a brief stall in BGP event processing. See
> [crates/ironbgp-client/README.md](../ironbgp-client/README.md) for the full
> side-effect breakdown.

---

### `route list [--peer <ADDRESS>]`

Print all best routes in the Loc-RIB. Pass `--peer` to filter to routes whose best-path
winner is a specific peer.

```bash
# All best routes
ironbgp route list

# Only routes learned from 10.0.0.1
ironbgp route list --peer 10.0.0.1
```

```
PREFIX               PEER             NEXT-HOP         AS-PATH               ORIGIN   MED
192.168.1.0/24       10.0.0.1         10.0.0.1         65001                 IGP      —
10.0.0.0/8           10.0.0.2         10.0.0.2         65003 65100           EGP      100
```

`AS_SET` segments are enclosed in braces: `{65001 65002}`.

---

### `route best <PREFIX>`

Show the best route for a CIDR prefix, or report that no route exists.

```bash
ironbgp route best 192.168.1.0/24
```

```
Prefix:      192.168.1.0/24
Peer:        10.0.0.1 (eBGP)
Next-hop:    10.0.0.1
AS-path:     65001
Origin:      IGP
Local-pref:  —
MED:         —
Communities: 65001:100
```

When no route is present:

```
No route for 192.168.1.0/24.
```

Exits `0` even when no route is found — absence of a route is not an error.

---

### `route candidates <PREFIX>`

List every route for a prefix that passed import policy across all peers, not only the
best-path winner. Useful for diagnosing best-path selection when multiple peers advertise
the same prefix.

```bash
ironbgp route candidates 192.168.1.0/24
```

Output format is the same table as `route list`.

---

### `route originate <PREFIX> --next-hop <ADDRESS> [--med <N>] [--exact-next-hop]`

Inject a route into the Loc-RIB from this daemon (not received from a peer). The route
is immediately advertised to all peers whose export policy accepts it.

```bash
ironbgp route originate 203.0.113.0/24 --next-hop 10.0.0.2
ironbgp route originate 198.51.100.0/24 --next-hop 10.0.0.2 --med 100
# IPv6, with the daemon itself (its `local_ipv6`) as the next hop:
ironbgp route originate 2001:db8:1::/48 --next-hop ::
```

**A peer is not necessarily sent `--next-hop`.** By default an eBGP peer is sent this daemon's own
address on the session (RFC 4271 §5.1.3), an iBGP peer the next hop given. Success means the
daemon accepted the route, not that a peer has received or installed it. The command prints the
next hop in each peer's Adj-RIB-Out entry for the prefix as it returns, and says when it is not the
one asked for. That entry is an observation, not a delivery receipt: it can be a better learned
path for the prefix, or an earlier advertisement while a newer one is held back (MRAI) or queued:

```text
Originated with next hop 10.0.0.2.
  peer 192.0.2.1 is sent next hop 192.0.2.254 (not the one requested)
  peer 192.0.2.7 is sent next hop 10.0.0.2
```

- `peer add --originated-next-hop-v4 preserve` (and `-v6`) makes that peer be sent the next hop
  given. This goes beyond what RFC 4271 §5.1.3 allows by default toward an external peer, which
  needs the peer to share a subnet with the address; the daemon does not check that.
- `--exact-next-hop` makes the command fail with `FAILED_PRECONDITION`, originating nothing, when
  an established peer that export policy lets receive the route would be sent it with another
  next hop. A peer that comes up later is never sent this route with another next hop: it is
  withheld. This constrains only the originated route: a learned route for the same prefix that
  wins best-path selection is sent as usual, with its own next hop.

---

### `route withdraw <PREFIX>`

Remove a previously originated route. A BGP WITHDRAW is sent to all peers that received it.

```bash
ironbgp route withdraw 203.0.113.0/24
```

---

### `route list-originated`

List all routes currently originated via this daemon (not learned from peers).

```bash
ironbgp route list-originated
```

---

### `watch routes`

Stream live RIB changes — new routes, withdrawals, and an initial snapshot of the current
RIB. Press Ctrl-C to stop.

```bash
ironbgp watch routes
```

Events are printed as they arrive. The stream opens with `Current` events for every route
already in the RIB, followed by an `EndInitial` marker, then `Announced` and `Withdrawn`
events for subsequent changes.

Both watch commands print the `daemon_instance_id` of the process they watch to standard error
first. Both stop at the first error, including a daemon message that breaks the
schema's rules.

---

### `watch peers`

Stream live peer state changes.

```bash
ironbgp watch peers
```

Each line is `CURRENT`, `CHANGED` or `REMOVED` with the peer, or `END_INITIAL`.

---

### `policy set-import <ADDRESS> <accept|reject>`

Change the import-policy default for a peer at runtime, without tearing down the BGP
session (soft reconfiguration).

```bash
ironbgp policy set-import 10.0.0.1 accept
ironbgp policy set-import 10.0.0.1 reject
```

When changed to `accept`, the daemon immediately re-evaluates the peer's Adj-RIB-In and
installs newly accepted routes into Loc-RIB. Changes propagate as BGP UPDATEs to all
other established peers.

When changed to `reject`, previously accepted routes are withdrawn from Loc-RIB and
corresponding WITHDRAWs are sent to peers.

**The change is saved** before the command succeeds and overrides the daemon's config file across
restarts; the same holds for `set-export`. If it cannot be saved the command fails and nothing
changes. See
[stored policy changes](../ironbgpd/PERSISTENCE.md#stored-policy-changes).

---

### `policy set-export <ADDRESS> <accept|reject>`

Change the export-policy default for a peer at runtime.

```bash
ironbgp policy set-export 10.0.0.1 accept
ironbgp policy set-export 10.0.0.1 reject
```

---

### `policy list`

Every saved policy change, what is in force for IPv4 and IPv6, and whether the config file has
changed since (then reject wins).

```bash
ironbgp policy list
```

---

### `policy clear <ADDRESS> <import|export>`

Delete a saved change and return the peer to its config file entry (or, for a peer added at
runtime, to what `peer add` gave).

```bash
ironbgp policy clear 10.0.0.1 export
```

---

### `dashboard`

Open a live-updating TUI dashboard showing all peers and routes. Press `q` or Ctrl-C to
exit and restore the terminal.

```bash
ironbgp dashboard
```

```
┌─ Peers ────────────────────────────────────────────────────────────────────┐
│ ADDRESS        REMOTE-AS  TYPE   STATE        UPTIME    RCV  ACC  ADV      │
│ 10.0.0.1           65001  eBGP   Established  00:03:45    5    4    3      │
└────────────────────────────────────────────────────────────────────────────┘
┌─ Routes ───────────────────────────────────────────────────────────────────┐
│ PREFIX               PEER             NEXT-HOP   AS-PATH    ORIGIN  MED   │
│ 192.168.1.0/24       10.0.0.1         10.0.0.1   65001      IGP     —     │
└────────────────────────────────────────────────────────────────────────────┘
 Daemon: http://127.0.0.1:50051 | Refreshed: 00:00:01 ago | q: quit
```

The daemon is polled every 2 seconds. If a poll fails, the status bar shows the error.

---

## Policy reload workflow

A common production pattern: start with RFC 8212 reject-all defaults for safety, let the
session come up and verify the peer is healthy, then open up policy without disrupting
the session.

```bash
# 1. Session comes up; no routes flowing (RFC 8212 defaults)
ironbgp peer get 10.0.0.1
# State: Established, RCV: 10, ACC: 0

# 2. Accept imports from this peer
ironbgp policy set-import 10.0.0.1 accept
ironbgp route list
# Routes now appear in Loc-RIB

# 3. Start advertising to a downstream peer
ironbgp policy set-export 10.0.0.2 accept
# Downstream peer receives UPDATEs immediately
```

---

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Error (connection failed, unknown peer, invalid argument, etc.) |

Error messages are printed to stderr. `route best <PREFIX>` exits `0` even when no route
is found.

---

## Building for a remote host

The daemon runs on Linux. The CLI can be built on macOS and copied over.

```bash
# Build a Linux aarch64 release binary (e.g. for an ARM server)
cargo build -p ironbgp --release --target aarch64-unknown-linux-gnu

# Copy to the server
scp target/aarch64-unknown-linux-gnu/release/ironbgp user@router:/usr/local/bin/
```

---

## License

MIT
