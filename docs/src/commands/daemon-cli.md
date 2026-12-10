# Running the daemon and CLI

The configuration reference (every `[daemon]` and `[[peers]]` field), health,
shutdown, metrics, management-API security and gRPC examples are in
[crates/pathvectord/README.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md).
What survives a restart, the sidecar, and how a controller replays its routes
are in [crates/pathvectord/PERSISTENCE.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md).
Every CLI command, with sample output, is in
[crates/pathvector/README.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector/README.md).
This page only lists the invocations.

## pathvectord

`pathvectord` takes positional arguments only; it has no `--help`.

| Command | What it does / when |
|---|---|
| `cargo build --release -p pathvectord` | Builds `target/release/pathvectord` |
| `pathvectord check config.toml` | Reads and decides everything a start would, binds and writes nothing. Exit 0: may start (warnings on stderr); exit 1: may not, every error listed. Use in CI and before a deployment |
| `RUST_LOG=info pathvectord config.toml` | Runs the daemon. `RUST_LOG` takes `error`, `warn`, `info`, `debug`, `trace` or per-module filters such as `pathvectord=debug,pathvector_session=debug`; unset, the daemon logs `warn` and above ([Logs](../deploy/health.md#logs)) |
| `RUST_LOG=info cargo run -p pathvectord -- config.toml` | The same without a separate build step |
| `pathvectord sidecar check config.toml` | Checks the saved-state sidecar that belongs to `config.toml` |
| `pathvectord sidecar export config.toml <backup-file>` | Backs up the dynamic peers and stored policy |
| `pathvectord sidecar restore config.toml <backup-file>` | Restores such a backup |
| `kill -TERM <pid>` | Coordinated shutdown (SIGINT is the same); what peers are told depends on `shutdown_mode` |

The repository's `config.toml` is the local interop configuration (BGP on
1180, gRPC on 50052, one GoBGP peer at `127.0.0.2`); `just dev` runs it.

## Health and metrics

Both are off unless configured, and bind loopback by default.

| Command | What it shows |
|---|---|
| `curl -s http://127.0.0.1:9180/readyz` | 200 once startup is complete and the daemon is serving; 503 with the reasons otherwise (`health_port = 9180`) |
| `curl -s http://127.0.0.1:9180/livez` | 200 until the daemon loses something it cannot run without |
| `curl -s http://127.0.0.1:9179/metrics \| grep pathvectord` | Prometheus metrics (`metrics_port = 9179`). The metrics reference and useful PromQL are in crates/pathvectord/README.md, Observability |

## pathvector (CLI)

Global options go before or after the subcommand: `--address <URL>` (env
`PATHVECTOR_ADDRESS`, default `http://127.0.0.1:50051`), and for a daemon with
mutual TLS `--tls-ca`, `--tls-cert`, `--tls-key` (env `PATHVECTOR_TLS_CA`,
`PATHVECTOR_TLS_CERT`, `PATHVECTOR_TLS_KEY`) with an `https://` address, plus
`--tls-server-name` when the certificate's name differs from the host.
From a checkout, prefix each command with `cargo run -q -p pathvector --`.

| Command | What it does |
|---|---|
| `pathvector peer list` | Every configured peer and its session state |
| `pathvector peer get 192.0.2.1` | One peer in detail |
| `pathvector peer add 192.0.2.1 --remote-as 64500` | Adds a peer at runtime. Options: `--port`, `--import-default accept\|reject`, `--export-default accept\|reject` (RFC 8212 defaults: reject for eBGP, accept for iBGP), `--md5-password`, `--originated-next-hop-v4 rewrite\|preserve`, `--originated-next-hop-v6 rewrite\|preserve` |
| `pathvector peer remove 192.0.2.1` | Removes it; its routes are withdrawn first |
| `pathvector route list` | Best routes in the Loc-RIB; `--peer <ADDRESS>` for one peer's winners |
| `pathvector route best 198.51.100.0/24` | Best route for a prefix |
| `pathvector route candidates 198.51.100.0/24` | Every candidate for a prefix |
| `pathvector route originate 198.51.100.1/32 --next-hop 192.0.2.254 --community 64496:666` | Originates a route. Also `--origin igp\|egp\|incomplete`, `--local-pref`, `--med`, `--exact-next-hop` (fail unless every eligible peer is sent exactly `--next-hop`). For IPv6, `--next-hop ::` means the daemon's `local_ipv6` |
| `pathvector route withdraw 198.51.100.1/32` | Withdraws an originated route (no-op if absent) |
| `pathvector route list-originated` | Every originated route |
| `pathvector policy set-import 192.0.2.1 reject` | Replaces a peer's import default (soft reconfiguration); saved, and overrides the config file across restarts |
| `pathvector policy set-export 192.0.2.1 accept` | The same for export |
| `pathvector policy list` | Saved policy changes |
| `pathvector policy clear 192.0.2.1 import` | Deletes a saved change (`import` or `export`) |
| `pathvector watch routes` | Streams the current best routes, `END_INITIAL`, then live changes |
| `pathvector watch peers` | The same for peer state |
| `pathvector rpki status` | RTR session and ROA cache statistics |
| `pathvector rpki validate 198.51.100.0/24 64500` | Validates a prefix and origin AS against the ROA cache |
| `pathvector dashboard` | Live TUI of peers and routes (`q` quits) |

## gRPC directly (`grpcurl`)

Reflection is off by default, so give `grpcurl` the schema, from the
repository root:

```sh
pvgrpc() { grpcurl -plaintext -import-path proto -proto pathvector/v1/management.proto "$@"; }
pvgrpc 127.0.0.1:50051 list
pvgrpc 127.0.0.1:50051 pathvector.v1.PeerService/ListPeers
pvgrpc -d '{"prefix": "198.51.100.0/24"}' 127.0.0.1:50051 pathvector.v1.RibService/GetBestRoute
```

More examples, and the mutual-TLS flags, are under "gRPC management API" in
crates/pathvectord/README.md. The schema is `proto/pathvector/v1/management.proto`.

## Container image

```sh
docker pull ghcr.io/dbrucknr/pathvector:latest
```

Published on every push to `main` and on `v*.*.*` tags; a Compose example with
GoBGP is in [Topologies](../topologies/index.md#pathvectord-and-gobgp-in-docker-compose).
Releases: [RELEASING.md](https://github.com/dbrucknr/pathvector/blob/main/RELEASING.md).
