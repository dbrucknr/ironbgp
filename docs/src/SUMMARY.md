# Summary

[Welcome](index.md)

# Start here

- [What ironbgp does, in plain language](start/index.md)
- [What ironbgp is for](overview/features.md)
- [What happens when…](overview/what-happens-when.md)
- [Glossary](glossary.md)

# Run ironbgp

- [Operator's guide: from nothing to a running daemon](operator-guide.md)

# Learn ironbgp: a guided course

- [Learn ironbgp: a guided course](learn/index.md)
  - [1. BGP in one sitting](learn/01-bgp.md)
  - [2. The session](learn/02-session.md)
  - [3. A route's journey in](learn/03-inbound.md)
  - [4. Choosing the best path](learn/04-best-path.md)
  - [5. A route's journey out](learn/05-outbound.md)
  - [6. Originating routes through the API](learn/06-api-origination.md)
  - [7. Restart and persistence](learn/07-restart.md)
  - [8. Safety rails and limits](learn/08-limits.md)
  - [9. Watching it run](learn/09-observe.md)
  - [10. Capstone lab](learn/10-capstone.md)
- [Labs: ironbgp with a real router](learn/labs/index.md)
  - [Lab 1: Hello BGP](learn/labs/01-hello-bgp.md)
  - [Lab 2: Originate and withdraw](learn/labs/02-originate-withdraw.md)
  - [Lab 3: Restarts](learn/labs/03-restarts.md)
  - [Lab 4: Back-pressure](learn/labs/04-back-pressure.md)
  - [Lab 5: Policy and communities](learn/labs/05-policy-communities.md)
  - [Lab 6: Failure drills](learn/labs/06-failure-drills.md)
  - [Lab 7: Under attack](learn/labs/07-under-attack.md)

# BGP for ironbgp operators

- [BGP for ironbgp operators](bgp/index.md)
  - [Sessions and UPDATEs](bgp/sessions-and-updates.md)
  - [Choosing the best path](bgp/best-path.md)
  - [Graceful Restart and End-of-RIB](bgp/graceful-restart.md)
  - [Route reflection](bgp/route-reflection.md)
  - [RPKI and origin validation](bgp/rpki.md)
  - [Communities and BLACKHOLE](bgp/communities.md)

# How ironbgp works

- [How ironbgp works](how/index.md)
  - [A route's lifecycle](how/route-lifecycle.md)
  - [Crate map](how/crates.md)
  - [Receiving routes](how/inbound.md)
  - [The flow model: stages, bounds and backpressure](how/flow-model.md)
  - [Restart and persistence](how/restart.md)
  - [Supervision, health and shutdown](how/supervision.md)

# Developer guide

- [Starting the daemon](dev/daemon.md)
- [Topologies: ironbgp with other routers](topologies/index.md)
  - [Tutorial: BGP with ironbgp in containerlab](tutorials/containerlab/index.md)
- [Testing](dev/testing.md)
- [The management API](dev/api.md)
- [BMP: the monitoring station](dev/bmp.md)
- [Maintainer workflow](workflow.md)
- [Where things live](catch-up/where-things-live.md)

# Deploying ironbgp

- [Deploying ironbgp](deploy/index.md)
  - [Configuration](deploy/configuration.md)
  - [Set up Graceful Restart](deploy/graceful-restart.md)
  - [Limit how fast a peer is sent routes](deploy/send-rate-limit.md)
  - [Health and monitoring](deploy/health.md)
  - [Set up monitoring](deploy/monitoring.md)
  - [Logging](deploy/logging.md)
  - [Pilot](deploy/pilot.md)
  - [Troubleshooting](deploy/troubleshooting.md)

# Reference

- [Command cheat sheet](commands/index.md)
  - [Build and test](commands/build-test.md)
  - [Lint, format and rustdoc](commands/lint.md)
  - [Fuzzing, coverage and mutation checks](commands/fuzz-coverage.md)
  - [End-to-end tests (Docker)](commands/e2e.md)
  - [Benchmarks and harnesses](commands/benchmarks.md)
  - [Running the daemon and CLI](commands/daemon-cli.md)
  - [Justfile recipes](commands/just.md)
- [Management API reference](gen/api.md)
- [RFC compliance](gen/rfc/index.md)
  - [ironbgp-types](gen/rfc/ironbgp-types.md)
  - [ironbgp-policy](gen/rfc/ironbgp-policy.md)
  - [ironbgp-rib](gen/rfc/ironbgp-rib.md)
  - [ironbgp-session](gen/rfc/ironbgp-session.md)
  - [ironbgp-sys](gen/rfc/ironbgp-sys.md)
  - [ironbgp-rpki](gen/rfc/ironbgp-rpki.md)
  - [ironbgp-bmp](gen/rfc/ironbgp-bmp.md)
  - [ironbgpd](gen/rfc/ironbgpd.md)
  - [RFC audit log](gen/rfc/audit.md)
- [Performance and comparisons](performance/index.md)
  - [How we test ironbgp under load](performance/load-tests.md)
  - [Inbound: a real internet table](performance/inbound.md)
  - [Where the time goes: originating and sending 2.9M routes](performance/origination.md)
  - [Synthetic stress test and allocator](performance/stress.md)
  - [Capacity data](gen/capacity.md)
  - [Recorded results](gen/results/index.md)
    - [2026-12-22: re-measurement and comparison with other daemons](gen/results/2026-12-22-remeasure.md)
    - [2026-12-15: quiet-window measurements](gen/results/2026-12-15-quiet-window.md)
    - [2026-12-11: re-measurement on current main](gen/results/2026-12-11-remeasure.md)
    - [2026-12-04: IPv4 and IPv6, 1M and 3M](gen/results/2026-12-04-capacity-ipv4-ipv6.md)
    - [2026-12-03: paced table walk](gen/results/2026-12-03-outbound-walk.md)
    - [2026-12-03: interned originated attributes](gen/results/2026-12-03-intern-originated-attrs.md)
    - [2026-12-03: shared AS_PATH, pre-sized Adj-RIB-Out](gen/results/2026-12-03-adj-rib-out-aspath.md)
    - [2026-12-02: 3M origination against GoBGP](gen/results/2026-12-02-capacity-3m.md)
    - [Head-to-head: speed and behaviour against other daemons](gen/results/headtohead.md)

---

[About this book](about.md)
