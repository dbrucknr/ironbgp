## 2026-12-13 (docs: records corrected after the 2026-12-12 audit)

Claims in the ADRs, readiness, profile, book and RFC records that the audit
found wrong or stale, corrected without changing behaviour:

- ADR-073's #501 amendment now limits "a store can support the claim only if it
  holds every route a peer may still retain" to stores begun without believing
  their predecessor; a store read intact drops its stale part at
  `CompleteReplay` on purpose (RFC 4724 §4.1).
- ADR-002, ADR-025 and ADR-064 decision 6 note what ADR-033, ADR-083 and
  ADR-073 superseded.
- RFC 4724 §5: the collision override's equal-BGP-Identifier condition is
  recorded as a local choice.
- `PRODUCTION_READINESS.md`, `ARCHITECTURE.md`: how damaged durable state is
  handled; which long-lived tasks are not yet watched (#532); originated
  routes are "not restored" rather than "not saved".
- `ROUTE_ORIGINATION_PROFILE.md`: ADR-027 and ADR-073 (the opt-in F bit), and
  #281 closed.
- The origination chapter: MRAI and selection deferral can keep a peer's
  Adj-RIB-Out from being updated when `OriginateRoute` answers.
- `RFC_REQUIREMENTS.md`: RFC 7313 is ❌ (subtype encoding only, capability 70
  not advertised); RFC 3107, 4364, 4761, 5575 and 7432 are ❌ (SAFI constants
  only).
- `RFC_AUDIT.md`: the minimum NOTIFICATION length is correct by
  interpretation (§6.4 over §6.1); the RFC 6793 wrong-flags reading is
  recorded as open; `advertises_same` compares fields that are never encoded
  (#77); MRAI and §9.2.1.2/§10 deviations recorded (#512, #206).
- `outbound.rs`: the comments no longer cite RFC 4271 §5.1.4 for a rule it
  does not contain (#530).
