## 2026-12-02 (docs: route-origination deployment profile template — issue #278)

The route-origination readiness epic (#275) had no description of the deployment it tests, so
its deadlines and failure expectations were provisional guesses. `ROUTE_ORIGINATION_PROFILE.md` is
a public, organization-agnostic template: each parameter (families, enforcement direction, how a
router recognises a block, session settings, scale, expiry and reconciliation, failure policy per
failure, latency targets, management exposure, router software) records a lab default, what this
repository's tests, issues and RFC clauses already show, or `unknown` with the question an
operator must answer. It lists every provisional deadline in the workflow issues and which
parameter replaces it. It states what the recorded decisions on #280, #282 and #281 (ADR-010 to ADR-012) settle and that none of the changes they require is implemented. Linked from
`PRODUCTION_READINESS.md` and the README. Documentation only; no code or test changes.
