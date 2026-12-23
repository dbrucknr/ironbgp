## 2026-12-22 (ironbgp-lab: the judge models stale routes, and a reconciling controller after an outage — part of #703)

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
