## 2026-12-03 (docs: route-origination profile brought up to date with the code — issues #280, #307, #281)

`ROUTE_ORIGINATION_PROFILE.md` still described several things as they were before recent
merges. Corrected, each with its source; no operator value changed (all stay `unknown`):

- `families`, `recognition`, `reconciliation` and the decisions table: the per-peer
  `originated_next_hop_v4/_v6 = "preserve"` setting, the `EXACT` next-hop requirement and
  the advertised next hops returned by origination calls exist (PR #352, ADR-018 status).
  The profile had said only community signalling reaches an eBGP receiver intact and that
  ADR-018 was not implemented. The per-peer export status of ADR-018 item 6 (#359) and a
  run against a receiving router (#280) are still missing, and the profile says so.
- `management_exposure`: `/metrics` binds `metrics_address`, loopback by default (#307,
  closed; ADR-013; `pathvectord/tests/metrics_bind.rs`), not every interface.
- Decisions table, `receivers` and the speaker-internal-fault row: PR #375 has merged, and
  the outbound fix is PR #379, open; the overflow reset is still current behaviour on `main`.
- `router_software`: the e2e peers are FRR 10.7.1 (pinned by digest), BIRD 3.4.1 and
  GoBGP 4.12.0 (PR #328), not the 2026-11-30 local versions.

Docs only.
