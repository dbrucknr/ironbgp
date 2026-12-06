# Crate map

One line per crate. Each name links to its README; crates with an `RFC.md`
keep their clause-by-clause compliance table there. The dependency graph and
the data flow through them are in
[ARCHITECTURE.md](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md),
and "which crate do I edit to add X" is the table at the top of
[CONTRIBUTING.md](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md#which-crate-do-i-edit).

## Libraries

| Crate | What it is | RFC table |
|---|---|---|
| [`pathvector-types`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-types/README.md) | AS numbers, AS paths, communities, NLRI and path attributes; raw and validated forms | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-types/RFC.md) |
| [`pathvector-credentials`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-credentials/README.md) | Validated, redacting secret types (the TCP MD5 password) shared by daemon and client | — |
| [`pathvector-policy`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-policy/README.md) | Route policy engine: conditions, actions, first-match term evaluation | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-policy/RFC.md) |
| [`pathvector-rib`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/README.md) | Adj-RIB-In, Loc-RIB, Adj-RIB-Out and best-path selection | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/RFC.md) |
| [`pathvector-session`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/README.md) | BGP FSM, TCP transport and listener, message codec | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/RFC.md) |
| [`pathvector-sys`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-sys/README.md) | The only crate with `unsafe`: Linux FIB over rtnetlink, `TCP_MD5SIG` | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-sys/RFC.md) |
| [`pathvector-rpki`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rpki/README.md) | RTR client (RFC 8210 / 6810) and ROA validity cache | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rpki/RFC.md) |
| [`pathvector-bmp`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-bmp/README.md) | BMP monitoring station (RFC 7854) | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-bmp/RFC.md) |
| [`pathvector-client`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-client/README.md) | Typed async Rust client for the gRPC management API (`DaemonClient`) | — |

## Binaries

| Crate | What it is | RFC table |
|---|---|---|
| [`pathvectord`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md) | The daemon: TOML config, gRPC management API, FIB, health, metrics, persistence | [RFC.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/RFC.md) |
| [`pathvector`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector/README.md) | The CLI (`peer`, `route`, `policy`, `watch`, `rpki`, `dashboard`) | — |

## Test and measurement

| Crate | What it is |
|---|---|
| `pathvector-e2e` | Docker end-to-end suite against GoBGP, BIRD and FRR containers and purpose-built mock peers; documented in [TESTING.md](https://github.com/dbrucknr/pathvector/blob/main/TESTING.md#end-to-end-tests) |
| `pathvector-fuzz` | `cargo fuzz` targets for the decode paths; a separate workspace, not a member |
| [`pathvector-stress`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-stress/README.md) | `capacity` (origination against BIRD receivers) and the older `stress` harness; recorded results in `results/` |
| [`pathvector-mrt`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-mrt/README.md) | Replays an MRT RIB dump into a running daemon (`just mrt`) |
| [`pathvector-loadtest`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-loadtest/README.md) | `loadtest`, `equivalence`, `headtohead` and `soak` |

## Outside the crates

| Path | What it is |
|---|---|
| `proto/pathvector/v1/management.proto` | The gRPC management API schema |
| `scripts/` | `check-test-bins.sh`, `collect-changelog.sh`, `exchange.sh`, `check-docs.py` |
| `changelog.d/` | One changelog fragment per pull request |
| `plans/` | Older design plans; [plans/README.md](https://github.com/dbrucknr/pathvector/blob/main/plans/README.md) |
| `docs/` | This book |
