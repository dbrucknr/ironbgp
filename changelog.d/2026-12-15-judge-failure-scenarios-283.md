## 2026-12-15 (ironbgp-lab judge: link partitions, router and controller restarts, call cuts, duplicates — issue #283)

Six judge scenarios for the failure cases #283 still listed, judged at the
router like the others: `partition-short` (the link cut for a sixth of the
negotiated hold time; the session must survive) and `partition-long` (cut
past the hold time; a new session must restore the table), both FRR only;
`router-restart` (FRR's bgpd killed and restarted by watchfrr; XRd's
`process restart bgp`); `controller-restart` (a new controller reconciles
from `ListOriginatedRoutes` and resends its whole table, which must not
reach the router); `duplicates` (the same originate and withdraw sent
again, in one call and singly); and `cuts` (the call cut between two batches
and after a whole batch, then resent). A new verdict, `judge.partition`,
fails when a message crossed the cut link or the cut carried no request;
`judge.latency` no longer counts the time the link was cut. New negative
controls: `partition-noop`, `partition-overrun` and `reconcile-resent`. Two harness fixes the cut needed: the capture is judged by the bytes of
the session it never saw (`wire::uncaptured`), not by tshark's lost-segment
flag, which fires even when a retransmission fills the gap; and tshark
reassembles out of order, without which a segment that crossed only after
the link came back was left undecoded. `reconnect`'s cut watches a page of
one route rather than listing the whole table, which had become slower than
applying the batch. The cut after a batch sends its call through a proxy
that delays the daemon's answer, so the cut comes before the answer is
read; a call that finished first now fails the run.
