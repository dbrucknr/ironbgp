## 2026-12-04 (pathvectord: WatchRoutes keeps a learned best route through origination and withdrawal; originated IPv6 tests — issue #120)

`OriginateRoutes` sent a ROUTE_EVENT_ANNOUNCED for each originated route, and
`WithdrawOriginatedRoutes` sent a ROUTE_EVENT_WITHDRAWN for each prefix, without
checking the Loc-RIB. `WatchRoutes` streams Loc-RIB best routes (its proto
documentation), so a subscriber was told about the originated route even when
a learned route won best-path. Withdrawing it then told the subscriber the
prefix was gone, though the learned route was still best. The same happened in
both address families. A prefix that had never been originated, which
`WithdrawOriginatedRoute` documents as a no-op, also produced a WITHDRAWN
event.

Both calls now report each prefix as the Loc-RIB holds it after the change,
using the event builder that session-learned changes already use. A withdrawal
reports only prefixes that were originated.

New tests in `grpc_origination_tests.rs`:

- `an_originated_ipv6_route_that_loses_best_path_does_not_hide_the_winner`
- `an_originated_ipv4_route_that_loses_best_path_does_not_hide_the_winner`
- `withdrawing_what_was_not_originated_tells_a_watch_nothing`

They also add the coverage #120 asked for:

- `watch_routes_reports_an_originated_ipv6_route_as_local`: the snapshot, with and without the `"local"` filter, and the live announcement.
- `an_empty_originated_listing_has_no_routes_and_no_next_page`
- `ipv6_replacement_and_withdrawal_in_a_mixed_batch`
