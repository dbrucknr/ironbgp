# Production readiness

Can `ironbgpd` be deployed, and what still blocks it? This page holds the
answer and the open gates. The work itself is in the linked issues.

> **⚠️ Known security exposure — read before deploying.** The gRPC management
> API listens on `127.0.0.1` by default, in plaintext and without
> authentication: any local process that can connect controls routing. Any other
> address needs mutual TLS, or an explicit `allow_insecure = true`; do not use
> that on a reachable network. `/metrics` has no authentication: keep it on
> loopback or behind a firewall. See
> [Securing the management API](crates/ironbgpd/README.md#securing-the-management-api).

## Current assessment

`ironbgpd` is a **pilot candidate** for route origination: a candidate for a
controlled, single-peer pilot with a fallback speaker, **not yet qualified to
start one**. It is not ready to be the only BGP speaker on a full-table internet
edge.

| Deployment | Position | Needed first |
|---|---|---|
| Lab or development | Suitable | Normal CI and configuration review |
| Route origination (DDoS blackholing) with a fallback speaker | Pilot candidate: qualification pending | Everything under the table; isolated management plane, max-prefix limits, monitoring, a tested rollback ([pilot page](docs/src/deploy/pilot.md)) |
| Internal BGP with bounded route counts | Candidate | A soak and a failure drill of that deployment |
| Full-table edge with a fallback | Not pilot-ready by default | Every blocking gate, and validation at its scale |
| Sole speaker on a critical edge | Not ready | Every gate, operational history, independent interoperability evidence |

This is not a warranty: validate your own peers, policy, kernel, route count and
failure model. More than one peer needs qualification of its own.

**Before a first pilot starts:**

- fill in the [pilot page's template](docs/src/deploy/pilot.md#describe-the-deployment).
  The project sets no parameters for your deployment: its capacity, pass/fail
  limits and longest acceptable restoration time come from there;
- finish the three items that stand open:
  [#286](https://github.com/dbrucknr/ironbgp/issues/286) (capacity envelope and
  24-hour soak), [#287](https://github.com/dbrucknr/ironbgp/issues/287) (the
  critical scenarios on the target router's software) and
  [#288](https://github.com/dbrucknr/ironbgp/issues/288) (a rehearsed rollback).
  [#275](https://github.com/dbrucknr/ironbgp/issues/275) tracks them.

## Blocking gates

Close these, or have an operator accept them in writing, before a
high-consequence deployment.

### PR-1: Bound control-plane stalls under production load

**Open:** [#666](https://github.com/dbrucknr/ironbgp/issues/666),
[#286](https://github.com/dbrucknr/ironbgp/issues/286). One event loop and one
state lock serve every peer. Sending a table, and changes made during it, are
paced and measured, under the conditions in the reports. Work on a whole
*received* table is not: with 3M received routes, single holds of 5 to 9 s were
measured. In the origination profile the peers send nothing, and the same work
is within budget. Not covered:

- **when the router enforces a block.** The virtual router tested put routes in
  its FIB only after the whole table, so a block made during a full send waits
  for it. Hardware and other releases are untested (#287);
- a peer that takes in less than about 1 MB/s, or more than one peer, for the
  500 ms target of a change made during a load;
- teardown, Graceful Restart, route refresh, RPKI replacement and export
  re-evaluation with more than one full-table peer;
- a stalled journald, and the cost of the log queue under load.

Closes when a supported envelope (peers, IPv4 and IPv6 routes, update rate,
policy complexity, memory, convergence time) is published, and a control peer
keeps its hold timer at that scale, beside at least two full-table peers,
through convergence and each kind of work in the third point.
Measurements: [performance](docs/src/performance/index.md).

### PR-2: Secure the management plane

**Implemented** ([#232](https://github.com/dbrucknr/ironbgp/issues/232), ADR-096).
Limits a deployment must plan around:

- certificates and client lists are read only at startup, so rotating or
  revoking one takes a restart; there is no CRL or OCSP check, a renewed client
  certificate does not retire the old one, and nothing warns before the daemon's
  certificate expires;
- loopback plaintext trusts every local process;
- permitted changes are not logged by client identity (refusals are);
- clients that hold every connection can keep a reconnecting controller out, and
  the rate of TLS handshakes is not limited: use a firewall;
- descriptors are reserved for BGP only if the process's limit covers the
  configuration. The daemon warns at startup if it does not, and starts.

A change to the default exposure must update the warning above and the one in
[README.md](README.md) in the same pull request.

### PR-3: Implement coordinated startup and graceful shutdown

**Implemented** ([#233](https://github.com/dbrucknr/ironbgp/issues/233), ADR-075).

- **Open for a deployment:** measure how long the target router takes to end its
  side after a Cease at full table, and set `shutdown_deadline` and the unit's
  `TimeoutStopSec` above it. Until then a `withdraw` stop may exit 3 and leave
  routes stale for the restart time.
- A lost required task ends the process with status 1. Its sessions are closed first as
  for a restart, within 2 s, unless the lost task may have left the state half-changed
  or is the FIB writer (ADR-120). Tested in-process and over loopback TCP, not against
  another implementation.
- What a stop, a SIGKILL and the next start do to the kernel routes is tested with
  the real binary on a real kernel (`tools/ironbgp-e2e/tests/shutdown_fib.rs`). A
  removal the kernel refuses, or a journal that cannot be written, during a stop is
  tested only in-process.

### PR-4: Add one authoritative startup configuration validation boundary

**Implemented** ([#234](https://github.com/dbrucknr/ironbgp/issues/234), ADR-015):
`ironbgpd check <config>` and every start run the same validator. It covers the
file and the sidecar, not the host (kernel support, bind privileges). A peer
named in both is a warning, and the file wins.

### PR-5: Supervise required background tasks and expose meaningful readiness

**Open:** [#532](https://github.com/dbrucknr/ironbgp/issues/532) (a
peer without a maximum-prefix limit gets no warning, and whether the queue of
kernel route notifications can grow without bound is not measured). The
per-session event forwarders are not watched, by decision (ADR-032). Detection, readiness and recovery of a dead
session task are implemented; failures were injected in process only, never on a
deployed daemon. Plan around:

- health endpoints are off unless `health_port` is set. Without it the
  container's health check shows only that the gRPC port is listening;
- after an MD5 key change nothing listens for that address family until the
  listener is bound again. `/readyz` and the metrics report a failed bind until a
  retry succeeds: degraded, or not ready with no other listener;
- with `fib_required = true`, a refused null route is not retried, and a refused
  unicast route only when the resolving table changes, so `/readyz` can stay not
  ready until then or until the prefix is written again;
- a corrupt or newer sidecar, or a damaged FIB journal when routes are
  installed, stops the start.

### PR-6: Produce sustained-churn and soak evidence

**Open:** [#286](https://github.com/dbrucknr/ironbgp/issues/286) for route
origination ([`lab/soak`](lab/soak/README.md)),
[#236](https://github.com/dbrucknr/ironbgp/issues/236) for several peers
([`just soak`](tools/ironbgp-loadtest/README.md#churn-and-soak-harness-soak)).

No 24-hour run has passed yet. The several-peer runs that passed were up to 15
minutes, and did not all make today's checks, so none of them counts here. That
harness does not compare the RIB with the kernel
([#240](https://github.com/dbrucknr/ironbgp/issues/240)) or test task supervision.

Closes when an uninterrupted run of at least 24 hours passes on a dedicated
machine, with its workload, version, hardware and records kept; memory stays
bounded, and no task is lost, no healthy peer stalls, no session resets
unexpectedly and the RIB and kernel agree. A production release also needs a
longer soak.

### PR-12: Do not advertise what the host does not forward

**Open:** [#317](https://github.com/dbrucknr/ironbgp/issues/317). A selected route that the
kernel refused, or does not hold, is still advertised (RFC 4271 §9.1.3). It is
visible in metrics and in `/readyz` with `fib_required = true`, but nothing is
withdrawn from a peer. With `fib_install = false` this gate does not apply.

It covers a route writer that cannot be opened: with `fib_required = false` the
daemon runs on, installs nothing and advertises what it learns, reporting
`kernel_fib_unavailable`. `fib_required = true` stops the start instead. That
covers only this failure: a write that fails later still leaves the route
advertised, so it does not close this gate for a host that forwards.

One such case is deliberate: an originated route whose next hop is one of the
host's own addresses is advertised and not installed (RFC 4271 §5.1.3). A received
one is not selected.

Closes when the behaviour is decided for each case in #317, and a test at a peer
shows each.

### PR-13: Refuse originations past a configured limit, before any limit removes every route

**Implemented, off until configured**
([#621](https://github.com/dbrucknr/ironbgp/issues/621),
[ADR-093](DECISIONS.md#adr-093--originated-routes-are-limited-per-family-and-a-request-claims-its-places-before-it-is-applied)).
Set `max_originated_routes_v4` and `_v6` below the receiving router's
maximum-prefix limit. Measure the daemon's memory at that count with your own
peers and attributes, and check the router's behaviour at its own limit
([#287](https://github.com/dbrucknr/ironbgp/issues/287)). The cost of the check
under a large load is not measured.

## Required before a broad production recommendation

### PR-7: Define persistence and restart semantics for operator mutations

**Open.** The contract is implemented and in
[PERSISTENCE.md](crates/ironbgpd/PERSISTENCE.md): peers and policy survive a
restart; originated routes do not, and the controller replays them.

Before a pilot relies on the router keeping routes across a restart:

- set a Forwarding State option. By default the router flushes our routes when
  the session returns, and a small table can hide this in a test. For a crash,
  use `forwarding_state_after_crash = "replay"`, with a replay that ends inside
  `replay_timeout`. Shown at virtual routers only;
- confirm the target router's stale timer (RFC 8538 §4.1). It is the only bound
  on a block withdrawn during an outage if `CompleteReplay` never comes;
- if a start logs `planned_restart_record_stuck` with "NOT tainted", an operator
  must delete the record before the next start. Otherwise a restart can blackhole
  traffic for longer than the Restart Time (ADR-027, "Accepted limitation").

`AddPeer` answers once the peer is saved and added (#182, ADR-111); `RemovePeer`
still answers before its removal is saved. No power-loss test and no hardware
router yet.

### PR-8: Define compatibility, upgrade, and rollback contracts

**Open:** [#238](https://github.com/dbrucknr/ironbgp/issues/238).

**Done:** the [contract](crates/ironbgpd/PERSISTENCE.md#compatibility-between-versions)
(ADR-116) for the configuration, the sidecar, the FIB journal, the
planned-restart record, the restart marker, the API and kernel routes: one
release to the next and back, from the first release after v0.1.0. Committed
files of today's formats are read by tests, a file of a later version is
refused, and CI fails on a removed or changed API field. The
[runbook](docs/src/operator-guide.md#upgrades-and-rollback) covers a rolling
upgrade, a failed one and a rollback.

**Left:** no release is under the contract yet, so nothing has been tested
between two versions. Closes when the next release exists, an upgrade from it
and a rollback to it have been run with both binaries and a session up, and the
runbook has been rehearsed under load with
[#288](https://github.com/dbrucknr/ironbgp/issues/288).

### PR-9: Harden release artifacts and runtime packaging

**Open:** [#239](https://github.com/dbrucknr/ironbgp/issues/239). The publish
workflow makes checksums, signed provenance and SBOMs, scans what it publishes,
and builds from base images pinned by digest (ADR-115). v0.2.0-rc1 was
published by it and checked with the
[documented commands](docs/src/deploy/index.md#verifying-what-you-downloaded) on
2026-12-30. The gate still needs the owner's confirmation of ADR-115's scanning policy. The
image already runs as a non-root user (ADR-102), also with `no-new-privileges` as
long as the daemon is the container's own command. The e2e tests and the labs run
the daemon as that user too.

### PR-10: Reconcile observed and actual kernel forwarding state

**Open:** [#240](https://github.com/dbrucknr/ironbgp/issues/240). The kernel-route
metric counts what the daemon believes it wrote.

Closes when the kernel table is compared with the intended one periodically,
drift is visible and repaired or alerted on, and tests delete and replace
installed routes from outside.

### PR-11: Close remaining error-path ambiguity

**Open:** the evidence below. A peer that refuses the Capabilities parameter is
retried without it (RFC 5492 §3), unless that would drop something configured: with
Graceful Restart, for example, the session stays down
([ADR-107](DECISIONS.md)).

Closes when each decode failure a peer can cause has a tested outcome, with the
NOTIFICATION checked on the wire, and it is documented which failed negotiations
are retried.

### PR-14: Send BMP to the operator's collector

**Open:** [#335](https://github.com/dbrucknr/ironbgp/issues/335), designed in
[ADR-121](DECISIONS.md). Sessions and the Loc-RIB are reported; what each peer was sent is not yet. Owner decision, 2026-12-26: required before
production, not for lab work.

Closes when, on a release build:

- the operator's collector, or pmacct in its place, decodes every message type
  sent, and shows the routes that an independent peer received;
- a station that is slow, stopped or reconnecting does not delay a block to the
  peer, measured at the deployment's route count with every view it uses;
- the memory of a stopped station is measured at that count, and within the
  documented bound;
- a soak has run with a station connected.

## Accepted for the pilot: blocks can lapse while the session recovers

Owner decision, 2026-12-15, for the single-peer pilot. Reconnect delays are not
bounded to the router's retention window, so blocks can lapse until the session
is back and the table installed. The pilot is judged on the length and extent of
each lapse against the speaker it replaces, not on there being none. The longest
acceptable restoration time is _not yet set_. Conditions and failure modes: the
[pilot page](docs/src/deploy/pilot.md#accepted-for-the-pilot-recovery-gaps).

## Not implemented

Treat one of these as a blocking gate if your deployment needs it: ECMP ([#247](https://github.com/dbrucknr/ironbgp/issues/247)), dynamic
neighbors and peer groups, AS-path regular expressions, sending
Adj-RIB-Out and Adj-RIB-In over BMP (PR-14), full confederation
membership, route flap damping. Two-byte-only peers (RFC 6793) are implemented
but not tested against a real one.

## Production-candidate evidence checklist

A release proposed for production links evidence for each of these:

- exact commit, Rust version, build profile, target and artifact digest;
- clean unit, property, fuzz-smoke, doctest, lint, MSRV and e2e CI;
- interoperability results for every peer implementation and version it will meet;
- `ironbgpd check` output;
- the supported capacity envelope and the workload that proves it;
- management-plane exposure and authentication;
- max-prefix, import and export policy, RPKI and FIB settings;
- startup, shutdown, peer-loss, RPKI-loss, FIB-failure and rollback drills;
- alerts for peer state, update rate, policy rejection, FIB failure, event-loop
  latency, task health and resource saturation;
- known deviations the operator accepts, each with an owner and an expiry date.

### Interoperability evidence on record

Receiving FRR 10.7.1 and BIRD 3.4.1 stored originated next hops as ADR-018 says,
for IPv4 and IPv6 (2026-12-03,
[#280](https://github.com/dbrucknr/ironbgp/issues/280)). No hardware router has
been observed. This shows what was stored, not forwarding, discard, recovery or
behaviour under load, and closes no gate. This record, the dated measurements and the finished exit criteria
are in [this page as it was on 2026-12-23](https://github.com/dbrucknr/ironbgp/blob/f21f055de22fb3974c3391b1f38f68c67d5af4b9/PRODUCTION_READINESS.md).
New evidence is a [lab record](lab/README.md#keeping-records), attached to the release
it is about.

## Maintaining this document

- Current state only: a gate's status, what is left, and limits an operator must
  plan around. Measurements go in the performance reports, history in git.
- A gate closes only with both an implementation and production-shaped evidence.
- If a gate is mitigated instead, record the exact supported boundary here.
- Review it before every minor release.
