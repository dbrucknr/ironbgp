# RFC Requirements — ironbgp-policy

This crate owns the **policy engine**: condition evaluation, action application, and
term-list execution semantics. It operates on route attributes already parsed into
`ironbgp-types` structs and has no wire protocol knowledge and no RIB state.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started  
**Verified by key:** `test_name` — unit test | `proptest` — property test | `—` — no automated verification

---

## RFC 1997 — BGP Communities Attribute (Policy Layer)

**Owns:** Community match conditions and community mutation actions. The `Community` type
and well-known constants live in `ironbgp-types`; wire encoding lives in
`ironbgp-session`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc1997

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Match condition: route carries a specific community value (`CommunityCondition`) | `src/condition.rs` | ✅ | `test_community_condition`, `prop_added_community_is_matched`, `prop_removed_community_not_matched_if_unique` |
| Match condition: route carries *any* well-known community | — | ❌ | — no such condition. RFC 1997 does not require one; match each well-known value with its own `CommunityCondition`. |
| Action: add community to route (`AddCommunity`) | `src/action.rs` | ✅ | `test_add_community`, `prop_add_community_increases_count_by_one` |
| Action: remove community from route (`RemoveCommunity`) | `src/action.rs` | ✅ | `test_remove_community`, `prop_remove_community_never_increases_count` |
| Action: set (replace) entire community list (`SetCommunities`) | `src/action.rs` | ✅ | `test_set_communities`, `test_set_communities_replaces_well_known_communities`, `prop_set_communities_replaces_all` |

**RFC 8642 (Policy Behavior for Well-Known BGP Communities) — updates RFC
1997.** Checked directly (fetched 2026-07-30) in response to a PR #42 review
comment. RFC 8642 documents that vendor "set community" implementations
diverge on whether well-known communities survive a `set`/`replace`
directive (some strip them like any other community — Junos, Huawei,
Brocade; others preserve specific ones — Cisco IOS XR; OpenBGPD strips
none) and its only normative requirements are: (1) vendors MUST document
which behavior their `set` directive has, and (2) that behavior MUST NOT
change for a community that becomes newly well-known through future
standardization. `SetCommunities::apply()` (`src/action.rs`) replaces the
entire community list unconditionally — well-known communities are **not**
preserved, matching the Junos/Huawei/Brocade model. This satisfies RFC
8642's documentation requirement (stated here) and, since this is a
from-scratch implementation with no prior "set" behavior to regress,
trivially satisfies the stability requirement as well. `AddCommunity`/
`RemoveCommunity` operate on individual values and are unaffected by this
distinction — they only ever touch the community explicitly named.
Regression-guarded by `test_set_communities_replaces_well_known_communities`
(`src/action.rs`), which starts with `NO_EXPORT`/`NO_ADVERTISE` present and
asserts `SetCommunities` strips both — deliberately distinct from
`test_set_communities`, which only exercises ordinary values and would stay
green even if a future change special-cased well-known communities.

---

## RFC 8092 — BGP Large Communities Attribute (Policy Layer)

**Owns:** Large community match conditions and large community mutation actions. The
`LargeCommunity` type lives in `ironbgp-types`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc8092

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Match condition: route carries a specific large community (global:local1:local2) | `src/condition.rs` | ✅ | `test_large_community_condition` |
| Action: add large community to route; adding a value already held changes nothing (§3) | `src/action.rs` | ✅ | `test_add_large_community`, `test_add_large_community_is_idempotent` |
| Action: remove large community from route | `src/action.rs` | ✅ | `test_remove_large_community` |

---

## RFC 7999 — BLACKHOLE Community (Policy Integration)

**Owns:** nothing specific. There is no `BlackholeCondition` type; the generic
`CommunityCondition::new(Community::BLACKHOLE)` matches a route carrying
0xFFFF029A.  
**Boundary:** The `BLACKHOLE` constant and `is_blackhole()` predicate live in
`ironbgp-types`. The daemon detects BLACKHOLE, checks the per-session
authorization of RFC 7999 §3.3 and installs the discard route itself
(`crates/ironbgpd/src/blackhole.rs`, `[[peers]] blackhole_authorized_prefixes`);
it does not use a policy term for this.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc7999

| Requirement | File | Status | Verified by |
|---|---|---|---|
| A policy can match routes carrying BLACKHOLE (0xFFFF029A) | `src/condition.rs` | ✅ | `CommunityCondition` doctest (BLACKHOLE example) |
| §3.2: a speaker receiving BLACKHOLE SHOULD add NO_ADVERTISE or NO_EXPORT | — | ⚠️ | Not automatic in this crate; a policy can do it with `CommunityCondition` + `AddCommunity`. Daemon handling is outside this crate. |

---

## RFC 6811 — BGP Prefix Origin Validation (Policy Layer)

**Owns:** `RoaValidityCondition` (`src/rpki.rs`), which matches a route whose
validation state equals a target.  
**Boundary:** The VRP table and the RTR protocol are in `ironbgp-rpki`. The
daemon installs a reject-`Invalid` import term when `[daemon.rpki]
reject_invalid` is set (`crates/ironbgpd/src/daemon/peering.rs`,
`install_rov_import_term`) and chooses the `local_as` it passes.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6811

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §2 states: Valid, Invalid, NotFound, from Covered/Matched VRPs | `src/rpki.rs` | ✅ | `matches_when_roa_confirms_target_validity`, `matches_invalid_on_wrong_origin_asn`, `uncovered_prefix_is_not_found_not_invalid` |
| §2 Route Origin ASN: final `AS_SET` → "NONE", never Matched but still Covered | `src/rpki.rs` | ✅ | `terminal_as_set_origin_none_is_invalid_when_covered_by_a_roa`, `terminal_as_set_origin_none_is_not_found_when_uncovered` |
| §2 Route Origin ASN: empty `AS_PATH` → the speaker's own AS | `src/rpki.rs` | ✅ | `empty_as_path_validates_against_local_as_not_never_matching`, `empty_as_path_uncovered_prefix_is_not_found_and_never_panics` |
| §2 Route Origin ASN: final confederation segment → the speaker's own AS | `src/rpki.rs` | ⚠️ | Uses `AsPath::origin_as(local_as)` (`ironbgp-types`); no test in this crate ends a path in a confederation segment. Which AS is "own" in a confederation is the caller's choice (RFC 8481 §4 requires configuration to say when it is ambiguous). The egress caller (RFC 8893, `ironbgpd` ADR-090) passes the confederation identifier, and `ironbgpd`'s `egress_validation_judges_the_origin_a_confederation_sends` ends paths in a confederation segment. |
| §3: "MUST provide the ability to match and set the validation state" | `src/rpki.rs` | ⚠️ | Match: yes, through a `Policy` (`end_to_end_through_policy_invalid_rejected_others_fall_to_default`, `matches_via_term_evaluate_not_just_direct_condition_call`). Set: no action stores a validation state on the route. |

---

## RFC 9234 — Route Leak Prevention Using Roles in UPDATE and OPEN Messages

**Owns:** `OtcLeakCondition` (RFC 9234 §5 ingress leak detection),
`OtcPropagationCondition` (§6 egress block), and `SetOtc` (§5/§6 attach-if-absent,
used at both the ingress and egress call sites with different ASN arguments) — all
in `src/otc.rs`.  
**Boundary:** OTC wire encode/decode and role-pair OPEN validation are in
`ironbgp-session`. OTC storage on `Route<A>` is in `ironbgp-rib`. Deciding
*which* peers get these terms installed, and with what `session_role`/ASN
arguments, is in `ironbgpd`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc9234

All three types are keyed off `session_role` — the role the local speaker plays on
a given session (configured per peer, not per-AS). `session_role` describes *our*
role; the peer's implied role is always the complement. RFC 9234's own rule text is
phrased in terms of the peer's role ("route from Customer", "advertised to
Provider") — every doc comment in `src/otc.rs` translates that into `session_role`
explicitly, since getting this backwards silently inverts the whole leak-prevention
mechanism (caught and corrected during this feature's own development — see
`src/otc.rs`'s module doc comment).

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Ingress leak detection: `session_role` Provider/RouteServer + OTC present → leak | `src/otc.rs` | ✅ | `provider_role_with_otc_present_is_a_leak_regardless_of_value`, `route_server_role_with_otc_present_is_a_leak` |
| Ingress leak detection: `session_role` Peer + OTC present with wrong ASN → leak | `src/otc.rs` | ✅ | `peer_role_with_wrong_otc_asn_is_a_leak`, `peer_role_with_matching_otc_asn_is_not_a_leak` |
| OTC absent, or `session_role` Customer/RsClient with OTC present, never flagged as a leak | `src/otc.rs` | ✅ | `provider_or_route_server_role_without_otc_is_not_a_leak`, `peer_role_without_otc_is_not_a_leak`, `customer_and_rs_client_roles_with_otc_present_are_not_flagged` |
| Egress block: route already carrying OTC matches `OtcPropagationCondition` | `src/otc.rs` | ✅ | `propagation_condition_matches_iff_otc_present` |
| `SetOtc` attaches when absent, is idempotent (never overwrites an existing value) | `src/otc.rs` | ✅ | `set_otc_attaches_when_absent`, `set_otc_is_idempotent_never_overwrites_existing_value` |
| End-to-end through a `Policy`: ingress reject/attach, egress block/attach | `src/otc.rs` | ✅ | `ingress_policy_rejects_leak_accepts_and_attaches_otherwise`, `ingress_policy_attaches_peer_asn_when_session_role_is_customer`, `egress_policy_blocks_propagation_to_provider_when_otc_already_set`, `egress_policy_attaches_local_asn_when_session_role_is_provider` |
| Generic over any `BgpRoute` impl — works for IPv6 routes, not just the IPv4 `TestRoute` | `src/otc.rs` | ✅ | `v6_leak_detection_and_attach_work_identically` |
