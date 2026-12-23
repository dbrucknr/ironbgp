## 2026-12-22 (ironbgpd: until End-of-RIB, a prefix withdrawn before the new session announced it is withdrawn explicitly — issue #703)

After a lost session, a peer that keeps our routes for Graceful Restart holds them stale until
End-of-RIB (RFC 4724 §4.2). A withdrawal the controller asked for while the new session's first
table was being sent, of a prefix that session had not yet announced, sent nothing: the new
Adj-RIB-Out held nothing for it, so the router kept the stale route until End-of-RIB, after the
whole table (17 to 19 s at 625,000 routes in the FRR judge). Confirmed first in a test against
`main`: no UPDATE for the prefix, removed only by End-of-RIB as UPDATE 297 of 298.

Now, until a family's End-of-RIB, toward a peer that sent a Graceful Restart capability while
ours carries one, and whose OPEN from us may have set the Forwarding State bit, a change that leaves the table with no route for a prefix owes its withdrawal,
whether or not this session announced it, and whether or not this process ever knew it (a
controller withdrawing again what it removed while the daemon was down). It goes as any single
change does (ADR-082), behind the announcements that replace it (ADR-101), and an announcement
made meanwhile is sent instead. `WithdrawOriginatedRoute` still answers `OK` for an unknown
prefix. At most 262,144 such withdrawals are owed at once per session and family; past that,
`ironbgpd_bgp_stale_withdrawals_deferred_total{peer, afi}` counts each prefix once, a WARN
names the peer, family and limit once per window and again at End-of-RIB with the count, and
End-of-RIB removes them, as before, if it is sent; otherwise the peer's stale timer must (ADR-103).

New tests in `daemon::transient_coverage_tests` (both families; a receiver modelled on RFC 4724
§4.2 and RFC 4271 §9) and `ironbgp-rib`'s `a_stale_route_is_owed_its_withdrawal_until_announced_or_sent`.
Negative controls: `StaleWithdrawalSuppressed`, `RemovalsDoNotWait`, `StaleWithdrawalsUnbounded`,
`StaleWindowNeverCloses`, `StaleWindowIgnoresOurCapability` and, in `ironbgp-rib`,
`StaleShadowsRoute` and `StaleHeldPastWindow`.
