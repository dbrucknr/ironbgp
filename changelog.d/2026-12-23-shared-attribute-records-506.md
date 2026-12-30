## 2026-12-23 (ironbgp-rib, ironbgpd, ironbgp-bmp: the tables hold a prefix and a shared attribute record — issue #506, ADR-113 step 2)

Every route in an Adj-RIB-In or a Loc-RIB was an allocation of its own, though
most routes repeat another's attributes. An entry is now the prefix (or the
peer's index), whether the route is stale, and a pointer to a read-only record
that the routes with the same attributes share: 16 bytes for IPv4. Routes
received in one UPDATE share a record per next hop; originated routes share one
per distinct set of attributes. What is selected, stored and sent does not
change.

| | Before | After |
|---|---|---|
| 2.9M originated routes, two receivers, peak | 835 MiB | 523 MiB |
| Full tables from 1 / 4 / 8 peers, peak | 350 / 1,034 / 1,928 MiB | 254 / 633 / 1,144 MiB |

Originating took 5% less time, taking in the full tables 3 to 4% less.

- **New metrics.** `ironbgpd_rib_stored_routes{table}` and
  `ironbgpd_rib_attribute_records`. The second follows the variety of routes
  held; growth at rest is a leak, and the soak fails on it.
- **`ironbgp-rib` API (breaking).** `Route`'s attributes are in `Route::attrs`, a
  `RouteAttrs`, still reached as `route.med` through `Deref`. New: `AttrRecord`,
  `RecordSet`, `RecordTable`, `live_records`, `LocRib::insert_replacing`,
  `withdraw_removing` and `candidates_len`. `RouteRef::ptr_eq` tells whether two
  routes share a record, whatever their prefixes.
- **`Route::received_at` is gone**, with
  `RouteBuilder::received_with_shared_as_path`. Nothing in the daemon read it.
- **`ironbgp-bmp`:** a `RibView` gives a route's time of receipt (RFC 7854 §4.2)
  through `received_at_v4` and `received_at_v6`.

Tests: `daemon/shared_attrs_tests.rs` runs random UPDATEs, session losses,
End-of-RIBs, originations and policy changes through the daemon and through a
model of the storage it replaced, and compares every table and UPDATE. It was
written against the old storage first, and catches seven planted defects.
`ironbgp-rib`'s `record_tests.rs` has a mutant for each defect ADR-113 names: a
field left out of the key, a record edited in place, staleness in the record or
lost from a candidate, a record freed while in use, a record kept after its last
route. `rib_gauges.rs` and `tests/live_records.rs` check that records are freed.
Three scenarios in `headtohead --mode reference` change, replace and withdraw
routes of one UPDATE one at a time.
