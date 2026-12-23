# What ironbgp is for

> **You'll need to know:** [Start here](../start/index.md); the
> [glossary](../glossary.md) for [BGP](../glossary.md#bgp),
> [BMP](../glossary.md#bmp) and [RPKI](../glossary.md#rpki).

**In short.** ironbgp is a BGP implementation in Rust, under active
development. You can run it as a daemon (`ironbgpd`) or link its crates into
your own program. The first deployment it is being prepared for is
route origination: a controller asks it to announce routes to a router. It is
not yet production-ready; [PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md)
says what has and has not been shown.

## Ways to use it

| Use | What you run | Read |
|---|---|---|
| **Route origination**: a controller adds and removes routes, ironbgpd announces them | `ironbgpd` and its gRPC API | [Start here](../start/index.md), [Management API](../dev/api.md), [Pilot](../deploy/pilot.md) |
| **BGP daemon** on a Linux server: peer with routers, choose best paths, install them in the kernel | `ironbgpd` | [Deploying ironbgp](../deploy/index.md) |
| **Embedded BGP speaker**, for example a load balancer announcing service addresses | `ironbgp-session` and `ironbgp-types` as libraries | [ironbgp-session](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/README.md) |
| **BGP monitoring**: receive a router's BMP stream without taking part in routing | `ironbgp-bmp` as a library | [BMP](../dev/bmp.md) |
| **Policy testing**: unit-test route policies before deploying them | `ironbgp-policy` as a library | [ironbgp-policy](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-policy/README.md) |

## Status

None of the crates is on crates.io yet. The status words are the project's own
labels for each crate's maturity; the protocol coverage of each is its
[RFC compliance table](../gen/rfc/index.md).

| Crate | Status | What it covers |
|---|---|---|
| `ironbgp-types` | Stable | AS numbers, AS paths, communities, NLRI and every path attribute |
| `ironbgp-policy` | Stable | Conditions on prefix, communities, large communities, AS path, LOCAL_PREF, MED, ORIGIN, RPKI validity and OTC; actions that set or change them, and accept, reject or next |
| `ironbgp-rib` | Stable | The three RIBs, best-path selection ([its steps](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/README.md)), longest-prefix-match queries |
| `ironbgp-session` | Stable | The BGP FSM, all five message types, 4-octet AS numbers, capabilities |
| `ironbgp-client` | Stable | Typed async Rust client for every gRPC service |
| `ironbgpd` | Active | The daemon: sessions, RIB, policy, kernel routes, management API, dynamic peers, health and metrics |
| `ironbgp` | Active | The CLI: `peer`, `route`, `policy`, `watch`, `rpki`, and a live TUI `dashboard` |
| `ironbgp-bmp` | Active | BMP station: all seven message types; per-peer Adj-RIB-In, Adj-RIB-Out and Loc-RIB views |
| `ironbgp-rpki`, `ironbgp-sys`, `ironbgp-credentials` | — | RTR client and ROA cache; Linux kernel routes and TCP MD5; secret types. See the [crate map](../how/crates.md) |

Interoperability is tested in containers against GoBGP, BIRD and FRR
([End-to-end tests](../commands/e2e.md)), and for BMP by replaying a GoBGP
capture. It has not yet been tested against the target router software
([#287](https://github.com/dbrucknr/ironbgp/issues/287)).

### Compared with other BGP daemons

Two harnesses put ironbgpd beside BIRD, FRR and GoBGP. Both reports are on
[one page](../gen/results/headtohead.md), with versions, method and caveats.

- **Behaviour.** The same scripted events go to each daemon, and what it sends
  on is compared with what the RFCs require, not with the other daemons.
  On 2026-12-23 (ironbgpd `f21f055`, 53 scenarios) ironbgpd matched 48,
  differed in 3 and could not run 2, which need export policy terms it does not
  have. BIRD 3.4.1 and FRR 10.7.1 matched all 53, and GoBGP 4.12.0 matched 46.
  FRR and GoBGP needed settings to follow RFC 4271's tie-breakers.
  ironbgpd's three differences have one cause: it prefers the older of two equal
  external routes ([#73](https://github.com/dbrucknr/ironbgp/issues/73),
  [best path](../bgp/best-path.md)). Graceful Restart and iBGP are not covered.
- **Speed.** Time, CPU and memory to take in full tables from 1, 4 and 8 peers:
  [Performance](../performance/index.md#inbound-against-bird-frr-and-gobgp).

## Foundations

ironbgp builds on two separately published crates, which have
no dependency on ironbgp:

- [`ipnetx`](https://crates.io/crates/ipnetx): set algebra on IP address
  space (union, intersection, difference).
- [`routemap`](https://crates.io/crates/routemap): an in-memory
  longest-prefix-match table.
