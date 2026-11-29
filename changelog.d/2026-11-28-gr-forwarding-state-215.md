## 2026-11-28 (pathvectord: remove stale routes the new session does not preserve — issue #215)

Issue [#215](https://github.com/dbrucknr/pathvector/issues/215). RFC 4724 §4.2: once the session is
re-established, if the Forwarding State bit for an address family is not set in the newly received
Graceful Restart Capability, the family is not included in it, or the capability is not received at
all, the stale routes for that family MUST be removed immediately. The daemon decided from the
*previous* session's capability and never read the F bit, so those routes stayed until End-of-RIB,
or indefinitely without one.

- In all three cases the affected family's stale routes now leave the Adj-RIB-In, Loc-RIB, FIB,
  blackhole book and the other peers, before the returning peer is sent its initial table. IPv4 and
  IPv6 are decided separately. A family included with the F bit set is kept until End-of-RIB.
- **Behaviour change:** a peer that reconnects without setting the F bit now has its retained
  routes withdrawn until it re-announces them.
- One `<AFI, SAFI>` listed twice in a capability counts as preserved only if every entry sets the
  F bit (RFC 4724 gives no rule).
- The peer's capability is parsed once into a type in the new `daemon/gr_rules.rs`, which also
  holds the keep-or-remove decision as a pure function.

Tests that re-established with the F bit clear and expected the routes to survive now set it.
