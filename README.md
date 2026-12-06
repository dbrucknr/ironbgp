<p align="center">
  <img src="pathvector.png" alt="Alt Text" width="500">
</p>

---

[![CI](https://github.com/dbrucknr/pathvector/actions/workflows/ci.yml/badge.svg)](https://github.com/dbrucknr/pathvector/actions/workflows/ci.yml)
[![Publish](https://github.com/dbrucknr/pathvector/actions/workflows/publish.yml/badge.svg)](https://github.com/dbrucknr/pathvector/actions/workflows/publish.yml)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![coverage: daemon and libraries](https://codecov.io/gh/dbrucknr/pathvector/graph/badge.svg?component=product)](https://app.codecov.io/gh/dbrucknr/pathvector/components)

A BGP implementation in Rust. Usable as a standalone daemon or embedded directly
into an application. It is under active development; see
[PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before deploying it.

**Documentation: the [pathvector handbook](https://dbrucknr.github.io/pathvector/)**: what pathvector does
(no networking background assumed), BGP for operators, how it works, developer
and deployment guides, and the reference: commands, the gRPC API, RFC
compliance and measured performance. Its source is [`docs/`](docs/src/index.md).

---

## Quick start

**Prerequisites:** Rust ≥ 1.88 and `protoc` ≥ 3 (`brew install protobuf` / `apt install protobuf-compiler`).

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
cargo build --release -p pathvectord
./target/release/pathvectord config.toml

# In another terminal — inspect peers and routes
cargo run -p pathvector -- peer list
cargo run -p pathvector -- route list
cargo run -p pathvector -- dashboard        # live ratatui TUI
```

> **⚠️ Security:** the gRPC management API listens on `127.0.0.1` only, without
> authentication: any local process that can connect can add/remove peers and
> originate/withdraw routes. To reach it from another host, configure mutual TLS
> as described in
> [Securing the management API](crates/pathvectord/README.md#securing-the-management-api).
> See [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before any real deployment.

More: [Starting the daemon](https://dbrucknr.github.io/pathvector/dev/daemon.html),
[the configuration reference](crates/pathvectord/README.md#configuration), and
[pathvectord with other routers](https://dbrucknr.github.io/pathvector/topologies/index.html), including a Docker
Compose example with GoBGP.

---

## Where to read next

| I want to… | Read |
|---|---|
| Understand what pathvector does, from scratch | [Start here](https://dbrucknr.github.io/pathvector/start/index.html) |
| See what it is for and the status of each crate | [What pathvector is for](https://dbrucknr.github.io/pathvector/overview/features.html) |
| Learn the BGP it implements | [BGP for pathvector operators](https://dbrucknr.github.io/pathvector/bgp/index.html) |
| Find a command | [Command cheat sheet](https://dbrucknr.github.io/pathvector/commands/index.html) |
| Call the management API | [Management API](https://dbrucknr.github.io/pathvector/dev/api.html), [reference](https://dbrucknr.github.io/pathvector/gen/api.html) |
| Check RFC compliance | [RFC compliance](https://dbrucknr.github.io/pathvector/gen/rfc/index.html), [RFC_REQUIREMENTS.md](RFC_REQUIREMENTS.md) |
| See measured performance and comparisons | [Performance and comparisons](https://dbrucknr.github.io/pathvector/performance/index.html) |
| Deploy it | [Deploying pathvector](https://dbrucknr.github.io/pathvector/deploy/index.html), [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md), [PILOT_RUNBOOK.md](PILOT_RUNBOOK.md) |
| Understand the design | [ARCHITECTURE.md](ARCHITECTURE.md), [DECISIONS.md](DECISIONS.md) |
| Contribute | [CONTRIBUTING.md](CONTRIBUTING.md), [TESTING.md](TESTING.md), [ENGINEERING_PRINCIPLES.md](ENGINEERING_PRINCIPLES.md) |

---

## License

MIT — see [LICENSE](LICENSE).
