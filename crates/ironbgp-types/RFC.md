# RFC Requirements — ironbgp-types

This crate owns the **type-system layer**: BGP wire types, named constants, and encoding
primitives. It has no protocol logic, no session state, and no RIB. Every other crate in
the workspace depends on it; it depends on nothing within the workspace.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started  
**Verified by key:** `test_name` — unit test | `proptest` — property test | `—` — no automated verification

---

## RFC 4271 §5 — Path Attribute Types

**Owns:** The Rust structs for each well-known and optional BGP path attribute, their
ordering (`Origin`, `LocalPref`, `Med`) and named constants.  
**Not owned — raw representations:** the constructors do not validate. `AsPath` accepts
empty segments, segments longer than 255 ASNs and AS 0; `NextHop` accepts any address
pairing; `Asn` accepts any `u32`. Context-dependent rules (local AS, peer type, negotiated
capabilities) are checked by the consumers named in each boundary below; the README's
"Representations, not validators" section lists them.  
**Boundary:** Wire encoding/decoding and attribute length/flag checks live in
`ironbgp-session` — tests cited below as *session* are in
`crates/ironbgp-session/src/message/update.rs`. Best-path comparison logic that uses these
types lives in `ironbgp-rib`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4271#section-5

| Requirement | File | Status | Verified by |
|---|---|---|---|
| ORIGIN (type 1): IGP=0, EGP=1, INCOMPLETE=2 | `src/attr.rs` | ✅ | `test_origin_values`, `test_origin_from_u8`, `test_origin_ordering` |
| AS_PATH (type 2): AS_SET and AS_SEQUENCE segments; path length | `src/aspath.rs` | ✅ | `test_aspath_from_sequence`, `test_aspath_display_mixed`; session `test_as_path_with_set_roundtrip` |
| §4.3: a segment's length field is one octet (at most 255 ASNs) and a zero-length segment is malformed (RFC 7606 §7.2) | `src/aspath.rs` | ⚠️ | Not enforced by `AsPath::from_segments` / `from_sequence`, which accept both shapes. The session encoder splits an over-long segment and skips an empty one (`encode_as_path_segments`; `ironbgp-session` `oversized_sequence_splits_into_255_asn_segments_at_both_widths`, `exactly_255_is_unsplit_and_empty_segments_are_skipped`, `prop_long_sequences_split_at_255_and_roundtrip`); the decoder rejects a zero-length segment. |
| AS_PATH prepend inserts own ASN at front of first AS_SEQUENCE | `src/aspath.rs` | ✅ | `test_aspath_prepend_to_sequence` |
| AS_PATH prepend creates new AS_SEQUENCE when first segment is AS_SET | `src/aspath.rs` | ✅ | `test_aspath_prepend_to_set_creates_new_segment` |
| AS_PATH prepend creates new AS_SEQUENCE when existing sequence is full (255 entries) | `src/aspath.rs` | ✅ | `test_aspath_prepend_overflow_creates_new_segment` |
| NEXT_HOP (type 3): IPv4 and IPv6 variants | `src/attr.rs` | ✅ | `test_next_hop_v4`, `test_next_hop_v6`; session `test_next_hop_too_short_is_treat_as_withdraw` |
| MULTI_EXIT_DISC / MED (type 4): optional non-transitive u32 | `src/attr.rs` | ✅ | `test_med_ordering`; session `rfc7606_attribute_tests::rfc7606_7_a_malformed_length_is_treat_as_withdraw` (RFC 7606 §7.4) |
| LOCAL_PREF (type 5): higher preferred (§5.1.5). `LocalPref::DEFAULT` = 100 is a convention, not an RFC 4271 value; `ironbgp-rib` applies it to a route without the attribute | `src/attr.rs` | ✅ | `test_local_pref_ordering`, `test_local_pref_default`; session `test_local_pref_too_short_is_treat_as_withdraw`; `ironbgp-rib` `test_select_best_missing_local_pref_treated_as_100` |
| ATOMIC_AGGREGATE (type 6): flag-only attribute | `src/attr.rs` | ✅ | `test_atomic_aggregate_display`; session `test_atomic_aggregate_and_aggregator_roundtrip` |
| AGGREGATOR (type 7): optional transitive ASN + IPv4 router-id | `src/attr.rs` | ✅ | `test_aggregator_new`, `test_aggregator_display`; session `test_aggregator_too_short_is_attribute_discard` |
| `UnknownAttribute { type_code, value }`: opaque storage shape for an unrecognized transitive optional attribute, so `ironbgp-rib` can preserve one without depending on `ironbgp-session`'s wire-level `PathAttribute` type | `src/attr.rs` | ✅ | Fixed 2026-08-03 (`feature/rfc4271-unrecognized-transitive-attribute-storage`). `test_unknown_attribute_new`, `test_unknown_attribute_equality` |

---

## RFC 6793 — BGP Support for Four-Octet AS Numbers

**Owns:** The `Asn` type as a 32-bit value; the `AS_TRANS` constant.  
**Boundary:** FourByteAsn capability negotiation and AS_TRANS substitution in the `my_as`
field live in `ironbgp-session`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6793

| Requirement | File | Status | Verified by |
|---|---|---|---|
| `Asn` stored as 32-bit value | `src/asn.rs` | ✅ | `test_asn_new_and_value`, `test_asn_is_four_byte` |
| `AS_TRANS` (23456) is a named constant | `src/asn.rs` | ✅ | `test_asn_is_trans` |
| §4.2.3: `AsPath::reconstruct_with_as4_path` — N<M ignores `AS4_PATH`; otherwise take N−M leading ASNs (sets count 1, confed 0), split a straddling sequence, keep leading/adjacent confed segments, ignore confed in `AS4_PATH` | `src/aspath.rs` | ✅ | `reconstruct_*`, `has_non_mappable_asn_inspects_every_segment_type` |
| §§3, 4.2.2: the `AS4_PATH` to send excludes confederation segments and exists only when a non-mappable ASN remains — enforced by `As4Path`'s only constructor, used by `downgrade_for_two_byte_peer` (issue #109: the helper returned a copy of the whole path) | `src/aspath.rs` | ✅ | `as4_path_excludes_confed_segments_but_as_path_keeps_them`, `as4_path_excludes_confed_set`, `confed_only_path_has_no_as4_path`, `non_mappable_asn_only_in_confed_segment_has_no_as4_path`, `prop_downgrade_for_two_byte_peer` |

---

## RFC 7607 — Codification of AS 0 Processing

**Owns:** The vocabulary: `Asn::ZERO` (a representable value, which ROAs need)
and `SpeakerAsn`, the non-zero AS number a BGP speaker may claim or accept.  
**Boundary:** Enforcement lives in `ironbgp-session` (receive) and
`ironbgpd` (configuration, send). `Asn` and `AsPath` accept 0 on purpose.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc7607

| Requirement | File | Status | Verified by |
|---|---|---|---|
| AS 0 cannot become a speaker identity | `src/asn.rs` `SpeakerAsn` | ✅ | `speaker_asn_excludes_only_zero` |

---

## RFC 9774 — Deprecation of AS_SET and AS_CONFED_SET

**Owns:** Recognising set segments: `AsPathSegment::is_set`,
`AsPath::contains_as_set`.  
**Boundary:** `Set` and `ConfedSet` remain representable so historical data and
offending messages can be decoded and inspected. The rule is enforced by
`ironbgp-session` (receive) and `ironbgpd` (receive gate, send). RFC 9774 §3
makes both rules a default — "Unless explicitly configured by a network operator to do
otherwise" — and ironbgp has no such override, so they always apply.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc9774

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Either set type is recognised wherever it sits in a path | `src/aspath.rs` | ✅ | doctest on `contains_as_set`, and the enforcement tests in the other two crates |

---

## RFC 1930 / RFC 6996 / RFC 7300 — Private Range, 2-Byte

**Owns:** Recognition of the 2-byte private ASN range.  
**Note:** RFC 1930 named 64512–65535. RFC 6996 §5 gives the current range,
64512–65534, and RFC 7300 reserves 65535 separately.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6996

| Requirement | File | Status | Verified by |
|---|---|---|---|
| 2-byte private ASN range 64512–65534 recognised by `is_private()` | `src/asn.rs` | ✅ | `test_asn_is_private` |

---

## RFC 5398 — AS Numbers for Documentation

**Owns:** Nothing yet.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc5398

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §4: 64496–64511 and 65536–65551 are reserved for documentation | `src/asn.rs` | ❌ | Not recognised. `Asn::PUBLIC_MAX` (64511) is only the threshold below the private range, not "the last publicly assignable ASN"; this crate has no allocation-status check. |

---

## RFC 6996 — AS Reservation for Private Use (4-Byte Range)

**Owns:** Recognition of the 4-byte private ASN range.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6996

| Requirement | File | Status | Verified by |
|---|---|---|---|
| 4-byte private ASN range 4200000000–4294967294 recognised by `is_private()` | `src/asn.rs` | ✅ | `test_asn_is_private` |

---

## RFC 5065 — AS Confederations for BGP

**Owns:** Confederation segment types, the `strip_confed_segments()` helper,
`AsPath::prepend_confed()` (§4.1(b) Member-AS-to-Member-AS prepend), and
`PeerType::ConfedMember`.  
**Boundary:** Confederation segment stripping before eBGP advertisement, the
strip-then-prepend ordering, and best-path preference are enforced in
`ironbgp-rib`. Config schema, session classification, and import-side §5
error handling are in `ironbgp-session`/`ironbgpd`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc5065

| Requirement | File | Status | Verified by |
|---|---|---|---|
| AS_CONFED_SEQUENCE (segment type 3) and AS_CONFED_SET (segment type 4) defined | `src/aspath.rs` | ✅ | `test_segment_display_confed_sequence`, `test_segment_display_confed_set`, `test_as_path_confed_segments_roundtrip` |
| `AsPath::strip_confed_segments()` removes all confederation segments | `src/aspath.rs` | ✅ | `test_strip_confed_segments_removes_confed_sequence_and_set`, `test_strip_confed_segments_preserves_sequence_and_set`, `test_strip_confed_segments_all_confed_yields_empty`, `test_strip_confed_segments_empty_path_stays_empty`, `test_strip_confed_segments_does_not_mutate_original`, `test_strip_confed_segments_preserves_segment_order` |
| §4.1(b): `AsPath::prepend_confed()` prepends into a leading `ConfedSequence`, or creates one | `src/aspath.rs` | ✅ | `test_prepend_confed_to_empty`, `test_prepend_confed_extends_existing_leading_confed_sequence`, `test_prepend_confed_to_non_confed_sequence_creates_new_segment`, `test_prepend_confed_overflow_creates_new_segment` |
| `PeerType::ConfedMember` — a fellow confederation Member-AS, distinct from `Internal`/`External`/`Local` | `src/peer_type.rs` | ✅ | `test_peer_type_display`, `test_peer_type_equality` |

Shipped 2026-08-04 (`feature/rfc5065-confederation-member-support`). See
`crates/ironbgp-rib/RFC.md`, `crates/ironbgp-session/RFC.md`, and `crates/ironbgpd/RFC.md`
for the RIB-layer, session-classification, and daemon-config/import-side
halves of this work.

---

## RFC 1997 — BGP Communities Attribute

**Owns:** The `Community` type, well-known community constants, and the `is_well_known()` predicate.  
**Boundary:** Wire encoding in `ironbgp-session`. Policy match/action logic in `ironbgp-policy`. BLACKHOLE constant details in RFC 7999 section below.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc1997

| Requirement | File | Status | Verified by |
|---|---|---|---|
| COMMUNITY (type 8): 32-bit value written as `high:low` | `src/community.rs` | ✅ | `test_community_new`, `test_community_from_parts_roundtrip`, `test_community_display` |
| Well-known community NO_EXPORT (0xFFFFFF01) — value + `is_no_export()` predicate | `src/community.rs` | ✅ | `test_community_well_known_no_export` |
| Well-known community NO_ADVERTISE (0xFFFFFF02) — value + `is_no_advertise()` predicate | `src/community.rs` | ✅ | `test_community_well_known_no_advertise` |
| Well-known community NO_EXPORT_SUBCONFED (0xFFFFFF03) — value + predicate | `src/community.rs` | ✅ | `test_community_well_known_no_export_subconfed` |
| Operator-assigned values do not collide with well-known range | `src/community.rs` | ✅ | `test_community_operator_not_well_known` |
| `is_well_known()` = membership of the reserved `0xFFFF0000`–`0xFFFFFFFF` range only. It is `true` for values the IANA registry lists as unassigned and for assigned values ironbgp does not act on (e.g. `GRACEFUL_SHUTDOWN`, `NOPEER`); the other reserved range, `0x00000000`–`0x0000FFFF`, is not covered | `src/community.rs` | ⚠️ | `prop_community_is_well_known_iff_high_is_ffff` (proves the range test, nothing more) |
| **RFC 1997's mandated behavior** for these three values — "MUST NOT be advertised outside a BGP confederation boundary" (NO_EXPORT), "MUST NOT be advertised to other BGP peers" (NO_ADVERTISE), "MUST NOT be advertised to external BGP peers" (NO_EXPORT_SUBCONFED) | `crates/ironbgpd/src/outbound.rs`, `crates/ironbgp-rib/src/outbound.rs` | ✅ | Fixed 2026-07-30 (`fix/rfc1997-well-known-community-enforcement`). `ironbgp_rib::outbound::is_export_suppressed()` gates `propagate_prefix`/`propagate_prefix_v6` in `ironbgpd`; see that crate's `RFC.md` for the full writeup. |

**Resolved gap (found 2026-07-16 by `RFC_AUDIT.md`, fixed 2026-07-30):** this
crate correctly defines and can detect the three well-known community
values; the propagation restriction they carry is now enforced downstream
in `ironbgpd`'s outbound pipeline (see above).

---

## RFC 4360 — BGP Extended Communities Attribute

**Owns:** The `ExtendedCommunity` type (8-byte typed value), type byte layout, and Route
Target / Route Origin subtype constructors.  
**Boundary:** Wire encoding in `ironbgp-session`. The §6 propagation rule in `ironbgpd`'s
outbound pipeline.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4360

| Requirement | File | Status | Verified by |
|---|---|---|---|
| EXTENDED_COMMUNITIES (type 16): list of 8-byte typed communities | `src/community.rs` | ✅ | `test_extended_community_bytes_roundtrip`, `test_extended_community_display` |
| §2: transitivity is the T bit (bit 6) of the type byte | `src/community.rs` | ✅ | `test_extended_community_non_transitive` |
| §2: the I bit (bit 7) selects an IANA allocation policy; it does not mean "private use" | `src/community.rs` | ✅ | Documentation only — no accessor interprets the I bit. |
| §2 / RFC 7153 §1: regular types have no sub-type and a 7-byte value; extended types have a sub-type and a 6-byte value | `src/community.rs` | ⚠️ | All 8 bytes are stored losslessly (`test_extended_community_bytes_roundtrip`), but `type_low()` and `value()` assume the extended layout; there is no class-aware accessor. |
| Route Target subtype (type 0x00/0x01/0x02, subtype 0x02) byte layout | `src/community.rs` | ✅ | `test_extended_community_route_target_as2`, `test_extended_community_route_target_as4` |
| Route Origin subtype byte layout | `src/community.rs` | ✅ | `test_extended_community_route_origin_as2` |
| §6: a non-transitive extended community "SHOULD be removed" before the route crosses an AS boundary, and "SHOULD NOT be removed" across a confederation boundary. Removed toward `External` peers, including from a confederation member to a peer outside the confederation; kept toward `ConfedMember` and iBGP peers. Applied after export policy, when the wire attributes are built; an empty result leaves the attribute off | `crates/ironbgpd/src/egress.rs` (`advertisable_extended_communities`), `crates/ironbgpd/src/outbound.rs` | ✅ | Fixed 2026-12-13 (issue #549); before then every extended community went to every peer. `outbound_extended_community_tests.rs`: `non_transitive_extended_communities_stop_at_an_as_boundary_on_the_wire`, `the_mixed_set_reaches_an_external_peer_as_these_octets`, `a_non_transitive_community_added_by_export_policy_is_removed_too`, `only_transitive_extended_communities_leave_the_as` (proptest) |

---

## RFC 6811 / RFC 8481 / RFC 8893 — Route Origin ASN

**Owns:** `AsPath::origin_as(local_as)`, the RFC 6811 §2 Route Origin ASN of a path.  
**Boundary:** Choosing `local_as` and the path is the caller's job: RFC 8481 §4 requires
the configured AS (operator-selectable under confederation or AS migration) for
redistributed routes, and RFC 8893 requires the *effective* origin AS of the path as it
will be sent for egress validation. Validation itself lives in `ironbgp-rpki` and
`ironbgpd`. This helper's tests do not show that each call site passes the right AS.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6811

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §2: origin from the final segment — rightmost ASN of an `AS_SEQUENCE`; the local AS for a confederation-final or empty path; NONE for an `AS_SET` | `src/aspath.rs` | ✅ | `test_aspath_origin_as`, `test_aspath_origin_as_confed_sequence_final_substitutes_local_as`, `test_aspath_origin_as_confed_set_final_substitutes_local_as`, `test_aspath_origin_as_set_final_is_none` |

---

## RFC 8092 — BGP Large Communities Attribute

**Owns:** The `LargeCommunity` type (12-byte value: global-admin:local-data-1:local-data-2) and the `LargeCommunities` set.  
**Boundary:** Wire encoding in `ironbgp-session`. Policy match/action in `ironbgp-policy`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc8092

| Requirement | File | Status | Verified by |
|---|---|---|---|
| LARGE_COMMUNITY (type 32): 12-byte value, `global:local1:local2` display | `src/community.rs` | ✅ | `test_large_community_new`, `test_large_community_bytes_roundtrip`, `test_large_community_display` |
| §3: a route's large communities hold no duplicate value (`LargeCommunities`) | `src/community/large_set.rs` | ✅ | `holds_first_occurrences_however_built`, `repeats_are_dropped_either_side_of_the_scan_limit` |

---

## RFC 7999 — BLACKHOLE Community

**Owns:** The `BLACKHOLE` constant (0xFFFF029A) and the `is_blackhole()` predicate.  
**Boundary:** The discard action on BLACKHOLE routes is wired in `ironbgpd`. The policy
integration point (using `is_blackhole()` as a condition) is in `ironbgp-policy`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc7999

| Requirement | File | Status | Verified by |
|---|---|---|---|
| BLACKHOLE community value 0xFFFF029A defined as a named constant | `src/community.rs` | ✅ | `test_community_blackhole` |
| `is_blackhole()` returns true only for 0xFFFF029A | `src/community.rs` | ✅ | `test_community_blackhole` |

---

## RFC 4760 — Multiprotocol Extensions for BGP-4 (AFI/SAFI Registry)

**Owns:** The `Afi`, `Safi`, and `AfiSafi` constant registry; the IPv6 `NextHop` variant
including the link-local address form.  
**Boundary:** MP_REACH_NLRI / MP_UNREACH_NLRI wire encoding lives in `ironbgp-session`.
Daemon processing of multiprotocol routes lives in `ironbgpd`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4760

| Requirement | File | Status | Verified by |
|---|---|---|---|
| AFI and SAFI type registry (IPv4, IPv6, L2VPN, and well-known SAFIs) | `src/afi.rs` | ✅ | `test_afi_constants`, `test_safi_constants`, `test_afisafi_constants` |
| IPv6 next-hop may carry both global unicast and link-local addresses | `src/attr.rs` | ✅ | `test_next_hop_v6_with_link_local`, `test_mp_reach_ipv6_link_local_roundtrip` |

---

## RFC 3107, RFC 4364, RFC 4761, RFC 7432, RFC 5575 — SAFI Constants (Encoding Deferred)

**Owns:** SAFI constant definitions for MPLS, VPN, VPLS, EVPN, and FlowSpec address families.  
**Boundary:** NLRI encoding for these address families is deferred to `ironbgp-session`.  
**Datatracker:** RFC 3107: https://datatracker.ietf.org/doc/html/rfc3107 | RFC 4364: https://datatracker.ietf.org/doc/html/rfc4364

| Requirement | File | Status | Verified by |
|---|---|---|---|
| `Safi::MPLS_LABELED` (value 4) — RFC 3107 | `src/afi.rs` | ✅ | `test_safi_constants` |
| `Safi::MPLS_VPN` (value 128) — RFC 4364 | `src/afi.rs` | ✅ | `test_safi_constants` |
| `Safi::VPLS` (value 65) and `Afi::L2VPN` (25) — RFC 4761 | `src/afi.rs` | ✅ | `test_safi_constants`, `test_afi_constants` |
| `Safi::EVPN` (value 70) and `Afi::L2VPN` (25) — RFC 7432 | `src/afi.rs` | ✅ | `test_safi_constants`, `test_afi_constants` |
| `Safi::FLOW_SPEC` (value 133) — RFC 5575 | `src/afi.rs` | ✅ | `test_safi_constants` |

**Deferred:** Route Distinguisher type (RFC 4364) — struct and parsing not yet defined.
MPLS label stack, VPN-IPv4, VPLS, EVPN route type, and FlowSpec component encoding all
deferred to `ironbgp-session` when those address families are implemented.
