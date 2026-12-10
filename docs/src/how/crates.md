# Crate map

One line per crate. Each name links to its README; crates with an `RFC.md`
keep their clause-by-clause compliance table there. The dependency graph and
the data flow through them are in
[ARCHITECTURE.md](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md),
and "which crate do I edit to add X" is the table at the top of
[CONTRIBUTING.md](https://github.com/dbrucknr/ironbgp/blob/main/CONTRIBUTING.md#which-crate-do-i-edit).

## Libraries

| Crate | What it is | RFC table |
|---|---|---|
| [`ironbgp-types`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-types/README.md) | AS numbers, AS paths, communities, NLRI and path attributes; raw and validated forms | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-types/RFC.md) |
| [`ironbgp-credentials`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-credentials/README.md) | Validated, redacting secret types (the TCP MD5 password) shared by daemon and client | — |
| [`ironbgp-policy`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-policy/README.md) | Route policy engine: conditions, actions, first-match term evaluation | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-policy/RFC.md) |
| [`ironbgp-rib`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/README.md) | Adj-RIB-In, Loc-RIB, Adj-RIB-Out and best-path selection | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/RFC.md) |
| [`ironbgp-session`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/README.md) | BGP FSM, TCP transport and listener, message codec | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/RFC.md) |
| [`ironbgp-sys`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-sys/README.md) | The only crate with `unsafe`: Linux FIB over rtnetlink, `TCP_MD5SIG` | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-sys/RFC.md) |
| [`ironbgp-rpki`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rpki/README.md) | RTR client (RFC 8210 / 6810) and ROA validity cache | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rpki/RFC.md) |
| [`ironbgp-bmp`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-bmp/README.md) | BMP monitoring station (RFC 7854) | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-bmp/RFC.md) |
| [`ironbgp-client`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-client/README.md) | Typed async Rust client for the gRPC management API (`DaemonClient`) | — |

## Binaries

| Crate | What it is | RFC table |
|---|---|---|
| [`ironbgpd`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md) | The daemon: TOML config, gRPC management API, FIB, health, metrics, persistence | [RFC.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/RFC.md) |
| [`ironbgp`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/README.md) | The CLI (`peer`, `route`, `policy`, `watch`, `rpki`, `dashboard`) | — |

## Test and measurement

| Crate | What it is |
|---|---|
| `ironbgp-e2e` | Docker end-to-end suite against GoBGP, BIRD and FRR containers and purpose-built mock peers; documented in [TESTING.md](https://github.com/dbrucknr/ironbgp/blob/main/TESTING.md#end-to-end-tests) |
| `ironbgp-fuzz` | `cargo fuzz` targets for the decode paths; a separate workspace, not a member |
| [`ironbgp-stress`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/README.md) | `capacity` (origination against BIRD receivers) and the older `stress` harness; recorded results in `results/` |
| [`ironbgp-mrt`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-mrt/README.md) | Replays an MRT RIB dump into a running daemon (`just mrt`) |
| [`ironbgp-loadtest`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md) | `loadtest`, `equivalence`, `headtohead` and `soak` |

## Outside the crates

| Path | What it is |
|---|---|
| `proto/pathvector/v1/management.proto` | The gRPC management API schema |
| `scripts/` | `check-test-bins.sh`, `collect-changelog.sh`, `exchange.sh`, `check-docs.py` |
| `changelog.d/` | One changelog fragment per pull request |
| `plans/` | Older design plans; [plans/README.md](https://github.com/dbrucknr/ironbgp/blob/main/plans/README.md) |
| `docs/` | This book |
