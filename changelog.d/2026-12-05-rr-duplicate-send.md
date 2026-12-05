## 2026-12-05 (pathvector-rib, pathvectord: a route repeated by its peer in a later second is not advertised again)

When a peer sent a route again with the same attributes, the daemon
re-advertised it to every other peer if the repeat arrived in a later
second of the clock than the first copy. The Adj-RIB-Out compared the new
route with the one it held using `==`, which includes `received_at`, the
second the route was received. That field is never encoded, so the second
UPDATE was identical to the first. RFC 4271 §9.2: "A BGP speaker SHOULD NOT
advertise a given feasible BGP route from its Adj-RIB-Out if it would
produce an UPDATE message containing the same BGP route as was previously
advertised."

The comparison is now `Route::advertises_same`. It compares every field an
UPDATE carries and ignores the local bookkeeping that is never encoded:
`received_at`, `peer_bgp_id` (a reflected route carries it as
`ORIGINATOR_ID`, which is compared), and `staleness`. Both families and
every destination use it. That covers eBGP, iBGP and reflected routes, and
the MRAI gate, which acts on the decision.

This was the cause of `repeating_an_announcement_does_not_re_advertise_the_reflected_route`
failing intermittently (about 1 run in 1,000 locally, and once in CI on
#435). It failed whenever its two announcements fell on either side of a
second boundary.

Tests:
- `rr_reflection_tests::a_repeat_received_in_a_later_second_is_not_re_advertised`
  ages the advertised copy by one second. It fails without the fix in every
  run, for IPv4, IPv4 in `MP_REACH_NLRI`, and IPv6.
- `route::tests::advertises_same_ignores_only_what_is_never_encoded`
  checks that each ignored field is ignored. It also changes each compared
  field, including a community, and checks that the routes differ.
