# Engineering principles

ironbgp earns confidence through explicit contracts, predictable recovery,
and independently checked evidence. These principles guide implementation and
review; they do not certify a release or deployment. Deployment gates and their
evidence belong in [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md).

## Establish correctness independently

Read the governing RFC clause and its amendments before implementing protocol
behavior or choosing test expectations. Follow the detailed discipline in
[AGENTS.md](AGENTS.md), including duplicate handling and well-formed inputs
that violate protocol policy. Record intentional deviations explicitly.

Use GoBGP, BIRD, and FRR for interoperability and differential testing. A
disagreement requires investigation against the applicable specification;
agreement between implementations is supporting evidence, not proof.

## Keep the daemon independent of what drives it

ironbgp is a general BGP system. Its design comes from the RFCs, from sound
engineering, and from what a BGP operator can use. Programs that drive it
through the management API have business logic of their own: where their routes
come from, what a route means to them, which matters most, and when it should
end. None of that belongs in the daemon, its API, its client or their defaults.

- **A program that uses ironbgp may show that a problem matters. It never
  defines the solution.** Restate the need in BGP terms first. If it cannot be
  stated without that program's concepts, it belongs in that program.
- **Every feature must make sense to an operator who has never heard of the
  program that prompted it.** A caller may ask for something, such as that a
  change goes ahead of others. Why it asks is not the daemon's to know or guess.
- **No caller's priority outranks the protocol.** A feature never breaks an RFC
  requirement, and never delays one without bound: End-of-RIB, session timers,
  withdrawals and convergence hold under any load a caller can make, also one
  that never pauses. Prove it with a test in which the load does not stop.
- **Limits and defaults come from the protocol, the design or measurement of the
  daemon,** not from one user's workload. A provisional value says so.
- **Names, comments, errors and API text use BGP's words:** route, prefix,
  announcement, withdrawal. A use case may appear as an example in guides that
  are about it, and in deployment profiles, which are labelled as such.

A priority rule shows why. Sending every newly urgent change before older ones
is reasonable to a caller in a hurry. With changes that never pause it kept
End-of-RIB from a peer for good. It was found in review, before it was merged
([#816](https://github.com/dbrucknr/ironbgp/pull/816)).

## Give state changes a clear owner and contract

For each mutation, identify who validates it, commits it, persists it, propagates
it, and recovers from partial failure. Management requests, session events,
configuration changes, and policy or validation updates must preserve the same
relevant invariants. Prefer shared mutation and recovery paths where their
semantics agree.

Distinguish a request being accepted, applied in memory, durably stored, and
observed by a peer. Define what success acknowledges and how a caller can
reconcile after a timeout or disconnect. Cancellation must not leave durable
and live state permanently inconsistent.

Define configuration precedence and restart behavior, including whether runtime
additions and removals survive restart and when restored state may be advertised.
Test these contracts across feature boundaries.

## Make overload and failure converge predictably

Bound queues and expensive work. When a bound is reached, use an explicit
recovery policy that restores convergence; a connected session with a silently
incomplete routing table is a correctness failure. Exercise recovery from every
mutation entry point that can trigger overload.

Give background tasks an owner, observable failure, and shutdown behavior.
Distinguish process liveness, daemon readiness, and completion of a controller's
desired-state replay. Operators need to know which condition a health signal
actually establishes.

## Let work flow through bounded stages

The daemon is a chain of stages joined by bounded queues: a peer's socket, the
session task, the event channels, the routing state, the per-peer outbound
queues, the kernel. Throughput should follow from that structure, not from
tuned values. The stages, their bounds and their metrics are described in
[the flow model](docs/src/how/flow-model.md).

- **Stream, don't materialise.** Act on each item as it passes. Never collect a
  whole table, batch or snapshot in order to act on it. The outbound table walk
  ([ADR-022](DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds))
  is the model: a cursor, not a copy.
- **Push back end to end.** A slow consumer slows its producer, stage by stage,
  back to the source. A full queue makes the stage behind it wait; a session
  that cannot deliver stops reading its peer, so TCP carries the wait to the
  sender. Nothing piles up without bound between stages.
- **Give different urgencies separate lanes.** Control events, an urgent single
  change and bulk work should not queue behind one another. This is a
  direction, not yet fully true. Session timers are serviced apart from input,
  later changes take turns with a table walk (ADR-022), and a single change
  takes turns with a large management batch (ADR-064) and then goes ahead
  of the batch's backlog to each peer (ADR-082). But one channel
  carries every session's events.
- **Design the overflow.** At a bound, a stage waits; or refuses, before
  applying anything, with a documented error; or drops and counts, with a
  recovery that restores convergence. It never loses state silently, grows
  without limit, leaves a stuck state, or breaks a protocol timer.

**A size may affect performance, never correctness.** Every bound (a channel or
queue capacity, batch, page, buffer, cache, timeout, retry count or message
size) states the invariant it protects and which of the overflow behaviours
above applies when it is reached. A value chosen because it makes a test pass,
or because current load stays under it, is not a justification: show that
correctness holds at any value of at least one, and measure the value against
the performance it is chosen for. Test each bound by driving past it, not by
keeping the test under it, and expose a metric that shows when it is hit. A
response must fit within the limits of the requests it answers.

**Capacity should be explainable from the design.** A chain's throughput is
that of its narrowest stage. Choose the narrowest stage deliberately, ideally
the wire and the peer, which the daemon cannot speed up. Give every stage a
rate and a backlog that can be observed, so a measurement says which stage
limits. A change that raises a constant to make something pass must explain
what invariant holds at any value of it; otherwise it has moved the failure,
not removed it.

## Organize code around invariants

Keep protocol logic separable from transport and daemon coordination. Group
state with a shared lifecycle when doing so prevents inconsistent updates or
cleanup. Reduce duplicated bookkeeping and make ownership visible in APIs.

Refactor around demonstrated coupling and failure modes. File length alone is
not a reason to split code. A single coordination loop can simplify ordering;
measure lock contention, scheduling delays, and expensive operations at the
intended load before introducing concurrency. Any new concurrency must preserve
explicit ordering and recovery contracts.

## Validate the tests and their oracles

A test harness is correctness-critical software. For important verdicts,
demonstrate that a deliberate violation makes the check fail. Include missing,
late, stale, and incorrect observations, session loss, and helper failures as
appropriate. Derive expected results independently of the implementation.

Judge deadlines from recorded event times, not from when the harness inspects
the result. Losing a session does not prove delivery of a withdrawal. Propagate
observer and setup failures; keep bounded retries specific to diagnosed setup
conditions so they cannot conceal daemon failures.

Turn discovered defects into focused regression tests, and supplement them
with integration tests for interactions such as persistence, cancellation,
replay, queue pressure, and restart. Preserve enough logs and observations to
explain a failed verdict.

[TESTING.md](TESTING.md#lessons) records the concrete cases where these
principles were broken, and the check that would have caught each one.

## Make confidence claims reproducible and scoped

Tie evidence to exact source revisions, peer versions, topology, configuration,
workload, duration, and pass criteria. Test the combined merge candidate when
changes interact; passing individual branches does not establish their combined
behavior. Reassess affected evidence after code or harness changes.

Separate implementation completion, harness validation, and deployment
qualification. Test counts, coverage, smoke runs, and short soaks answer
different questions. Invalidated harness results must be identified and rerun
before they support a readiness claim.

Qualify explicit deployment profiles with bounded route counts, peer counts,
address families, and supported operations. Include interoperability, sustained
load, failure injection, process termination, upgrade, and rollback as relevant.
Containerlab topologies can make these scenarios repeatable; they complement
operational experience and independent review.

## Keep decisions and remaining work discoverable

Use [ARCHITECTURE.md](ARCHITECTURE.md) to describe structure,
[DECISIONS.md](DECISIONS.md) for durable design rationale,
[TESTING.md](TESTING.md) for test workflows, and
[PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) for deployment gates.
Keep protocol evidence in `RFC_REQUIREMENTS.md` and `RFC_AUDIT.md`.

Give each defect one authoritative tracker and link related PRs and documents.
Keep historical results distinguishable from current status. Prioritize work
that closes a known correctness or recovery gap and reduces uncertainty about
an intended deployment.
