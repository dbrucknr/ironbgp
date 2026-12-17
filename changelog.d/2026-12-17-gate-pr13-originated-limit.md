## 2026-12-17 (PRODUCTION_READINESS: new blocking gate PR-13, a limit on originated routes — issue #621)

`PRODUCTION_READINESS.md` gains PR-13 among the blocking gates, and
`PILOT_RUNBOOK.md` lists it in the pilot's gate table. Nothing limits the
number of originated routes today, so a block list that grows past the
receiving router's maximum-prefix or the host's memory loses every route at
once. The gate requires a configured limit that refuses a change whole,
before anything is applied, while always accepting withdrawals. Until it
lands, the runbook's interim mitigation is a router maximum-prefix well above
the expected peak, an alert on `ironbgpd_bgp_originated_routes`, and a cap in
the controller.
