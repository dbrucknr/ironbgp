## 2026-12-23 (ironbgp-session: path attributes are sent in ascending type order — issue #687)

RFC 4271 §5: "The sender of an UPDATE message SHOULD order path attributes within the UPDATE message
in ascending order of attribute type." The encoder put `MP_REACH_NLRI` / `MP_UNREACH_NLRI` first (RFC
7606 §5.1) and wrote the rest in the order it was given. ironbgpd builds `LOCAL_PREF` (5) before
`MULTI_EXIT_DISC` (4) and `LARGE_COMMUNITY` (32) before `EXTENDED COMMUNITIES` (16), and `AS4_PATH`
(17) came last. No receiver may object (§5: "MUST be prepared to handle path attributes ... that are
out of order"), and routes with only the usual attributes were in order already.

The encoder now writes the multiprotocol attributes first and every other one by type code. That
includes attributes passed on unrecognized, and the `AS4_PATH` and `AS4_AGGREGATOR` it adds for a
two-octet peer. Two of the same type keep their order.

Only the order on the wire changes. Which routes share an UPDATE, how UPDATEs are split and the size
arithmetic use `encode_attributes`, which is untouched. A list already in order is written as it
stands; one that is not costs one small allocation per UPDATE encoded.

Tests: `message/attribute_order_tests.rs` (exact octets, and a property over every attribute type, in
any order, toward two- and four-octet peers) and `daemon/tests/attribute_order_on_wire.rs` (reflected
IPv4 and IPv6 routes). All but the no-copy check failed with the old encoder.
Of the 42 recorded UPDATEs in `testdata/origination_wire.golden`, one changes, in order only.
