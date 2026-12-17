## 2026-12-17 (ironbgp-session: tests for the cargo-mutants survivors — issue #617)

`cargo mutants -p ironbgp-session` left 149 mutants that no test caught, and 11
timeouts. 74 of the missed ones are in code that no test build compiles: the
`lab-mutants` feature (`lab_mutant.rs` and three `#[cfg]` blocks), the Kani-only
`update_proofs.rs`, and the non-Linux `restore_default`. 44 are equivalent or
change only a log line, a capacity hint, a tuning size or an unreachable
branch; the pull request lists each with its reason. The other 31 changed what
the session decides, and now have tests whose expected values come from the
RFC clause or the documented contract they cite:

- the hold and keepalive timers on the KEEPALIVE that establishes the session
  and with a zero Hold Time (RFC 4271 §8.2.2, §4.4), and the send hold
  fallback when the configured value equals the negotiated Hold Time
  (RFC 9687 §4.4, §6);
- OPEN and KEEPALIVE staying at 4,096 octets under Extended Message
  (RFC 8654 §4), and the IPv6 NLRI length (RFC 4760 §5);
- a malformed LOCAL_PREF judged by the neighbor type the codec and the socket
  reader are given (RFC 7606 §7.5), and treat-as-withdraw beside an
  unimplemented family not read as End-of-RIB (RFC 7606 §3(j), RFC 4724 §2);
- a new connection to an Established session without Graceful Restart closed
  at once (RFC 4271 §6.8, RFC 4724 §5), a late dial while a candidate is
  staged, and an AutomaticStop outside Established leaving a staged candidate;
- a failed KEEPALIVE write ending the session at once (Event 18), the retry
  bound counting again after a start (RFC 4486 §4), and no ROUTE-REFRESH sent
  before Established (RFC 6608 §4);
- the abort's zero linger (RFC 9293 §3.10.5), the write side's ROUTE-REFRESH
  deduplication and message tracking, and the close drains' expiry count that
  the stop relies on (ADR-075).

No test showed the code deciding wrongly. The 11 timeouts are loops that a
mutant stops from advancing; the tests catch them by timing out. Re-run, the
31 are caught and the 118 left are the 74 uncompiled and the 44 equivalent.
