## 2026-12-19 (docs: one pilot page instead of a runbook and a profile)

`PILOT_RUNBOOK.md` and `ROUTE_ORIGINATION_PROFILE.md` are now one handbook page,
`docs/src/deploy/pilot.md`: the questions to answer about a deployment, the failure
policy, go/no-go, rollout, rollback and the accepted limits. It links to the operator's
guide and the Graceful Restart page instead of repeating them. `PILOT_RUNBOOK.md` stays
as a pointer.

The rollback steps are corrected. They relied on `shutdown_mode = "withdraw"`, but the
pilot runs with `"retain"` and the setting is read only at startup, so a stop would have
left the blocks at the router. The steps now call `RemovePeer` first (ADR-024).
