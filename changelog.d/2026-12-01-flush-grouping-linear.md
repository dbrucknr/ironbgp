## 2026-12-01 (pathvectord: building UPDATEs for a full-table dump is linear, not quadratic)

`flush_updates` (and `flush_updates_v6`) group the routes of a batch by
encoded path attributes so that routes sharing them share an UPDATE. Each
route searched the groups built so far one by one, on the assumption of
"1-3 distinct attribute groups per batch". A full-table dump to one peer has
one group per distinct attribute set, about 170k for an Internet table, so
1.13M routes made on the order of 10^11 comparisons: `set_export_default`
to accept on a peer held the write lock for 61.7 s.

Groups are now found through a hash map from encoded attributes (and, for
IPv6, the MP_REACH_NLRI next hop) to their position; what is sent, and in
what order, is unchanged. The same dump now holds the lock for 1.9 s.

The dump still does not reach the peer: about 170k UPDATEs do not fit the
256-message outbound channel, so the peer is reset with Cease / Out of
Resources after the first few (issue #281). The same applies to the initial
dump when a peer with an accepting export policy establishes.

Test: `test_flush_interleaved_attrs_grouped_in_first_seen_order`.
