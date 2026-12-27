## 2026-12-27 (ironbgpd, ironbgp-client: urgent changes go ahead of a large list or table — issue #789)

At a peer that reads slowly, a block made in a batch waited behind every change made before it, and while a
table was being sent all of those shared one UPDATE in four.

- **New calls, `OriginateUrgentRoutes` and `WithdrawUrgentRoutes`:** the batch calls, for up to 1,024 entries
  that cannot wait. More is refused whole with `OUT_OF_RANGE`.
- While a peer is owed urgent changes and others, it is sent 3 UPDATEs of urgent changes, then 1 of
  everything else. A change stays urgent until it is sent, also if an ordinary change replaces it
  meanwhile or MRAI holds it back.
- They have their own places among the requests in progress, so ordinary batches at their limit do not keep
  them out: `kind="originate_urgent"` and `"withdraw_urgent"` in
  `ironbgpd_management_requests_refused_total`, `grpc_originate_urgent` and `grpc_withdraw_urgent` in the
  state lock metrics.
- `ironbgp-client`: `originate_urgent_routes` and `withdraw_urgent_routes`, also on the `DaemonClient` trait.
  On an older daemon they return `ClientError::Unsupported`.

After a session comes back, urgent changes made before have no precedence in the table it is sent. That is
the next step of #789. ADR-122 has the rules and their limits.
