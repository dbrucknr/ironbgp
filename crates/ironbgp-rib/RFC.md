# RFC Requirements — ironbgp-rib

This crate owns the **routing information base**: Adj-RIB-In, Loc-RIB, Adj-RIB-Out data
structures, the best-path decision process, and outbound route preparation. It has no
wire protocol knowledge and no network I/O.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started  
**Verified by key:** `test_name` — unit test | `proptest` — property test | `—` — no automated verification

---

## RFC 4271 §4.3 / RFC 4760 §5 — Prefix identity in the RIBs

**Owns:** Which NLRI values name the same destination, for every RIB lookup, replacement
and withdrawal.  
**Boundary:** The wire decoders in `ironbgp-session` already zero the padding bits;
this requirement covers every other way an `Nlri` can be built (embedded callers, the
management API).  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4271#section-4.3

RFC 4271 §4.3 says of the bits that pad a prefix to an octet boundary that "the value of
[the] trailing bits is irrelevant" (Withdrawn Routes and NLRI alike), and RFC 4760 §5
repeats it for `MP_REACH_NLRI`/`MP_UNREACH_NLRI`. RFC 7606 and RFC 7911 do not change
that sentence (RFC 7911 adds a Path Identifier, which this project does not implement).

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Any spelling of a prefix names one entry in `LocRib`, `AdjRibIn`, `AdjRibOut` (insert, replace, lookup, withdraw, split-horizon eviction, peer teardown), IPv4 and IPv6 | `src/canonical.rs` | ✅ | `tests/canonical_prefix.rs`; `canonical::tests` (every length of both families) |
| Point lookups (`len`, `best`, `candidates`) agree with the walks and the longest-prefix match (`best_routes`, `longest_match`) after any operation sequence | `src/loc_rib.rs`, `src/best_table.rs` | ✅ | proptests: `prop_loc_rib_hash_and_tree_views_agree_v4` / `_v6`, `prop_adj_ribs_key_on_the_destination_v4` / `_v6` |

---

## RFC 4271 §9.1 — Decision Process (Best-Path Selection)

**Owns:** The comparison of competing routes in Loc-RIB: §9.1.2 resolvability through a
`NextHopOracle`, and the §9.1.2.2 tie-breakers (a)–(g). The step numbers below are this
crate's own (see the table on `best_path::select_best`); the RFC clause is given in each row.  
**Boundary:** Path attribute type definitions live in `ironbgp-types`. Import policy
lives in `ironbgp-policy` and is applied by the caller. §9.1.1's degree of preference for
routes from external peers, §9.1.2's AS-loop exclusion, mandatory-attribute checks and the
RFC 4271 §5.1.5 rule to ignore `LOCAL_PREF` from external peers are the caller's job too —
see "Caller contract" in `README.md`; `ironbgpd` does them.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4271#section-9.1

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Step 1 (§9.1.2): exclude a route whose `NEXT_HOP` "is not resolvable, or ... would become unresolvable if the route was installed" — asked of the oracle per candidate prefix (`NextHopOracle::is_resolvable_for`). A route with no `NEXT_HOP` is not checked (caller contract, `README.md`) | `src/best_path.rs` (`select_best_among`), `src/oracle.rs` | ✅ | `oracle_tests::{test_unreachable_next_hop_excluded_from_selection, test_all_unreachable_returns_none, test_selection_asks_the_oracle_about_the_candidates_own_prefix}`; daemon integration: `test_on_fib_change_withdraws_when_next_hop_goes_down` |
| Step 2 (§9.1.1, §9.1.2): prefer the highest degree of preference, read from `Route::local_pref`. An absent value counts as 100 (`LocalPref::DEFAULT`), a common convention, not an RFC rule. For routes from external peers the RFC has the degree computed by local policy (§9.1.1), so the caller sets the field | `src/best_path.rs` | ✅ | `test_select_best_prefers_higher_local_pref`, `test_select_best_missing_local_pref_treated_as_100`, proptests: `prop_select_best_winner_has_highest_local_pref`, `prop_select_best_missing_local_pref_treated_as_100` |
| Step 3: prefer locally originated routes (`PeerType::Local` beats eBGP beats iBGP). Local policy, not an RFC 4271 step | `src/best_path.rs` | ✅ | `test_locally_originated_beats_ebgp`, `test_locally_originated_beats_ibgp`, `test_local_pref_still_overrides_local_origin`, proptest: `prop_select_best_locally_originated_beats_peer_learned` |
| Step 4 (§9.1.2.2 (a)): shortest AS_PATH; an AS_SET counts as 1, confederation segments as 0 (`AsPath::path_length` in `ironbgp-types`) | `src/best_path.rs` | ✅ | `test_select_best_prefers_shorter_as_path`, proptest: `prop_select_best_winner_has_shortest_as_path`; counting: `ironbgp-types` `test_aspath_path_length_confed_counts_as_zero` |
| Step 5 (§9.1.2.2 (b)): lowest ORIGIN (IGP < EGP < INCOMPLETE) | `src/best_path.rs` | ✅ | `test_select_best_prefers_lower_origin`, proptest: `prop_select_best_winner_has_lowest_origin` |
| Step 6 (§9.1.2.2 (c)): lowest MED, compared only within one neighboring AS; a missing MED counts as 0. The neighboring AS (`neighbor_as`) is the leftmost AS of the first non-confederation segment if that is an `AS_SEQUENCE`, otherwise the local AS: an empty path or an aggregate beginning with an `AS_SET` (§9.1.2.2 (c): "it is the local AS"), or a confederation-only path (RFC 5065 §5.3 (1)) | `src/best_path.rs` | ✅ | `test_select_best_prefers_lower_med`, `test_select_best_missing_med_treated_as_zero`, `test_med_compared_within_same_neighboring_as`, `test_med_ignored_for_different_neighboring_as`, proptest: `prop_select_best_winner_has_lowest_med`; local AS (#70): `tests/decision_process.rs` `empty_ibgp_paths_compare_med_before_identifier`, `confed_only_paths_compare_med_before_identifier`, `empty_and_confed_only_paths_share_the_local_as`, `aggregates_beginning_with_as_set_share_the_local_as`, `set_then_sequence_is_from_the_local_as`, `local_as_routes_do_not_compare_med_with_another_neighbor_as`, `med_elimination_of_a_costless_route_keeps_the_cost_step`; model: `select_best_matches_the_rfc_model`, `select_best_with_oracle_matches_the_rfc_model` |
| Step 7 (§9.1.2.2 (d)): prefer eBGP over iBGP; a confederation member ties with iBGP (RFC 5065 §5.3). Ranked together with step 3 by `peer_type_rank` | `src/best_path.rs` | ✅ | `test_select_best_prefers_ebgp_over_ibgp`, `test_two_ebgp_routes_fall_through_to_tiebreak`, proptest: `prop_select_best_ebgp_beats_ibgp` |
| Step 8 (§9.1.2.2 (e)): lowest interior cost to `NEXT_HOP`, from the oracle; skipped for the whole set when any route still under consideration has no known cost | `src/best_path.rs` | ✅ | `oracle_tests::{test_step8_lower_igp_metric_preferred, test_step8_skipped_when_oracle_returns_none}`, `cost_step_tests::{unknown_cost_among_contenders_skips_the_cost_step_for_all, unknown_cost_of_an_eliminated_route_does_not_skip_the_cost_step, known_costs_still_decide_at_step_8, prop_selection_is_order_independent_with_mixed_costs}`; daemon integration: `test_on_fib_change_reannounces_when_next_hop_recovers` |
| No other criterion between (e) and (f): when a route was received does not count (§9.1.2.2, "The criteria MUST be applied in the order specified"; #73, ADR-108). RFC 5004 §3, which keeps the *current* best of two external paths, is optional and not implemented | `src/best_path.rs` | ✅ | `tests/decision_process.rs` `the_lower_identifier_wins_whichever_route_came_first`, `the_best_route_announced_again_as_an_equal_stays_best`, `parallel_ebgp_sessions_compare_address`, and the reference model |
| Step 10: (f) Prefer route from peer with lowest BGP Identifier (router-id), compared as unsigned 32-bit integers (§6.8); `ORIGINATOR_ID` substitutes on reflected routes (RFC 4456 §9, see below); an unknown identifier ranks after every known one (keeps the order transitive) | `src/best_path.rs`, `src/route.rs` (`EffectiveRouterId`) | ✅ | `test_select_best_bgp_identifier_overrides_peer_ip_tiebreak`, `test_select_best_falls_back_to_peer_ip_when_bgp_identifier_unknown`, `test_select_best_known_bgp_identifier_beats_unknown`, `reflection_tests::unknown_identifier_ranks_after_every_known_identifier_transitively`, `route::tests::effective_router_id_orders_as_unsigned_32_bit_integers`, proptests: `prop_select_best_lower_bgp_identifier_wins_on_full_tie`, `prop_prefer_is_a_strict_total_order` |
| Step 11: (g) Prefer route from peer with lowest peer address (final tie-breaker) | `src/best_path.rs` | ✅ | `test_select_best_tiebreak_lower_peer_ip`, proptest: `prop_select_best_lower_peer_ip_wins_on_full_tie` |

**Platform note:** This crate supplies only `NextHopOracle` and the no-op
`AlwaysReachable`. In `ironbgpd`, steps 1 and 8 are active on Linux, where
`daemon/bootstrap.rs` replaces the default with `DaemonOracle` (`crates/ironbgpd/src/fib.rs`,
wrapping the `ironbgp-sys` kernel oracle over the `KernelFib` snapshot). Elsewhere
(macOS development builds) `AlwaysReachable` stays — step 1 never filters, step 8 is
skipped. This is intentional: an empty snapshot there would mark every next-hop
unreachable and drop all peer routes from best-path selection.

---

## RFC 4271 §9.2 — Update-Send Process (RIB Structures)

**Owns:** Adj-RIB-In, Loc-RIB, and Adj-RIB-Out data structures. `AdjRibOut` builds the
set of routes to advertise to each peer after best-path selection and export policy.  
**Boundary:** The Update-Send Process that actually serialises and enqueues BGP UPDATE
messages lives in `ironbgpd`. Export policy filtering lives in `ironbgp-policy`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4271#section-9.2

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Adj-RIB-In: per-peer table of the routes the caller stores for that peer (`ironbgpd` stores them before import policy) | `src/adj_rib_in.rs` | ✅ | `adj_rib_in::tests::{test_adj_rib_in_insert_and_get, test_adj_rib_in_insert_returns_old, test_adj_rib_in_withdraw}` |
| Loc-RIB: every candidate per prefix, one per peer, and the selected best | `src/loc_rib.rs` | ✅ | `loc_rib::tests::{test_loc_rib_best_path_selects_higher_local_pref, test_loc_rib_best_updated_on_insert, test_loc_rib_same_peer_update_replaces_candidate, test_loc_rib_withdraw_peer_promotes_remaining_candidate}` |
| Adj-RIB-Out: per-peer table of routes after export policy (export policy itself is applied by the caller); iBGP split horizon and confederation stripping on insert | `src/adj_rib_out.rs` | ✅ | `adj_rib_out::tests::{test_adj_rib_out_insert_and_get, test_adj_rib_out_withdraw, test_ibgp_route_not_advertised_to_ibgp_peer, test_ibgp_split_horizon_evicts_previously_stored_route}` |
| A change of best path is reported as a `BestPathChange` (`Announced` / `Withdrawn` / `Unchanged`). Applying it to each peer's Adj-RIB-Out and sending UPDATEs is `ironbgpd`'s job | `src/loc_rib.rs` | ✅ | `loc_rib::tests::{test_withdraw_sole_candidate_is_withdrawn, test_withdraw_winning_candidate_announces_new_best, test_withdraw_peer_returns_withdrawn_for_sole_owner}`, proptest: `prop_loc_rib_change_stream_replays_to_best_table` |
| A consistent point-in-time copy of the RIBs: `LocRib` and `AdjRibIn` are `Clone`, and routes are shared copy-on-write, so later changes do not show through a held clone (there is no separate snapshot type) | `src/loc_rib.rs`, `src/adj_rib_in.rs` | ✅ | `adj_rib_in::tests::a_held_clone_is_unchanged_by_later_mutations` |
| §9.1.2 "Unresolvable routes SHALL be removed from the Loc-RIB and the routing table" — including when a replacement UPDATE (§9 implicit withdrawal) makes the last feasible candidate unresolvable: `BestPathChange::Withdrawn` | `src/loc_rib.rs` (`BestTransition`) | ✅ | `test_insert_replacing_sole_best_with_unresolvable_next_hop_is_withdrawn` (+ `_v6`), `test_insert_last_feasible_of_several_candidates_is_withdrawn`, `test_insert_all_candidates_become_infeasible_one_by_one`, `test_best_transition_truth_table`; daemon: `daemon::last_feasible_tests` (FIB + WITHDRAWN ROUTES / MP_UNREACH_NLRI, both families) |
| §9.1.2 "unresolvable routes SHOULD be kept in the Adj-RIBs-In (in case they become resolvable)" — kept as Loc-RIB candidates, excluded from selection | `src/loc_rib.rs` | ✅ | `test_insert_unresolvable_replacement_is_kept_as_candidate`, `unresolvable_replacement_of_sole_best_withdraws_from_fib_and_peers_v4` |
| §9.2 "newly unfeasible routes for which there is no replacement route SHALL be advertised": `Withdrawn` only when a best existed and none remains; a feasible alternative yields `Announced`; a never-selected prefix yields `Unchanged` | `src/loc_rib.rs` | ✅ | `test_insert_unresolvable_replacement_promotes_feasible_alternative`, `test_insert_infeasible_into_prefix_without_best_is_unchanged`, `test_withdraw_infeasible_candidate_when_no_best_is_unchanged`, proptest: `prop_loc_rib_change_stream_replays_to_best_table` |

---

## RFC 5065 — AS Confederations for BGP (RIB Layer)

**Owns:** Best-path step 4 confederation handling; confederation segment stripping when
building Adj-RIB-Out for eBGP peers.  
**Boundary:** Confederation segment type definitions (`AS_CONFED_SEQUENCE`, `AS_CONFED_SET`)
and `strip_confed_segments()` helper live in `ironbgp-types`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc5065

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Confederation segments (type 3, 4) count as 0 in AS path length for step 4 | `src/best_path.rs` (via `ironbgp-types` `AsPath::path_length`) | ✅ | `ironbgp-types` `test_aspath_path_length_confed_counts_as_zero`; in selection, `tests/decision_process.rs` `empty_and_confed_only_paths_share_the_local_as` and the model property tests |
| §5.3 (1)–(2): the neighbor AS for the MED comparison is the local AS for a confederation-only path, else the leftmost AS of the first `AS_SEQUENCE` after the confederation segments | `src/best_path.rs` (`neighbor_as`) | ✅ | `tests/decision_process.rs` `confed_only_paths_compare_med_before_identifier`, `confed_then_sequence_paths_use_the_leftmost_sequence_as`, model property tests (#70) |
| Confederation segments stripped from AS_PATH before advertising to eBGP peers (§4.1(c)(1)) | `src/adj_rib_out.rs`, `src/outbound.rs` | ✅ | `adj_rib_out::tests::{test_confed_segments_stripped_for_ebgp_peer, test_all_confed_path_stripped_to_empty_for_ebgp_peer}`, `test_external_strips_confed_before_prepending_public_as` |
| §4.1(c)(2)-(4): after stripping, prepend the Confederation Identifier into the now-external `AS_SEQUENCE` | `src/outbound.rs` | ✅ | `test_external_prepends_public_as_not_local_as`, `test_external_strips_confed_before_prepending_public_as` (also fixes a strip-then-prepend ordering bug found during implementation — see `CHANGELOG.md`) |
| §4.1(b): originate/relay as an actual confederation member (prepend Member-AS Number into `AS_CONFED_SEQUENCE` toward fellow members) | `src/outbound.rs`, `ironbgp-types::AsPath::prepend_confed` | ✅ | `test_confed_member_prepends_into_confed_sequence`, `test_confed_member_v6_prepends_into_confed_sequence` |
| §5.3: ConfedMember peer ties with Internal for best-path preference (not eBGP's step 7 win) | `src/best_path.rs` | ✅ | `test_confed_member_ties_with_internal_falls_through_to_tiebreak`, `test_confed_member_beaten_by_external`, `test_confed_member_beaten_by_local` |
| Split-horizon and confed-strip gates correctly exclude ConfedMember (neither Internal-only-suppress nor External-only-strip apply) | `src/adj_rib_out.rs` | ✅ | `test_confed_member_to_confed_member_not_split_horizoned`, `test_confed_segments_preserved_for_confed_member_peer` |
| RFC 1997 `NO_EXPORT` blocks External only; `NO_EXPORT_SUBCONFED` blocks External and ConfedMember | `src/outbound.rs` | ✅ | `test_propagate_prefix_no_export_subconfed_suppresses_ebgp_but_allows_ibgp` (ironbgpd), `is_export_suppressed` doc comment |

Shipped 2026-08-04 (`feature/rfc5065-confederation-member-support`), closing the gap `RFC_AUDIT.md`'s 2026-07-16 "audit-the-audit" finding flagged. See `crates/ironbgpd/RFC.md` and `crates/ironbgp-session/RFC.md` for the config schema, session-classification, and import-side (§5/§6) halves of this work.

---

## RFC 4456 — BGP Route Reflection

**Owns:** Route struct carries `originator_id` and `cluster_list`; `AdjRibOut::new_reflecting`
bypasses iBGP split-horizon so the daemon's propagation loop can implement correct RR semantics.  
**Boundary:** Attribute encoding (wire format) is in `ironbgp-session`. Config (`is_rr_client`,
`cluster_id`), inbound loop detection, adding the attributes on reflection, and RR split-horizon
enforcement are in `ironbgpd`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4456

| Requirement | File | Status | Verified by |
|---|---|---|---|
| ORIGINATOR_ID (type 9) stored on Route; carried through LocRib | `src/route.rs` | ✅ | `test_rr_originator_id_and_cluster_list_set_on_reflected_route` (in ironbgpd) |
| CLUSTER_LIST (type 10) stored on Route; carried through LocRib | `src/route.rs` | ✅ | `test_rr_originator_id_and_cluster_list_set_on_reflected_route` (in ironbgpd) |
| AdjRibOut bypass mode for RR topologies (carries the reflector's `CLUSTER_ID`) | `src/adj_rib_out.rs` | ✅ | `test_new_reflecting_bypasses_ibgp_split_horizon` |
| §9 SHOULD: "If a route carries the ORIGINATOR_ID attribute, then in Step f) the ORIGINATOR_ID SHOULD be treated as the BGP Identifier of the BGP speaker that has advertised the route" | `src/route.rs` (`EffectiveRouterId::for_route`), `src/best_path.rs` (`TieBreakKey`) | ✅ | `reflection_tests::{rfc4456_originator_id_replaces_reflector_bgp_identifier_in_step_f, mixed_direct_and_reflected_compare_peer_id_against_originator_id, originator_id_supplies_the_identifier_when_peer_bgp_id_is_unknown, prop_reflected_tie_break_matches_rfc_reference}`, `route::tests::effective_router_id_substitutes_originator_id_when_carried`; daemon: `rr_tie_break_tests::reflected_routes_are_selected_by_originator_id_not_reflector_id` |
| §9 SHOULD: insert "prefer a route with the shorter CLUSTER_LIST length" between (f) and (g); "The CLUSTER_LIST length is zero if a route does not carry the CLUSTER_LIST attribute" | `src/route.rs` (`Route::cluster_list_len`), `src/best_path.rs` | ✅ | `reflection_tests::{rfc4456_shorter_cluster_list_wins_when_originator_ids_tie, rfc4456_cluster_list_length_is_compared_before_peer_address, rfc4456_absent_cluster_list_counts_as_length_zero, rfc4456_step_f_is_decided_before_cluster_list_length, prop_tie_breakers_are_a_strict_total_order}`; daemon: `rr_tie_break_tests::shorter_cluster_list_is_selected_before_peer_address` |

**Corrected 2026-11-23 (issue #69):** `prefer` compared `Route::peer_bgp_id` at step (f) and
then the peer address, ignoring the stored `ORIGINATOR_ID` and `CLUSTER_LIST`. Two reflected
routes were ordered by their *reflectors'* identifiers, not their originators', and
`CLUSTER_LIST` length was never compared. Step (f) was also skipped when only one side's
identifier was known, which is not transitive (a three-route cycle). The old test asserting
that skip was rewritten; see `best_path.rs`.

---

## RFC 4724 — Graceful Restart: stale routes in the RIB

**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4724 (§4.2 as amended by RFC 8538 §4.1)  
**Boundary:** this crate owns the stale *marking* and its effect (none) on selection; when a
stale route is removed (replacement, End-of-RIB, Restart Time / stale timer) is decided by
`ironbgpd` — see its RFC 4724 table.

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §4.2 MUST: mark retained routes "as stale routing information" | `src/route.rs` (`Staleness`), `src/adj_rib_in.rs` (`mark_all_stale`) | ✅ | `adj_rib_in::tests::test_mark_all_stale_marks_every_route_and_keeps_attributes` |
| §4.2 MUST NOT "differentiate between stale and other routing information during forwarding"; RFC 9494 §1 "in conventional GR, route preference is not affected" — a `GrStale` route competes on its attributes | `src/best_path.rs` (`prefer` does not read staleness) | ✅ | `best_path::tests::conventional_gr_*`, `best_path::prop_tests::{prop_conventional_gr_staleness_never_changes_the_winner, prop_prefer_ignores_conventional_gr_staleness, prop_prefer_is_a_strict_total_order}` |
| §4.2 MUST: "replace the stale routes by the routing updates received from the peer" | `src/adj_rib_in.rs` (`insert`) | ✅ | `adj_rib_in::tests::test_reannouncement_replaces_stale_route_with_fresh_one` |
| Staleness is local state, never advertised (no duplicate UPDATE on marking; RFC 9494 §1) | `src/outbound.rs` | ✅ | `outbound::tests::test_prepare_outbound_never_carries_staleness` |

**Corrected 2026-11-23 (issue #68):** `prefer` used to rank any fresh route above any stale
one before `LOCAL_PREF`, and `stale_loses_to_non_stale_before_all_other_criteria` asserted
that while citing RFC 4724 §4.2 — which says the opposite.

### RFC 9494 — Long-Lived Graceful Restart (not implemented)

LLGR is the mechanism that depreferences retained routes ("A least preferred route MUST be
treated as less preferred than any other route that is not also least preferred", §4.4), and
§4.3 applies it only for a speaker that "has advertised the Long-Lived Graceful Restart
Capability". ironbgpd never advertises it, so a received `LLGR_STALE` community has no
selection effect here (policy may still match on it, §3.2). `Staleness` is `#[non_exhaustive]`
so an LLGR variant can be added alongside its negotiation, timer and propagation rules.

---

## RFC 9234 — Route Leak Prevention Using Roles in UPDATE and OPEN Messages

**Owns:** `ONLY_TO_CUSTOMER` (OTC) storage on `Route<A>` — a lazily-allocated
`Option<Asn>` field on `RareAttrs`, plus the `BgpRoute::otc()`/`set_otc()`
methods `ironbgp-policy`'s conditions/actions read and write.  
**Boundary:** Wire encode/decode of the OTC attribute is in `ironbgp-session`.
Leak-detection/prevention policy logic (`OtcLeakCondition`, `SetOtc`,
`OtcPropagationCondition`) is in `ironbgp-policy`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc9234

| Requirement | File | Status | Verified by |
|---|---|---|---|
| OTC stored as `Option<Asn>` on `RareAttrs`, lazily allocated like other rare attributes | `src/route.rs` | ✅ | `test_route_builder_otc_defaults_to_none_and_lazily_allocates` |
| `BgpRoute::otc()`/`set_otc()` round-trip on `Route<A>` | `src/route.rs` | ✅ | `test_route_bgproute_otc_getter_and_setter` |
| Setting OTC to `None` on an unallocated `RareAttrs` does not force allocation | `src/route.rs` | ✅ | `test_route_set_otc_none_on_unallocated_rare_does_not_allocate` |
| `.otc(asn)` builder method on `RouteBuilder` | `src/route.rs` | ✅ | (exercised by the getter/setter test above) |

---

## RFC 4271 §5 — Unrecognized Transitive Optional Attribute Storage

**Owns:** `UnknownAttribute` storage on `Route<A>` — a `Vec<ironbgp_types::UnknownAttribute>`
field on `RareAttrs`, plus the `.unknown_attribute(attr)` `RouteBuilder` method.  
**Boundary:** Wire encode/decode of `PathAttribute::Unknown` (including setting
the Partial bit on re-encode) is in `ironbgp-session`. Deciding which
attributes to store (transitive-only) and forwarding them regardless of peer
type is `ironbgpd`'s concern (`handle_update`/`route_to_attributes`).  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc4271#section-5

Fixed 2026-08-03 (`feature/rfc4271-unrecognized-transitive-attribute-storage`).
Checked what a real-world implementation does before scoping this: BIRD
(`proto/bgp/attrs.c`) already stores unknown attributes generically as opaque
bytes and re-exports transitive ones with the Partial bit set — confirming
this was a data-model gap, not a deeper architectural problem. Added
`ironbgp_types::UnknownAttribute { type_code, value }` rather than having
this crate depend on `ironbgp-session`'s wire-level `PathAttribute` type
directly — both crates already depend on `ironbgp-types`, so no new
dependency edge between siblings.

| Requirement | File | Status | Verified by |
|---|---|---|---|
| `unknown: Vec<UnknownAttribute>` on `RareAttrs`, lazily allocated like other rare attributes | `src/route.rs` | ✅ | See `ironbgpd`'s `handle_update`/`route_to_attributes` tests for the full ingest/egress round-trip |
| `.unknown_attribute(attr)` builder method on `RouteBuilder` (appends, unlike single-value setters) | `src/route.rs` | ✅ | (exercised by `ironbgpd`'s tests) |
| `RareAttrs::partial`, the Partial bit of each recognised optional transitive attribute (issue #511, ADR-119): one received is kept ("MUST NOT be set back to 0"), one attached by `BgpRoute`'s setters to a route from elsewhere is set ("If they are not attached by the originator, the Partial bit ... is set to 1"), and `Route::advertises_same` compares them | `src/route.rs` | ✅ | `a_policy_attaches_updates_and_removes_the_partial_bit_with_the_attribute`, `values_differing_in_any_one_field_are_never_merged` |
