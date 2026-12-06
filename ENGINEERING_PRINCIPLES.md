# Engineering principles

Pathvector earns confidence through explicit contracts, predictable recovery,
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

[TESTING_LESSONS.md](TESTING_LESSONS.md) records the concrete cases where these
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
