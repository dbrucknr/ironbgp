## 2026-12-03 (docs: pilot runbook for route origination, with a rollback to the incumbent speaker — part of issue #288)

New `PILOT_RUNBOOK.md`: the go/no-go conditions for a route-origination pilot (linked to
their gates in `PRODUCTION_READINESS.md`, not restated), a review of each setting that
decides what the receiving router sees across a failure (`fib_install`, export and next-hop
policy, Graceful Restart and the router's stale timer, `replay_timeout`, management
exposure, hold, ConnectRetry and SendHoldTimer, shutdown mode), the rollout phases from
shadow to wide with checks and alerts, rollback sequences beside and in place of the
incumbent daemon, planned restart and upgrade, and the questions only the operator's
network team can answer. Each statement cites code, a test, an ADR or an RFC clause, or is
marked unverified; every rollback step that no test covers is marked "NOT yet rehearsed".
Docs only. The lab rehearsal under load that #288 requires has not been run, so #288 stays
open. Linked from `PRODUCTION_READINESS.md` and the README's reading guide.
