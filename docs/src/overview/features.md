# What pathvector is for

> **You'll need to know:** [Start here](../start/index.md); the
> [glossary](../glossary.md) for [BGP](../glossary.md#bgp),
> [BMP](../glossary.md#bmp) and [RPKI](../glossary.md#rpki).

**In short.** pathvector is a BGP implementation in Rust, under active
development. You can run it as a daemon (`pathvectord`) or link its crates into
your own program. The first deployment it is being prepared for is
route origination: a controller asks it to announce routes to a router. It is
not yet production-ready; [PRODUCTION_READINESS.md](https://github.com/dbrucknr/pathvector/blob/main/PRODUCTION_READINESS.md)
says what has and has not been shown.

## Ways to use it

| Use | What you run | Read |
|---|---|---|
| **Route origination**: a controller adds and removes routes, pathvectord announces them | `pathvectord` and its gRPC API | [Start here](../start/index.md), [Management API](../dev/api.md), [ROUTE_ORIGINATION_PROFILE.md](https://github.com/dbrucknr/pathvector/blob/main/ROUTE_ORIGINATION_PROFILE.md) |
| **BGP daemon** on a Linux server: peer with routers, choose best paths, install them in the kernel | `pathvectord` | [Deploying pathvector](../deploy/index.md) |
| **Embedded BGP speaker**, for example a load balancer announcing service addresses | `pathvector-session` and `pathvector-types` as libraries | [pathvector-session](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/README.md) |
| **BGP monitoring**: receive a router's BMP stream without taking part in routing | `pathvector-bmp` as a library | [BMP](../dev/bmp.md) |
| **Policy testing**: unit-test route policies before deploying them | `pathvector-policy` as a library | [pathvector-policy](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-policy/README.md) |

## Status

None of the crates is on crates.io yet. The status words are the project's own
labels for each crate's maturity; the protocol coverage of each is its
[RFC compliance table](../gen/rfc/index.md).

| Crate | Status | What it covers |
|---|---|---|
| `pathvector-types` | Stable | AS numbers, AS paths, communities, NLRI and every path attribute |
| `pathvector-policy` | Stable | Conditions on prefix, communities, large communities, AS path, LOCAL_PREF, MED, ORIGIN, RPKI validity and OTC; actions that set or change them, and accept, reject or next |
| `pathvector-rib` | Stable | The three RIBs, best-path selection ([its steps](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/README.md)), longest-prefix-match queries |
| `pathvector-session` | Stable | The BGP FSM, all five message types, 4-octet AS numbers, capabilities |
| `pathvector-client` | Stable | Typed async Rust client for every gRPC service |
| `pathvectord` | Active | The daemon: sessions, RIB, policy, kernel routes, management API, dynamic peers, health and metrics |
| `pathvector` | Active | The CLI: `peer`, `route`, `policy`, `watch`, `rpki`, and a live TUI `dashboard` |
| `pathvector-bmp` | Active | BMP station: all seven message types; per-peer Adj-RIB-In, Adj-RIB-Out and Loc-RIB views |
| `pathvector-rpki`, `pathvector-sys`, `pathvector-credentials` | — | RTR client and ROA cache; Linux kernel routes and TCP MD5; secret types. See the [crate map](../how/crates.md) |

Interoperability is tested in containers against GoBGP, BIRD and FRR
([End-to-end tests](../commands/e2e.md)), and for BMP by replaying a GoBGP
capture. It has not yet been tested against the target router software
([#287](https://github.com/dbrucknr/pathvector/issues/287)).

## Foundations

pathvector builds on two separately published crates, which have
no dependency on pathvector:

- [`ipnetx`](https://crates.io/crates/ipnetx): set algebra on IP address
  space (union, intersection, difference).
- [`routemap`](https://crates.io/crates/routemap): an in-memory
  longest-prefix-match table.
