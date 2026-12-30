## 2026-12-18 (ironbgpd: a limit on originated routes, per family — issue #621, ADR-093)

Nothing limited how many routes the management API could originate, so a table
that kept growing met the receiving router's maximum-prefix limit or the
host's memory, and either removed every originated route at once (gate PR-13).

- **`[daemon] max_originated_routes_v4` / `max_originated_routes_v6`.** An
  `OriginateRoute` or `OriginateRoutes` call that would take a family past its
  limit is refused whole with `RESOURCE_EXHAUSTED`, naming the limit and the
  count, before anything is written to the originated-route store or applied.
  Replacing a route that is already originated adds nothing to the count, and
  withdrawals are always accepted. The limit holds while batches are applied
  in pieces with other changes between them: a request claims its places when
  it is checked.
- **Unset means no limit, as before.** `ironbgpd check` and a start now warn
  about it, so a configuration that had no warnings can have one.
- **`/readyz`** reports `originated_routes_near_limit` (degraded, still ready)
  from `originated_routes_warn_percent` (default 90) of a limit.
- **Metrics:** `ironbgpd_originated_route_limit{afi}` and
  `ironbgpd_originated_routes_refused_total{afi}`.
- The limit is read at start only. Lowered below the table, it refuses part of
  the controller's next replay.

Tested with property tests against a model (a map of prefixes and two limits),
with requests made between the holds of a batch, with four negative controls,
and against the binary with a peer.
