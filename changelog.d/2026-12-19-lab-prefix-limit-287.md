## 2026-12-19 (ironbgp-lab: the router's maximum-prefix limit, and ironbgpd's own below it — issue #287)

`ironbgp-lab judge --scenario limits` crosses the router's maximum-prefix limit
at FRR, Cisco XRd and Juniper vJunos-router, in each action the router has:
log, end the session, end it for a time, drop or hide the excess. It judges what
happens to the blocks in place, what ironbgpd does and reports, what brings the
blocks back, and which routes the limit counts. `limit-own` shows
`max_originated_routes_v4`/`_v6` (ADR-093) refusing what would cross it, with
every block kept. Verdicts `judge.limit.router`, `.recovery`, `.visible`,
`.counts` and `.own`; negative controls in `judge-controls --scenario limits`.

The operator guide now says what to set on both sides, and the troubleshooting
page what the router's teardown looks like.
