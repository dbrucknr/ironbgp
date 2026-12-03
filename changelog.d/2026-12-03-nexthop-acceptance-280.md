## 2026-12-03 (pathvector-e2e: receiving-router checks of an originated route's next hop — issue #280)

#280's acceptance gate asks for the next hop of a route given to `OriginateRoute` to be read
from the receiving router's own BGP table, for IPv4 and IPv6. New tests in
`originated_next_hop_receivers.rs` do that against FRR 10.7.1 and BIRD 3.4.1, with a new
harness, `pathvector_e2e::receiving_next_hop`: pathvectord with a preserving router, a
rewriting router and one peered only later, on one subnet. They cover the default eBGP
rewrite (pathvectord's session address, or `local_ipv6` for IPv6), `originated_next_hop_v4/_v6
= "preserve"`, an EXACT request refused with `FAILED_PRECONDITION` and committing nothing,
an EXACT request accepted and received exactly, RFC 4271 §5.1.3's "SHALL NOT" for a next hop
that is the peer's own address, and an EXACT route never reaching a peer admitted later by an
export change or by a new session. Each expected value comes from the checklist and RFC 4271
§5.1.3, RFC 4760 §3 and RFC 2545 §3. All 12 pass. Three temporary daemon changes, which were
not committed, each make the tests fail (one of them only the eight tests that use the case it
breaks). The results are recorded in `PRODUCTION_READINESS.md`.

Each IPv6 router is now given time to get its link-local address first: FRR resets an IPv6
session that arrives before then, and pathvectord redials only after ConnectRetry. The
harness runs pathvectord from `PATHVECTOR_E2E_DAEMON_IMAGE` when it is set.
