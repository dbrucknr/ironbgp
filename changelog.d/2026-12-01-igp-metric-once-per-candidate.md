## 2026-12-01 (pathvector-rib: best-path selection asks for each IGP metric once)

`prefer`, the pairwise comparison behind best-path selection, asked the
next-hop oracle for both routes' IGP metric (RFC 4271 §9.1.2.2 step (e))
every time two candidates reached that step, and the daemon's oracle answers
by taking a lock and scanning its kernel-route snapshot. `select_best_among`
now looks each reachable candidate's metric up once and compares with
`prefer_metrics`, and returns at once when only one candidate is reachable,
skipping the per-AS grouping. The order is unchanged; `prefer` remains for
the tests that compare pairs directly. 8-loader converge: 31.6 s → 29.7 s.
