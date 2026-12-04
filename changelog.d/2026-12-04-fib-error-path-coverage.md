## 2026-12-04 (tests: kernel route writer and netlink decoding error paths)

No behaviour changes; these tests check the FIB failure handling the
earlier suite never reached, without privileges. Each expectation comes from
the documented writer contract (`adopt_record`, `process_batch`,
`WriterTask::freeze`, `FibManager::finish`), RFC 4271 §9.1.2 and RFC 2545
§3, or netlink(7). A deliberate break of the code under test makes each one
fail.

**pathvectord.** Startup refuses to install routes it has no journal for. A
write that cannot be recorded holds back the rest of its batch, and the held
writes are applied once the journal recovers. A journal failure during
re-resolution or cleanup freezes the writer. At shutdown, `retain` counts
what waited while frozen, and `withdraw` with an unwritable journal removes
nothing and counts the failures. An unreachable next hop is not resolvable,
a link-local next hop resolves without a route, and an unspecified global
address installs through its link-local.

**pathvector-sys.** An IPv6 install with an IPv4 gateway is `InvalidInput`
and sends nothing. ACK and `NLMSG_NOOP` messages inside a dump are skipped,
and non-route multicast messages are ignored. A BGP default route reads as
the zero prefix. IPv6 routes that cannot be represented, routes of another
family, and deletes in another table leave the tracked routes unchanged.

Paths that need `CAP_NET_ADMIN` are still covered only by the
network-namespace kernel tests, which run outside the coverage job.
