<p align="center">
  <img src="ironbgp.png" alt="ironbgp logo" width="500">
</p>

---

[![CI](https://github.com/dbrucknr/ironbgp/actions/workflows/ci.yml/badge.svg)](https://github.com/dbrucknr/ironbgp/actions/workflows/ci.yml)
[![Publish](https://github.com/dbrucknr/ironbgp/actions/workflows/publish.yml/badge.svg)](https://github.com/dbrucknr/ironbgp/actions/workflows/publish.yml)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![coverage: daemon and libraries](https://codecov.io/gh/dbrucknr/ironbgp/graph/badge.svg?component=product)](https://app.codecov.io/gh/dbrucknr/ironbgp/components)

ironbgp is a BGP daemon in Rust for injecting and withdrawing routes at scale,
for example to blackhole the targets of a DDoS attack. A controller drives it
through a gRPC API, and operators through the `ironbgp` CLI. It is under active
development and a first pilot is pending; see
[PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before deploying it.

**Documentation: the [ironbgp handbook](https://dbrucknr.github.io/ironbgp/)** ([source](docs/src/index.md)):
what ironbgp does (no networking background assumed), BGP for operators, how it
works, and the reference: commands, the gRPC API, RFC compliance and measured
performance. **Deploying it?** Start with the [operator's guide](https://dbrucknr.github.io/ironbgp/operator-guide.html)
([source](docs/src/operator-guide.md)), from an empty host to a monitored daemon.

## Why ironbgp

- **Checked against the RFC text, clause by clause.** [RFC_AUDIT.md](RFC_AUDIT.md) logs each pass and what it found; [RFC_REQUIREMENTS.md](RFC_REQUIREMENTS.md) gives the status of every RFC, including the gaps.
- **Fuzzed, with oracles written from the RFCs**, on every decoder that reads bytes from another system, plus [Kani](https://model-checking.github.io/kani/) proofs for small closed input spaces ([TESTING.md](TESTING.md#fuzz-testing)).
- **Mutation-tested**: [cargo-mutants](docs/src/commands/fuzz-coverage.md#mutation-checks) shows which code changes no test catches ([#617](https://github.com/dbrucknr/ironbgp/issues/617)), and every new check comes with a [negative control](AGENTS.md#tests-that-come-with-a-change), a deliberate break its test must catch.
- **Interoperability-tested** in Docker against GoBGP, BIRD and FRR, plus purpose-built mock peers (a fault injector, a collision peer, a Graceful Restart peer and others) ([TESTING.md](TESTING.md#end-to-end-tests)).
- **Measured, with the method published**: on one machine over loopback, 3,000,000 IPv4 routes were originated through the API and sent as a full table to one BIRD 3.4.1 receiver, End-of-RIB included, in a median of 6.06 s (3 runs, i9-13900K, release build, 2026-12-22; [method](tools/ironbgp-stress/results/2026-12-22-remeasure.md#method)). That is a bulk load, not a sustained change rate; [Performance](https://dbrucknr.github.io/ironbgp/performance/index.html) lists what has not been measured.

## Features

**Supported:**

- **Announcing routes:** IPv4 and IPv6 unicast, singly or in batches, through a gRPC API with
  mutual TLS. Urgent changes go ahead of any load, and each router can have a limit on how fast it
  is sent routes.
- **Surviving restarts:** Graceful Restart at both ends of a session, also across a crash, with
  the controller's replay.
- **Knowing what is wrong:** health endpoints, Prometheus metrics, and warnings for a router that is
  down, keeps reconnecting or has stopped taking updates. Sessions and the Loc-RIB can be reported
  over BMP.
- **BGP itself:** best-path selection, route reflection, confederations, BGP Roles (RFC 9234), RPKI
  origin validation over RTR, BLACKHOLE (RFC 7999) with kernel null routes for authorized
  prefixes, TCP MD5 and GTSM, and optional route installation in the Linux kernel.

**Not supported:** ADD-PATH, ECMP, FlowSpec, L3VPN, EVPN and labelled unicast; route flap
damping; route-server mode; BGPsec; Enhanced Route Refresh; reporting over BMP what each peer was sent; prefix lists or
route maps in the configuration file. Detail:
[What is and is not supported](docs/src/operator-guide.md#what-is-and-is-not-supported) and
[RFC compliance](https://dbrucknr.github.io/ironbgp/gen/rfc/index.html).

**What happens when** a router stops reading, ironbgpd crashes, or thousands of blocks arrive during
a full load? [What happens when…](docs/src/overview/what-happens-when.md) answers that, with the
evidence, what has not been shown yet, and labs to try it yourself.

## Quick start

**Prerequisites:** Rust ≥ 1.88 and `protoc` ≥ 3 (`brew install protobuf` / `apt install protobuf-compiler`).

**See it working, with Docker and [`just`](https://github.com/casey/just).** This builds ironbgpd and GoBGP images
([`docker-compose.yml`](tools/ironbgp-e2e/docker-compose.yml)) and peers them; the first build takes a few minutes.

```bash
just e2e-up      # build the images, start GoBGP (AS 65001) and ironbgpd (AS 65002)
cargo run -q -p ironbgp -- --address http://127.0.0.1:51200 peer list
cargo run -q -p ironbgp -- --address http://127.0.0.1:51200 route originate 198.51.100.1/32 --next-hop 192.0.2.254 --community 64496:666
cargo run -q -p ironbgp -- --address http://127.0.0.1:51200 route list
just e2e-down    # stop and remove
```

**Against a real router**, a minimal eBGP configuration:

```toml
# config.toml — minimal eBGP peer config
[daemon]
local_as = 65002
bgp_id   = "10.0.0.2"   # must be a non-loopback address on this machine
# bgp_port = 1179       # on Linux without CAP_NET_BIND_SERVICE: the daemon
#                       # does not start if it cannot listen (default 179)

[[peers]]
address        = "10.0.0.1"
remote_as      = 65001
import_default = "accept"   # opt in: accept routes from this peer
export_default = "accept"   # opt in: advertise our routes to this peer
```

```bash
# Build and run the daemon
cargo build --release -p ironbgpd
./target/release/ironbgpd config.toml

# In another terminal — inspect peers and routes
cargo run -p ironbgp -- peer list
cargo run -p ironbgp -- route list
cargo run -p ironbgp -- dashboard        # live ratatui TUI
```

> **⚠️ Security:** the gRPC management API listens on `127.0.0.1` only, without
> authentication: any local process that can connect can add/remove peers and
> originate/withdraw routes. To reach it from another host, configure mutual TLS
> as described in
> [Securing the management API](crates/ironbgpd/README.md#securing-the-management-api).
> See [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before any real deployment.

More: [Starting the daemon](https://dbrucknr.github.io/ironbgp/dev/daemon.html), [the configuration reference](crates/ironbgpd/README.md#configuration),
and [ironbgpd with other routers](https://dbrucknr.github.io/ironbgp/topologies/index.html), including a Docker Compose example with the published image.

**As libraries.** The crates are usable from Rust (none is on crates.io yet): [`ironbgp-client`](crates/ironbgp-client/README.md)
drives the daemon's API, and [`ironbgp-bmp`](crates/ironbgp-bmp/examples/bmp_station.rs) and [`ironbgp-rpki`](crates/ironbgp-rpki/examples/validate_prefix.rs)
have runnable examples. There is no worked example yet of embedding a BGP speaker ([`ironbgp-session`](crates/ironbgp-session/README.md)).

---

## Where to read next

| I want to… | Read |
|---|---|
| Understand what ironbgp does, from scratch | [Start here](https://dbrucknr.github.io/ironbgp/start/index.html) |
| See what it is for and the status of each crate | [What ironbgp is for](https://dbrucknr.github.io/ironbgp/overview/features.html) |
| Learn the BGP it implements | [BGP for ironbgp operators](https://dbrucknr.github.io/ironbgp/bgp/index.html) |
| Find a command | [Command cheat sheet](https://dbrucknr.github.io/ironbgp/commands/index.html) |
| Call the management API | [Management API](https://dbrucknr.github.io/ironbgp/dev/api.html), [reference](https://dbrucknr.github.io/ironbgp/gen/api.html) |
| Check RFC compliance | [RFC compliance](https://dbrucknr.github.io/ironbgp/gen/rfc/index.html), [RFC_REQUIREMENTS.md](RFC_REQUIREMENTS.md) |
| See measured performance and comparisons | [Performance and comparisons](https://dbrucknr.github.io/ironbgp/performance/index.html) |
| Deploy it | [Operator's guide](https://dbrucknr.github.io/ironbgp/operator-guide.html), [Deploying ironbgp](https://dbrucknr.github.io/ironbgp/deploy/index.html), [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md), [PILOT_RUNBOOK.md](PILOT_RUNBOOK.md) |
| Understand the design | [ARCHITECTURE.md](ARCHITECTURE.md), [DECISIONS.md](DECISIONS.md) |
| Contribute | [CONTRIBUTING.md](CONTRIBUTING.md), [TESTING.md](TESTING.md), [ENGINEERING_PRINCIPLES.md](ENGINEERING_PRINCIPLES.md) |

## How this project is built

This project is also how I am learning to build software with AI coding agents.
Much of the code, tests and documentation was written by agents (Claude Code,
with Codex reviewing pull requests), under my direction and review. The heavy
testing discipline (the clause-by-clause RFC audit, test expectations derived
independently from the RFCs, mutation testing, and negative controls that
break the code to prove a test can fail) exists partly for that reason: it is
how I check work I did not type myself.

## License

MIT — see [LICENSE](LICENSE).
