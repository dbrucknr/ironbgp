## 2026-12-04 (pathvector-rib, pathvectord: IPv6 routes cost what IPv4 routes do — capacity envelope #286)

The Loc-RIB kept each prefix's winner in a stride-4 prefix tree without path
compression. A /128 with its own interface ID built a chain of 16–20
single-child nodes, so 3M originated IPv6 routes took 9.5 GiB of RSS against
1.5 GiB for IPv4, and random /128s about 5.8 KB a route. The tree's only extra
capability, longest-prefix match, had no production caller.

Each prefix's winner is now an index into its candidate list, stored in the
candidate map's entry; the per-peer win counts and the ordered set of prefixes
used by walks are unchanged. `LocRib::longest_match` keeps its contract and
probes each prefix length. `best_routes()` now yields prefixes in ascending
order, as `best_prefixes_after` does (it followed the tree before). The
Adj-RIB-Out no longer stores each prefix twice: it is keyed by the route's own
NLRI. ADR-050 records the choice and the options measured.

`capacity` harness, one eBGP receiver, steady-state RSS (2 runs at 1M, 3 at 3M; IPv6 mix
75% /128, 22% /64, 3% /48):

| Routes | Family | Before | After | Bytes/route before → after |
|---|---|---|---|---|
| 1M | IPv4 | 592 MiB | 455 MiB | 603 → 460 |
| 1M | IPv6 mix | 3,297 MiB | 547 MiB | 3,440 → 557 |
| 1M | IPv6 random /128 | 5,566 MiB | 529 MiB | 5,819 → 537 |
| 3M | IPv4 | 1,462 MiB | 1,054 MiB | 506 → 363 |
| 3M | IPv6 mix | 9,502 MiB | 1,284 MiB | 3,315 → 443 |

Originating 3M IPv6 routes takes 4.6 s instead of 8.2 s, and Originate →
End-of-RIB 7.8 s instead of 13.9 s. Steady-state block latency is unchanged
(p99 under 1 ms). Block latency during a full 3M IPv6 send rose from a p99 of
128–240 ms to 151–291 ms, the same as IPv4's (255–332 ms before and after),
now that the IPv6 send is as fast as IPv4's; it stays within 500 ms.

Also: on Graceful Restart re-establishment, a peer's old IPv6 Adj-RIB-Out is
now freed off the state lock, as IPv4's already was (about 250 ms at 3M
routes).

Tests: `pathvector-rib/tests/memory_per_prefix.rs` holds Loc-RIB state to
200 / 250 bytes a prefix and the Adj-RIB-Out below a keyed map, counted with
dhat, and fails on the previous code; `best_table` unit tests cover the
winner index across removals; `daemon::retire_on_establish_tests` show the old
IPv6 table outlives `on_established`, and fail with the previous `insert` or
the `RetiredInline` mutant. The existing Loc-RIB property tests are the
behaviour oracle and pass unchanged.
