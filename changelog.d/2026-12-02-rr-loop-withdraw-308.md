## 2026-12-02 (pathvectord: a route-reflection loop withdraws the route it replaces — issue #308)

When a reflector received an UPDATE from an iBGP peer whose ORIGINATOR_ID was
its own BGP Identifier, or whose CLUSTER_LIST held its CLUSTER_ID, it dropped
the whole UPDATE. The route the UPDATE replaced stayed in Adj-RIB-In and
Loc-RIB and kept being advertised, and withdrawals carried in the same UPDATE
were ignored.

RFC 4456 §8 says such a route "SHOULD be ignored", but a replacement still takes
the older route out of service (RFC 4271 §3.1 (b)), and withdrawn routes "SHALL
be removed from the Adj-RIB-In" (§9). The daemon now treats the announcements of
a looped UPDATE as withdrawn (reusing the RFC 7606 §2 withdrawal mechanism;
the UPDATE is well formed, so this is not an RFC 7606 error case) for IPv4 NLRI and
MP_REACH IPv4 and IPv6, and applies its withdrawals. The older route leaves
Adj-RIB-In, Loc-RIB and the FIB; another peer's route takes over or peers are
sent a withdrawal. An UPDATE that announces nothing is processed as sent, so RFC
7606 §5.2 still applies. Only the first ORIGINATOR_ID / CLUSTER_LIST counts (RFC
7606 §3(g)).

Unlike an AS_PATH-looped route (#138), which is kept in Adj-RIB-In as
ineligible, a reflection-looped route is not stored: it does not count toward
max-prefix and does not appear among retained rejected routes (DECISIONS.md
ADR-010).

Tests: `daemon::rr_loop_tests` (sole best withdrawn, another peer takes over, no
earlier route, withdrawals in a looped UPDATE, §5.2 reset, re-announcement, a
looped refresh of a Graceful Restart stale route followed by End-of-RIB) and
`ingress::tests` for the verdict and the rewrite.
