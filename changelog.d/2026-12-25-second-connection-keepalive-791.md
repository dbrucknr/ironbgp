## 2026-12-25 (ironbgp-session: a second connection is answered while the first is silent — issue #791)

When our dial connected but the peer sent no OPEN on it, a connection the peer opened itself was not completed: it
got our OPEN, but never the KEEPALIVE that answers the peer's. The session could stay down until the first
connection's 240 s timer expired. RFC 4271 §8.2.1 has a state machine for each connection, and §8.2.2 `OpenSent`,
Event 19 answers a valid OPEN with a KEEPALIVE.

The session now goes on over the connection that has the peer's OPEN, and keeps the other as the collision candidate.
If that one's OPEN comes later, §6.8 decides as before: by BGP Identifier in `OpenConfirm`, and for the existing
session once Established. Connections with different BGP Identifiers are not a §6.8 collision; keeping the one whose
OPEN came first is this project's own policy. ADR-063 has the details.

Also fixed, found while testing and reviewing this:

- A Cease on the candidate that RFC 4486 §4 counts towards the retry limit (`cease_retry_limit`) was forgotten if the
  session's own connection failed without a NOTIFICATION, before the Cease or after it.
- A session that goes on over a connection of an earlier attempt uses the capabilities sent on that connection, not
  those of the latest OPEN. This holds too when the configured set has changed since. Before, a second OPEN could be
  sent on such a connection.

`RFC_AUDIT.md` now also records that a failed dial in Connect goes to Active, where RFC 4271 §8.2.2 says Idle; the
behaviour is unchanged.

**Tests:** `transport/tests/second_connection.rs` covers a silent first connection, its OPEN arriving late (for both
identifier orders, and once Established), its timeout, and the failure of the second connection. A negative control
restores the old waiting. Tests that described the waiting now state what each connection's own state machine does.
