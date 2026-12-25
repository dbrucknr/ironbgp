## 2026-12-24 (ironbgp-session: two AS-number rules decided and documented — issue #228)

No behaviour changes.

- Several four-octet AS number capabilities with different values in one OPEN: the first
  is the peer's AS, and the session is not refused for the others unless one is 0. RFC
  5492 §4 leaves the case to the capability's own document, and RFC 6793 does not define
  it. `Capability::FourByteAsn` says so, and a test now holds it.
- `UpdateSender` writes what it is given. Its documentation now lists the rules a program
  that uses the library must keep itself: no AS 0 (RFC 7607 §2), no AS_SET or
  AS_CONFED_SET (RFC 9774 §3), and a received Partial bit sent on (RFC 4271 §5).
  `ironbgpd` already keeps them.
