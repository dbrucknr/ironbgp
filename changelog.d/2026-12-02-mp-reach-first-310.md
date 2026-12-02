## 2026-12-02 (pathvector-session, pathvectord: MP_REACH_NLRI / MP_UNREACH_NLRI encoded first — issue #310)

`send_mp_reach_v6` appended `MP_REACH_NLRI` after the other path
attributes, and the UPDATE encoder wrote attributes in the order it was
given, so a reflected IPv6 announcement put `MP_REACH_NLRI` sixth of six.
RFC 7606 §5.1: "The MP_REACH_NLRI or MP_UNREACH_NLRI attribute (if present)
SHALL be encoded as the very first path attribute in an UPDATE message."

The encoder (`encode_path_attributes` in pathvector-session) now writes
`MP_REACH_NLRI` and `MP_UNREACH_NLRI` before every other attribute, whatever
their position in the list, and keeps the other attributes in order; an
`AS4_PATH` or `AS4_AGGREGATOR` it adds for a two-octet peer comes after
them. Every UPDATE the daemon sends goes through that encoder: IPv6
announcements (learned, reflected, originated and the full-table dump),
IPv6 withdrawals and the IPv6 End-of-RIB. `send_mp_reach_v6` also builds its
list with `MP_REACH_NLRI` first, so the message the daemon queues is already
in wire order.

Tests: `src/message/mp_nlri_order_tests.rs` in pathvector-session compares
against hand-written bytes and checks that UPDATEs with `MP_REACH_NLRI` /
`MP_UNREACH_NLRI` after other attributes are still accepted on receipt
(§5.1: "MUST still be prepared to receive these fields in any position");
`prop_mp_reach_is_the_first_attribute_on_the_wire` covers arbitrary
attribute lists at either ASN width. In pathvectord,
`daemon/tests/mp_nlri_first_on_wire.rs` encodes what the reflection, eBGP
(two-octet peer), full-table-dump and End-of-RIB paths queue and reads the
attribute order from the bytes.
