# Starting the daemon

> **You'll need to know:** [session](../glossary.md#session),
> [eBGP and iBGP](../glossary.md#ebgp-and-ibgp),
> [Adj-RIB-In, Loc-RIB, Adj-RIB-Out](../glossary.md#rib).

**In short.** Build `pathvectord` with Cargo, give it a TOML file naming your
AS, a BGP identifier and at least one peer, check the file with
`pathvectord check`, and run it. Talk to it with the `pathvector` CLI.

## Requirements

| | Needed for | Where it is stated |
|---|---|---|
| Rust 1.88 or later | building | `rust-version` in the workspace `Cargo.toml` |
| `protoc` 3 or later (`apt install protobuf-compiler`, `brew install protobuf`) | building the gRPC API from `proto/` | — |
| Linux | installing routes in the kernel and TCP MD5; sessions, RIB, policy and the API also run on macOS | [Deploying: requirements](../deploy/index.md#requirements) |
| `CAP_NET_BIND_SERVICE` (or root) | listening on BGP's port 179; without it set `bgp_port` to 1024 or above | [Deploying: requirements](../deploy/index.md#requirements) |
| `CAP_NET_ADMIN` (or root) | writing kernel routes; not needed with `fib_install = false` | [Deploying: requirements](../deploy/index.md#requirements) |
| Docker | the end-to-end tests and the comparison harnesses only | [Topologies](../topologies/index.md) |

## A first configuration

The smallest useful file: one eBGP peer, with import and export opened
explicitly (for eBGP both default to reject, RFC 8212):

```toml
[daemon]
local_as = 65002
bgp_id   = "10.0.0.2"   # a non-loopback value: some peers refuse a loopback identifier
# bgp_port = 1179       # without CAP_NET_BIND_SERVICE; the default is 179

[[peers]]
address        = "10.0.0.1"
remote_as      = 65001
import_default = "accept"   # opt in: accept routes from this peer
export_default = "accept"   # opt in: advertise our routes to this peer
```

`pathvectord check config.toml` reports `ok (1 peer, 0 warnings)` for this
file. Every field is described in the
[configuration reference](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md#configuration);
[Deploying: configuration](../deploy/configuration.md) says which ones to decide
before a real deployment.

## Build, check, run

```bash
cargo build --release -p pathvectord
./target/release/pathvectord check config.toml
RUST_LOG=info ./target/release/pathvectord config.toml
```

In another terminal:

```bash
cargo run -q -p pathvector -- peer list
cargo run -q -p pathvector -- route list
cargo run -q -p pathvector -- dashboard        # live TUI; q quits
```

> **Security:** the gRPC management API listens on `127.0.0.1` only, without
> authentication: any local process that can connect can add and remove peers
> and originate and withdraw routes. To reach it from another host, configure
> mutual TLS as described in
> [Securing the management API](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md#securing-the-management-api).

Without a router to peer with, `just dev` runs the repository's own
`config.toml` against a local GoBGP (see
[Topologies](../topologies/index.md#local-interop-without-docker)), and the
e2e suite starts real peers in containers.

## Next

- Every command for the daemon and CLI: [Running the daemon and CLI](../commands/daemon-cli.md).
- Driving it programmatically: [Management API](api.md).
- What survives a restart: [crates/pathvectord/PERSISTENCE.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md).
