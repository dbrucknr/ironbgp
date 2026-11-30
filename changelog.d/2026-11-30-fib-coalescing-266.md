## 2026-11-30 (pathvector-sys, pathvectord: a coalesced FIB withdrawal could leave a route in the kernel — issue #266)

The FIB writer keeps one pending operation per prefix, and a withdrawal named
the route type to delete. For IPv4 the kernel matches that type, so when the
superseded operation was the one that would have changed the type, the delete
missed:

* a unicast route, then an RFC 7999 null route released before the writer ran,
  left the **unicast route** installed;
* a null route, replaced by a unicast route withdrawn before the writer ran,
  left the **null route**, silently discarding traffic;
* a null route left by a previous run survived the startup cleanup.

`FibWriter` withdrawals now delete the `RTPROT_BGP` route whatever its type
(`RTN_UNSPEC`), for both `withdraw_*` and `withdraw_blackhole_*`. Routes of
other protocols are untouched. IPv6 was not affected: its delete ignores the
type.

Reproduced and verified on a real kernel (Linux 7.0.14, aarch64):
`pathvector-sys/tests/kernel_fib_netns.rs` (run by CI) and
`pathvectord` `fib::kernel_tests` (run by hand). The writer's coalescing is
also property-tested on every platform (`fib::tests::coalescing`).
