## 2026-12-16 (ironbgp-lab judge: a session's end is no longer counted as a delivered withdrawal; timer and continuity verdicts — issue #606)

`judge.latency.<f>` let a session's end stand in for a withdrawal the
speaker never sent, and counted it in `withdrawals_delivered_by_reset`. That
shows the route left the router, not that ironbgpd sent anything: with a
Hold Time of 30 s and a withdrawal limit of 1 s, a withdrawal asked 0.5 s
before the end the judge inferred from the speaker's silence, and never
sent, passed every verdict. The verdict is split into two classes that are
never mixed:

- `judge.latency.wire.<f>`: each request carried out by an UPDATE from the
  speaker, captured on the wire, within its limit; p50, p99 and max come
  from those UPDATEs only, and are the capture's times, not when the router
  processed them.
- `judge.latency.session_end.<f>`: each withdrawal satisfied only because
  its session ended (or, with Graceful Restart, by the next End-of-RIB or
  OPEN). It counts only in a scenario that ends sessions on purpose
  (`flap`, `restart`, `speaker-outage`, `partition-long`,
  `router-restart`), at an end the capture or the protocol bounds, and only
  once the router's table, read on a later session, shows the route absent
  while the withdrawal is still in force. A time decided by the Hold Time
  is reported as inferred.

A new `judge.timers` judges the speaker's KeepaliveTimer from the capture
(RFC 4271 §4.4: never silent for the Hold Time outside link cuts) and its
own Hold Timer where the router was silent for the Hold Time on a working
link (§6.5); no current scenario does that, and an expiry inside a link cut
cannot be judged, so the detail labels the speaker's Hold Timer unproven.
`judge.sessions` also fails a last session the router must have dropped
because it heard nothing from the speaker for the Hold Time, though the
capture shows no close. A session's end that took nothing (a prefix not
announced on it) is no longer an event. Every other verdict name is
unchanged. New tests: #606's counterexample (which every verdict of the old
judge passed), the issue's four negative controls, a model-based grid of
the rule, and continuity without a close; eight mutants of the judge are
each caught.
