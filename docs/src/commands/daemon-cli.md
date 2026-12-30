# Running the daemon and CLI

The configuration reference (every `[daemon]` and `[[peers]]` field), health,
shutdown, metrics, management-API security and gRPC examples are in
[crates/ironbgpd/README.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md).
What survives a restart, the sidecar, and how a controller replays its routes
are in [crates/ironbgpd/PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md).
Every CLI command, with sample output, is in
[crates/ironbgp/README.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/README.md).
This page only lists the invocations.

## ironbgpd

Any other argument that starts with `-` is an error: exit 1, with the usage on
standard error. Write a file whose name starts with `-` as `./-name`.

| Command | What it does / when |
|---|---|
| `cargo build --release -p ironbgpd` | Builds `target/release/ironbgpd` |
| `ironbgpd --help`, `ironbgpd --version` | Prints the commands, options and environment variables, or the version; exit 0 (`-h` and `-V` are the same) |
| `ironbgpd check config.toml` | Reads and decides everything a start would, binds and writes nothing. Exit 0: may start (warnings on stderr); exit 1: may not, every error listed. Use in CI and before a deployment |
| `RUST_LOG=info ironbgpd config.toml` | Runs the daemon. `RUST_LOG` takes `error`, `warn`, `info`, `debug`, `trace` or per-module filters such as `ironbgpd=debug,ironbgp_session=debug`; unset, the daemon logs `warn` and above ([Logs](../deploy/health.md#logs)) |
| `RUST_LOG=info cargo run -p ironbgpd -- config.toml` | The same without a separate build step |
| `ironbgpd sidecar check config.toml` | Checks the saved-state sidecar that belongs to `config.toml` |
| `ironbgpd sidecar export config.toml <backup-file>` | Backs up the dynamic peers and stored policy |
| `ironbgpd sidecar restore config.toml <backup-file>` | Restores such a backup |
| `kill -TERM <pid>` | Coordinated shutdown (SIGINT is the same); what peers are told depends on `shutdown_mode` |

The repository's `config.toml` is the local interop configuration (BGP on
1180, gRPC on 50052, one GoBGP peer at `127.0.0.2`); `just dev` runs it.

## Health and metrics

Both are off unless configured, and bind loopback by default.

| Command | What it shows |
|---|---|
| `curl -s http://127.0.0.1:9180/readyz` | 200 once startup is complete and the daemon is serving; 503 with the reasons otherwise (`health_port = 9180`) |
| `curl -s http://127.0.0.1:9180/livez` | 200 until the daemon loses something it cannot run without |
| `curl -s http://127.0.0.1:9179/metrics \| grep ironbgpd` | Prometheus metrics (`metrics_port = 9179`). The metrics reference and useful PromQL are in crates/ironbgpd/README.md, Observability |

## ironbgp (CLI)

Global options go before or after the subcommand: `--address <URL>` (env
`IRONBGP_ADDRESS`, default `http://127.0.0.1:50051`), and for a daemon with
mutual TLS `--tls-ca`, `--tls-cert`, `--tls-key` (env `IRONBGP_TLS_CA`,
`IRONBGP_TLS_CERT`, `IRONBGP_TLS_KEY`) with an `https://` address, plus
`--tls-server-name` when the certificate's name differs from the host.
From a checkout, prefix each command with `cargo run -q -p ironbgp --`.

| Command | What it does |
|---|---|
| `ironbgp peer list` | Every configured peer and its session state |
| `ironbgp peer get 192.0.2.1` | One peer in detail |
| `ironbgp peer add 192.0.2.1 --remote-as 64500` | Adds a peer at runtime. Options: `--port`, `--import-default accept\|reject`, `--export-default accept\|reject` (RFC 8212 defaults: reject for eBGP, accept for iBGP), `--md5-password`, `--originated-next-hop-v4 rewrite\|preserve`, `--originated-next-hop-v6 rewrite\|preserve`, `--advertisement-interval`, `--max-prefixes-v4`, `--max-prefixes-v6`, `--max-prefixes-restart`, `--hold-time`, `--connect-retry-time`, `--stale-route-time`, `--role provider\|rs\|rs_client\|customer\|peer` (what this daemon is to the peer), `--confederation-member`, `--blackhole-authorized-prefixes`, `--ebgp-multihop`, `--ttl-security-hops`, `--import-default-v6 accept\|reject`, `--next-hop-self`, `--shutdown-message`, `--idle-hold-time`, `--max-idle-hold-time`, `--automatic-retry-limit` (as the config keys; nothing is taken from the config file's entry). What `ironbgpd check` would warn about is printed as `warning: …` |
| `ironbgp peer remove 192.0.2.1` | Removes it; its routes are withdrawn first |
| `ironbgp route list` | Best routes in the Loc-RIB; `--peer <ADDRESS>` for one peer's winners |
| `ironbgp route best 198.51.100.0/24` | Best route for a prefix |
| `ironbgp route candidates 198.51.100.0/24` | Every candidate for a prefix |
| `ironbgp route originate 198.51.100.1/32 --next-hop 192.0.2.254 --community 64496:666` | Originates a route. Also `--origin igp\|egp\|incomplete`, `--local-pref`, `--med` (sent to every peer, eBGP included), `--exact-next-hop` (fail unless every eligible peer is sent exactly `--next-hop`). For IPv6, `--next-hop ::` means the daemon's `local_ipv6` |
| `ironbgp route withdraw 198.51.100.1/32` | Withdraws an originated route (no-op if absent) |
| `ironbgp route list-originated` | Every originated route |
| `ironbgp route limits` | For each family: the limit on originated routes (`none` if not set), the routes originated, the places held by requests in progress, and the room left |
| `ironbgp policy set-import 192.0.2.1 reject` | Replaces a peer's import default (soft reconfiguration); saved, and overrides the config file across restarts |
| `ironbgp policy set-export 192.0.2.1 accept` | The same for export |
| `ironbgp policy list` | Saved policy changes |
| `ironbgp policy clear 192.0.2.1 import` | Deletes a saved change (`import` or `export`) |
| `ironbgp watch routes` | Streams the current best routes, `END_INITIAL`, then live changes |
| `ironbgp watch peers` | The same for peer state |
| `ironbgp rpki status` | RTR session and ROA cache statistics |
| `ironbgp rpki validate 198.51.100.0/24 64500` | Validates a prefix and origin AS against the ROA cache |
| `ironbgp dashboard` | Live TUI of peers and routes (`q` quits) |

## gRPC directly (`grpcurl`)

Reflection is off by default, so give `grpcurl` the schema, from the
repository root:

```sh
ironbgp_grpc() { grpcurl -plaintext -import-path proto -proto ironbgp/v1/management.proto "$@"; }
ironbgp_grpc 127.0.0.1:50051 list
ironbgp_grpc 127.0.0.1:50051 ironbgp.v1.PeerService/ListPeers
ironbgp_grpc -d '{"prefix": "198.51.100.0/24"}' 127.0.0.1:50051 ironbgp.v1.RibService/GetBestRoute
```

More examples, and the mutual-TLS flags, are under "gRPC management API" in
crates/ironbgpd/README.md. The schema is `proto/ironbgp/v1/management.proto`.

## Container image

```sh
docker pull ghcr.io/dbrucknr/ironbgp:main
```

It holds `ironbgpd` and the `ironbgp` client.
Every push to `main` publishes `:main` and an immutable `:sha-<commit>`, not
`:latest`; `v*.*.*` tags publish version tags and `:latest`
([RELEASING.md](https://github.com/dbrucknr/ironbgp/blob/main/RELEASING.md)).
To check where an image came from, see
[Verifying what you downloaded](../deploy/index.md#verifying-what-you-downloaded). A Compose example with
GoBGP is in [Topologies](../topologies/index.md#ironbgpd-and-gobgp-in-docker-compose).
Releases: [RELEASING.md](https://github.com/dbrucknr/ironbgp/blob/main/RELEASING.md).
