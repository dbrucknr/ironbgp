## 2026-12-22 (ironbgp-lab: the judge models stale routes, and a reconciling controller after an outage — issue #703)

The FRR judge could not verify #719. Its churn model started every session
from nothing, so #719's withdrawals of prefixes the router still held stale
from the previous session were counted as duplicates (`judge.churn` failed on
5 IPv4 and 9 IPv6 at 500,000 routes). A session now starts with what the
router holds stale (RFC 4724 §4.2: retained, replaced by the updates
received, removed at the family's End-of-RIB, at an OPEN with F clear or past
the Restart Time; RFC 8538 §4.1: kept through a second end only with the "N"
bit). A withdrawal with no stale copy is still a duplicate.

`speaker-outage`'s controller only replays, so it never reached #719's code.
A new scenario, `outage-reconcile` (`--graceful-restart`, a large
`--restart-routes`), asks again for the removals decided during the outage
once the new session is up, and `judge.gr.reconciled.<f>` requires each on
the wire before End-of-RIB within `--withdraw-limit`. The replay-only
controller's removals are now marked in the ledger as never told to the
daemon (`op: untold`) and judged as ADR-103 documents: due at the next
session's End-of-RIB, within `--latency-limit` of that session's start, not
against the withdrawal limit. `rejudge` now finds every scenario, the
`restarts` included.

`judge.gr.replay_margin` fails a run whose replay takes more than half of
`replay_timeout`, before it is slow enough to lose the hold. A debug build of
the daemon did lose it at 500,000 routes per family, so a run with
`--restart-routes` now refuses an image that is not a release build, the
report records the profile (`speaker_profile`), and the `just` recipes build
release images.

Checked at 500,000 IPv4 and 500,000 IPv6 routes with a 60 s hold. With #719,
`restart`, `outage-reconcile` and `speaker-outage` pass; all 8 re-sent
removals went before End-of-RIB, the slowest in 9 ms. With #719's change
disabled, `outage-reconcile` fails in both families. `restart` still passes
there: End-of-RIB comes in about 6 s, inside its limit. So `outage-reconcile`
is the scenario that covers #719, not `restart`.
