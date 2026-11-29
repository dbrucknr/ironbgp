## 2026-11-28 (pathvectord: the UPDATE that exceeds the prefix limit no longer leaves routes behind)

The daemon sent the maximum-prefix Cease before the FIB was programmed or anything was propagated,
and teardown withdraws only what is still in the Loc-RIB. A prefix that the exceeding UPDATE also
withdrew or replaced therefore stayed in the FIB and in other peers' Adj-RIB-Out, and a withdrawn
blackhole's null route stayed programmed.

RFC 4271 §8.2.2 names the prefix limit as a reason for `AutomaticStop`, which "deletes all routes
associated with this connection". The daemon now does that as it decides on the Cease (RFC 4271
§6.7, RFC 4486 §4), for both families whichever limit tripped:

- withdrawals and replacements in the exceeding UPDATE reach the FIB, the null routes and other
  peers, with another peer's route taking over where there is one;
- what that UPDATE announces is deleted with the rest, and is never installed or advertised;
- the other peers are told at once, as for any lost session;
- nothing is left for Graceful Restart to retain if the connection is lost before the Cease is sent.

The peer's received-prefix count and gauge read 0 from the Cease rather than from the end of the
session.

Because the routes are deleted, the Cease is now sent as an RFC 8538 Hard Reset (Cease subcode 9,
carrying 6/1) to a peer with which the "N" bit was exchanged. As a plain Cease it would have had
both speakers retain routes (RFC 8538 §4). The peer's bit now counts even when its Restart Time is
0. Without the bit the NOTIFICATION is unchanged, and either form keeps the session down in the same
way. Operator stop and peer removal still send a plain Cease (issue #217).

`pathvector-session` adds `NotificationMessage::into_hard_reset`.

Tests: `max_prefix_hard_reset_tests`, the Hard Reset cases in `session_restart_tests`,
`max_prefix_teardown_tests` (IPv4, IPv6, blackholes, other peers, and
`prop_the_exceeding_update_leaves_nothing_behind`), and unit tests in `daemon/connection_routes.rs`.
