## 2026-12-18 (ironbgp-session: a failed connection is logged with its cause and the next attempt — issue #636)

A connection to a peer that failed before the session was Established logged nothing: a
refused or unanswered dial, a peer that accepted and closed, a failed write. The session
could then stay down for 120 s with no reason in the log.

- `connection to the peer failed`, INFO on `ironbgpd::session`, so it is on by default. It has
  the `cause` (the operating system's error, or that the peer closed the connection), the
  `fsm_state`, `next_attempt` (the time left on the timer that is armed) and `failures`.
- Repeats are bounded (ADR-093): INFO for the first failure, each change of cause and an
  hourly reminder, at most five lines an hour for each peer besides the first; DEBUG for the
  rest.
- A read error before Established is this line and no longer a WARN per attempt.
- Stops, connections closed with a NOTIFICATION, collisions and the end of an Established
  session are not reported as failed connections.

No timer or protocol behaviour changes. Tests check each kind of failure, the bound on a
paused clock and against a model, and the daemon's own default filter.
