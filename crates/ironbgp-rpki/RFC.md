# RFC Requirements — ironbgp-rpki

This crate owns the RTR (RPKI-to-Router) protocol client and the resulting ROA validity
cache. It does not own RPKI repository sync, certificate validation, or policy
enforcement — see **Boundary** notes per RFC below.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started
**Verified by key:** `test_name` — unit test | `proptest` — property test | `interop:x` —
interop test | `—` — no automated verification

---

## RFC 8210 — The RPKI-to-Router Protocol, Version 1

**Owns:** Session lifecycle to an RTR server; PDU codec; version negotiation with RFC
6810 fallback; ROA cache population from Serial/Reset Query responses.
**Supported:** protocol versions 0 (RFC 6810) and 1 (RFC 8210) over plain TCP, one cache
per client. Version 2 (the 8210bis Internet-Draft) is not a published RFC; its rules are
not applied (see the address-bits row).
**Assumptions:** plain TCP gives no authentication or integrity, so RFC 8210 §9 requires
that "the cache and routers MUST be on the same trusted and controlled network". This
client cannot check that; it is the operator's obligation. `RtrConfig` names a single
`host`/`port`: there is no §10 preference-ordered cache list and no failover to another
cache. When that cache is unreachable, the last completed data is kept until it expires
(§6), then every validation is `NotFound`.
**Boundary:** Does not perform RPKI repository sync (rsync/RRDP) or certificate
validation — consumes already-validated ROA data from an external validator over RTR.
Router Key PDUs (BGPsec) are decoded-and-discarded, not acted upon (out of scope: no
BGPsec support in `ironbgp-session`).
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc8210

| Requirement | File | Status | Verified by |
|---|---|---|---|
| PDU header framing (version, type, field, length) | `src/pdu.rs` | ✅ | `truncated_header_errors_never_panics`, `unknown_pdu_type_errors`, `unknown_version_errors` |
| §5.1 Length delimits a PDU, however the byte stream is segmented; no received byte is lost when the refresh timer cancels an idle read | `src/frame.rs`, `src/transport.rs` | ✅ | `refresh_timer_mid_notify_loses_no_bytes_v0`/`_v1` (all 11 split points), `every_two_way_split_decodes_identically`, `cancelling_at_every_byte_offset_loses_nothing`, `cancelling_while_out_of_budget_loses_nothing`, `proptest: segmentation_does_not_change_the_result`, `proptest: cancellation_points_are_not_observable`, fuzz `rtr_pdu` (#89) |
| §5.1 Max Length "MUST NOT be less than the Prefix Length"; §5.6/§5.7 lengths within 0..32 / 0..128 | `src/vrp.rs` (`Vrp::new`), `src/pdu.rs` | ✅ | `exhaustive_over_both_length_octets` (all 65 536 length pairs per family), `family_boundaries`, `max_length_below_prefix_length_does_not_decode`, `boundary_prefix_tuples_and_reserved_bits_are_accepted` (#91) |
| §12 code 0 "Corrupt Data (fatal)" for a forbidden tuple: Error Report carrying the PDU (§5.11), session dropped, nothing of the transfer published, completed data kept. Forgetting the resume serial (next query is a Reset Query) is this client's choice; the RFC does not say | `src/protocol.rs` (`Violation::malformed`), `src/client.rs` (`received`) | ✅ | `impossible_prefix_tuples_are_corrupt_data_v0`/`_v1` (announce and, at v1, withdraw), `impossible_tuple_in_the_initial_load_publishes_nothing`, `impossible_tuple_while_idle_is_reported_as_corrupt_data`, `forbidden_prefix_tuple_is_corrupt_data` (#91) |
| §5 reserved Flags bits and reserved octets ignored on receipt | `src/pdu.rs` | ✅ | `prefix_flags_ignores_reserved_bits`, `boundary_prefix_tuples_and_reserved_bits_are_accepted` |
| Address bits beyond the Prefix Length: unconstrained by RFC 6810/8210, meaningless under RFC 6811 §2, cleared. The 8210bis draft's rejection rule (protocol version 2) is not applied | `src/vrp.rs` | ✅ | `proptest: trailing_address_bits_do_not_distinguish_vrps`, `trailing_address_bits_do_not_affect_a_vrp_or_its_withdrawal` |
| §12 code 5 "Unsupported PDU Type": Error Report echoing the whole PDU, session dropped, completed data kept. Forgetting the resume serial is this client's choice | `src/frame.rs`, `src/protocol.rs` (`Violation::undecodable`) | ✅ | `unknown_pdu_type_is_answered_with_error_5` (v0/v1; while negotiating, mid-transfer, idle), `unknown_type_is_code_5_and_wrong_length_is_code_0`, `an_unrecognised_pdu_is_delimited_by_its_length_before_it_is_refused` |
| §12 code 0 for a wrong Length (shorter than the header, past this client's 64 KiB bound, or wrong for the type); echo truncated only when the Length is unusable or the PDU is over 256 bytes (§5.11 "MAY be truncated"). Completed data kept; forgetting the resume serial is this client's choice | `src/frame.rs`, `src/protocol.rs` | ✅ | `impossible_length_is_answered_with_error_0`, `wrong_length_for_the_type_is_answered_with_error_0`, `an_oversized_offending_pdu_is_echoed_truncated` |
| §7 unrecognized Protocol Version during negotiation: this client terminates (rather than downgrades), Error Report 4 at the proposed version; data and resume serial kept | `src/protocol.rs` | ✅ | `unknown_version_during_negotiation_is_answered_with_error_4`, `version_rules_take_precedence` |
| §7 any other Protocol Version once agreed, unrecognized ones included, is Error Report 8 — judged before anything else wrong with the PDU; data and resume serial kept | `src/protocol.rs` (`Violation::malformed`) | ✅ | `unknown_version_after_negotiation_is_answered_with_error_8`, `malformed_pdu_at_the_other_version_after_negotiation_is_error_8`, `version_rules_take_precedence` |
| §5.2/§7 Serial Notify of an unrecognized version ignored during negotiation ("regardless of the Protocol Version field"), only if it has a Serial Notify's 12-byte Length | `src/protocol.rs` (`on_malformed`), `src/frame.rs` (`skip`) | ✅ | `serial_notify_of_unknown_version_during_negotiation_is_ignored`, `wrong_length_serial_notify_of_unknown_version_is_not_ignored`, `serial_notify_of_unknown_version_is_ignored_only_while_negotiating` |
| §5.11 "An Error Report PDU MUST NOT be sent for an Error Report PDU", malformed ones included; the session is dropped, data and resume serial kept | `src/protocol.rs` | ✅ | `no_error_report_is_ever_sent_for_an_error_report`, `proptest: exactly_the_error_reports_go_unanswered` |
| A PDU that decodes but is not allowed at that point (a query from the cache, a payload PDU before the Cache Response or while idle, a stray Cache Reset): Error Report 0 carrying the PDU, session dropped, completed data kept. §12 names no code for it; 0 is the one for what "another error code" does not specify. Forgetting the resume serial is this client's choice (ADR-028). At another version, once agreed, it is code 8 (§7) | `src/protocol.rs` (`Violation::unexpected_pdu`) | ✅ | `a_known_pdu_in_the_wrong_place_is_answered_with_error_0` (each type a cache may not send while negotiating, mid-transfer and idle, v0/v1), `cache_reset_in_reply_to_reset_query_is_a_violation`, `an_unexpected_pdu_of_another_version_is_error_8_only_once_agreed`, `a_cache_that_always_misbehaves_is_retried_at_the_retry_interval_and_costs_no_data` (#229) |
| §5.10 a Router Key shorter than its layout (34 bytes: header, 20-octet SKI, ASN, and at least the tag and length of the DER-encoded SPKI, §5.1) is a wrong Length, code 0 | `src/pdu.rs` | ✅ | `a_router_key_shorter_than_its_layout_is_answered_with_error_0`, `a_router_key_of_legal_length_does_not_disturb_the_transfer` (#229) |
| §5.11 an Error Report with bytes after its text is erroneous: the session is dropped, whatever its code (2 included), and nothing is sent | `src/pdu.rs` | ✅ | `an_error_report_with_octets_after_its_text_drops_the_session_silently` (#229) |
| An Error Report reaches a cache that is still sending: after writing it the client ends its sending direction and discards input until the cache closes, for at most 1 s, since closing with unread input resets the connection (RFC 9293 §3.6.1) and can destroy the report | `src/transport.rs` (`Connection::finish`), `src/client.rs` | ✅ | `an_error_report_is_not_lost_to_a_reset_when_the_cache_is_still_sending`, `a_cache_that_never_stops_sending_does_not_hold_the_refused_session_open` (#229) |
| §5.6/§5.7 a router "SHOULD raise a Duplicate Announcement Received error" for an announcement identical to an active one (§12 code 7, fatal): Error Report carrying the PDU, session dropped, nothing of the transfer published. Judged against the load itself (Reset Query) or the installed set as changed so far (Serial Query). Forgetting the resume serial is this client's choice (ADR-028) | `src/table.rs` (`Snapshot::add`, `ChangeSet::record`), `src/cache.rs` (`stage`), `src/protocol.rs` (`Violation::record_conflict`) | ✅ | `duplicate_announcement_in_an_update_is_error_7` (v0/v1), `duplicate_announcement_in_a_full_load_is_error_7`, `legal_record_sequences_are_accepted`, `replay_after_an_interrupted_update_is_not_a_conflict`, `proptest: change_set_agrees_with_a_set_model`, `proptest: snapshot_agrees_with_a_set_model` (#92). Router Keys are not stored, so they are not checked |
| §12 code 6 "Withdrawal of Unknown Record (fatal)", and §5.5's announcements-only rule for a Reset Query response (code 0 for a withdrawal of a record the same response announced) | as above | ✅ | `withdrawal_of_an_unknown_record_in_an_update_is_error_6`, `withdrawal_in_a_full_load_is_refused`, `withdrawal_after_expiry_mid_transfer_is_not_reported_as_unknown` (#92) |
| Serial Notify / Serial Query / Reset Query PDUs | `src/pdu.rs` | ✅ | `serial_notify_roundtrip`, `serial_query_roundtrip`, `reset_query_roundtrip`, `proptest: serial_query_roundtrips` |
| Cache Response / Cache Reset PDUs | `src/pdu.rs` | ✅ | `cache_response_roundtrip`, `cache_reset_roundtrip` |
| IPv4/IPv6 Prefix PDUs (announce/withdraw) | `src/pdu.rs` | ✅ | `ipv4_prefix_announce_roundtrip`, `ipv4_prefix_withdraw_roundtrip`, `ipv6_prefix_roundtrip`, `proptest: ipv4_prefix_roundtrips`, `proptest: ipv6_prefix_roundtrips` |
| End of Data PDU (v1: with refresh/retry/expire intervals) | `src/pdu.rs` | ✅ | `end_of_data_v1_roundtrip`, `end_of_data_v1_is_longer_than_v0`, `proptest: end_of_data_v1_roundtrips` |
| Error Report PDU | `src/pdu.rs` | ✅ | `error_report_roundtrip`, `error_report_empty_fields_roundtrip`, `error_report_invalid_utf8_text_errors` |
| Router Key PDU (decode-and-discard; no BGPsec use) | `src/pdu.rs` | ✅ | `router_key_decodes_and_is_discarded` |
| Session establishment: Reset Query on first connect | `src/client.rs` | ✅ | `full_sync_populates_table_and_status` |
| Incremental update: Serial Query with last known session and serial | `src/protocol.rs` (`Query::choose`), `src/client.rs` | ✅ | `subscribe_fires_again_after_incremental_sync`, `unsolicited_serial_notify_triggers_immediate_resync_not_timer_wait`, unit: `serial_query_pdu_carries_remembered_session_and_serial` |
| Session ID validation: Cache Response to a Serial Query (§5.5), End of Data vs its Cache Response (§5.8), Serial Notify (§5.2) — mismatch ⇒ Error Report 0 and flush (§5.1) | `src/protocol.rs`, `src/client.rs` | ✅ | `cache_response_with_other_session_id_to_serial_query_is_rejected_and_flushed`, `idle_serial_notify_with_other_session_id_flushes_with_error_0`, `end_of_data_session_mismatch_flushes_old_and_staged_data_with_one_notification`, unit: `cache_response_with_other_session_to_serial_query_is_corrupt_data`, `end_of_data_must_match_the_cache_response_session` (#90) |
| Protocol version stable once negotiated (§7); every PDU of a transfer and every idle Serial Notify must carry it, else Error Report 8; End of Data must match its Cache Response's version (§5.8); v0 answer to a v1 resume is a separate session (§5.1) | `src/protocol.rs`, `src/client.rs` | ✅ | `cache_response_at_other_version_after_negotiation_drops_session_with_error_8`, `prefix_pdu_at_other_version_mid_transfer_drops_session_with_error_8`, `end_of_data_at_other_version_publishes_nothing`, `idle_serial_notify_at_other_version_drops_session_with_error_8`, `resume_answered_at_lower_version_is_a_new_session_and_forces_full_resync` (#90) |
| Serial Notify ignored during version negotiation, whatever its version (§7) | `src/protocol.rs` | ✅ | `serial_notify_during_version_negotiation_is_ignored`, unit: `serial_notify_is_ignored_during_negotiation_whatever_its_version_or_session` (#90) |
| §8.3 Cache Reset as the reply to a Serial Query ⇒ Reset Query on the same connection; resume state forgotten at once; Cache Reset in reply to a Reset Query, or after a Cache Response (§5.9), is a violation | `src/protocol.rs`, `src/client.rs` | ✅ | `cache_reset_in_reply_to_serial_query_triggers_reset_query_on_same_connection`, `reconnect_after_cache_reset_opens_with_reset_query_not_serial_query`, `cache_reset_mid_incremental_transfer_publishes_nothing` (#87). Replaces `cache_reset_mid_stream_triggers_full_resync_on_same_connection`, which cited §5.7 (IPv6 Prefix) and asserted a Cache-Reset-after-Cache-Response behaviour no RFC 8210 clause defines |
| §4/§5.8 completed-response semantics: VRPs, serial, status and `subscribe()` notification change together at End of Data; a failed transfer leaves the previous generation and its resume point intact | `src/cache.rs` | ✅ | `eof_mid_incremental_transfer_publishes_nothing`, `malformed_pdu_mid_incremental_transfer_publishes_nothing`, `interrupted_full_load_keeps_previous_vrps_and_publishes_nothing`, `incremental_transfer_is_published_atomically_at_end_of_data`, `full_reload_is_published_atomically_at_end_of_data` (#88) — a design choice made for the `subscribe()` contract; RFC 8210 does not mandate transactional application |
| §6 Refresh/Retry/Expire timers: advertised values override configured ones (v1) and stay in force across connections until the next completed sync, configured apply before the first and after a v0 sync, advertised and configured values held to the RFC ranges, `RtrConfig::validate` | `src/timers.rs`, `src/client.rs` | ✅ | unit: `v1_advertised_values_replace_configured_ones`, `out_of_range_values_are_clamped_to_the_rfc_ranges`, `configured_durations_are_held_to_their_ranges`, `v0_uses_the_configured_timers`, `range_boundaries_validate`, `expire_must_exceed_refresh_and_retry` (#86). Paused clock: `the_advertised_retry_interval_survives_reconnects`, `no_data_available_after_a_reconnect_waits_the_advertised_retry`, `before_any_successful_query_the_configured_retry_applies`, `a_version_mismatch_overrides_retry_and_v0_restores_the_configured_one`, `zero_intervals_do_not_spin` (#93). Expire is kept in `cache.rs`, see the next row |
| §6 Expire Interval: "The router MUST NOT retain the data past the time indicated", counted from End of Data, unaffected by connection/query/notification activity; at expiry VRPs and resume state are discarded, status updated, subscribers notified | `src/cache.rs` (`watch_expiry`), `src/client.rs` | ✅ | `vrps_are_kept_until_the_advertised_expire_interval_then_removed`, `stalled_query_and_notifications_do_not_extend_expiry`, `no_data_available_responses_do_not_renew_expiry`, `expiry_fires_during_disconnect_and_reconnect_backoff`, `completed_update_renews_the_deadline`, `v0_session_expires_after_the_configured_interval`, `v1_advertised_expire_{shorter,longer}_than_configured_wins`, `out_of_range_advertised_expire_is_clamped_to_the_rfc_minimum`, `incremental_transfer_in_flight_at_expiry_is_not_applied_to_the_flushed_cache` (#86; paused-clock tests). At expiry every validation result is `NotFound` |
| Reconnect after a failure, after the Retry Interval; data kept while disconnected | `src/client.rs` (`run_session_loop`) | ✅ | `disconnect_mid_sync_reports_disconnected_without_clearing_table`, `expiry_fires_during_disconnect_and_reconnect_backoff`, and the paused-clock tests above, which measure the wait |
| A cache that stops answering is abandoned (not an RFC requirement: neither RFC 8210 nor RFC 6810 limits a response; `DECISIONS.md` ADR-029): 30 s to connect, 60 s without progress on a query, Serial Notify not counted | `src/deadline.rs`, `src/client.rs` | ✅ | `a_connect_that_never_completes_is_abandoned`, `a_query_never_answered_ends_the_session`, `a_partial_pdu_does_not_hold_the_session_open`, `serial_notifies_do_not_hold_the_deadline_open`, `a_flood_of_serial_notifies_does_not_outrun_the_deadline`, `a_long_transfer_that_keeps_moving_is_not_cut_off`, `an_idle_session_is_left_alone_and_a_stalled_refresh_is_not` (#93) |
| §9 "caches and routers SHOULD enable keep-alives when available in the chosen transport protocol": TCP keep-alive with a first probe after 60 s of silence, then every 10 s, giving up after 6 unanswered (the RFC gives no times). A connection it ends is a lost one: data and resume serial kept, reconnect after the Retry Interval | `src/client.rs` (`keepalive`, `connect_to_cache`) | ✅ | `a_cache_connection_has_keepalive_with_short_times` (options read back), `an_idle_session_of_a_running_client_has_its_keepalive_timer_set` (Linux: the kernel's timer on a running client's connection) (#408). The ending of a dead connection was seen once by hand (2026-12-23, packets dropped in a network namespace: 124 s, data kept), not in CI |
| §9 unprotected TCP transport ("Caches and routers MUST implement unprotected transport over TCP") | `src/client.rs`, `src/transport.rs` | ✅ | every client test runs over loopback TCP, e.g. `full_sync_populates_table_and_status`. The default port is 3323 (Routinator's), not the IANA `rpki-rtr` port 323; set `RtrConfig::port` |
| Unsolicited Serial Notify triggers immediate resync | `src/client.rs` | ✅ | `unsolicited_serial_notify_triggers_immediate_resync_not_timer_wait` |
| Version-mismatch adoption without an Error Report (§5: a v0-only cache "responds with a version 0 response") | `src/client.rs` | ✅ | `server_silently_replies_at_v0_without_error_report`, `adopted_version_is_used_for_subsequent_queries` |
| PDU length bound (rejected from the header alone; bounded buffering) | `src/frame.rs` | ✅ | `oversized_pdu_length_is_rejected_without_allocating`, `impossible_lengths_are_refused_from_the_header_alone`, `the_largest_permitted_pdu_is_reassembled`, `proptest: a_drained_decoder_holds_less_than_one_maximal_pdu` |
| §12/§8.4: Error Code 2 ("No Data Available") is explicitly non-fatal — session should stay usable, router MUST issue periodic **Reset Queries** (not a repeat of whatever query failed) until it gets a new usable load — distinct from the other 8 error codes, all explicitly marked "(fatal): ... MUST cause the session to be dropped" | `src/protocol.rs`, `src/client.rs` | ✅ | `error_code_2_no_data_available_retries_on_same_connection`, `error_code_2_after_serial_query_forces_reset_query`, `no_data_available_responses_do_not_renew_expiry` (fixed 2026-07-19, `fix/rfc8210-error-code-2-no-data-available`) — `Step::NoDataAvailable` (decided in `protocol.rs`, acted on in `client.rs::sync`) for `error_code == 2` sets a `force_reset` flag so the *next* query is always a genuine `ResetQuery`, regardless of remembered serial/session state, on the same connection after `retry_interval` (or the cache-advertised `EndOfDataIntervals.retry`, once a v1 session has supplied one, per §6). The stale table is retained until the forced Reset Query's replacement load *commits at End of Data* — not cleared the instant the error is received (nor, since #88, while the load is still streaming) — so a long retry window doesn't create an unnecessary no-data gap; every other error code still falls through to the generic fatal-error `Err` path |

**Deferred:** the protected transports of §9 — TCP-AO (the "SHOULD"), SSH, TLS, TCP-MD5
(plain TCP only; the operator must supply the trusted network §9 requires, or IPsec
beneath it). Multiple caches with preference and failover (§10). Router Key PDUs for
BGPsec (decoded and discarded, above). ASPA is out of scope for ROV and is not an RFC:
the ASPA profile and verification documents are Internet-Drafts in the IETF SIDROPS
working group (`draft-ietf-sidrops-aspa-profile`, `draft-ietf-sidrops-aspa-verification`)
as of 2026-12-02. RFC 9582, cited here before, is the ROA profile, not ASPA. Protocol
version 2 (8210bis) is also a draft and is not implemented.

---

## RFC 6810 — The RPKI-to-Router Protocol (Version 0)

**Owns:** Fallback wire format for validators that don't support RTR v1 (notably: v0's
End of Data PDU omits the refresh/retry/expire fields present in v1).
**Boundary:** Same crate as RFC 8210 — v0 support is a decode/encode branch in
`src/pdu.rs`, not a separate implementation.
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6810

| Requirement | File | Status | Verified by |
|---|---|---|---|
| V0 End of Data PDU (session_id + serial only, no intervals) | `src/pdu.rs` | ✅ | `end_of_data_v0_roundtrip_omits_intervals` |
| Version negotiation: v1 attempted first, falls back to v0 on Error Report (only while negotiating; once agreed the version is stable) | `src/client.rs` | ✅ | `v1_rejected_falls_back_to_v0_and_completes_sync`, `fallback_survives_a_cache_that_closes_after_rejecting_v1` |
| §10 codes 0 and 5 for corrupt and unknown PDUs in a version 0 session (codes 4 and 8 follow RFC 8210 §7) | `src/protocol.rs` | ✅ | the `V0` cases of the RFC 8210 tests above |
| Everything else a version 0 session shares with version 1, TCP keep-alive (§7) included | `src/protocol.rs`, `src/client.rs`, `src/table.rs` | ✅ | the RFC 8210 rows above |
| §5 defines no type 9: a version 0 Router Key is an unknown type, code 5 (§10) | `src/pdu.rs` (`decode_header`) | ✅ | `a_version_0_router_key_is_an_unsupported_type` (#229) |

---

## RFC 6811 — BGP Prefix Origin Validation

**Owns:** The `validate(prefix, prefix_len, origin_asn) -> Valid/Invalid/NotFound`
algorithm (§2) against the cached ROA set, and (as of Phase 2) the policy-layer
`RoaValidityCondition` in `ironbgp-policy` that consumes it to filter routes.
**Boundary:** This crate computes validity; `ironbgp-policy` decides what to do with
it (`RoaValidityCondition` + `Reject`); `ironbgpd` wires that term into every peer's
import policy (`DaemonState::install_rpki_import_terms`, gated by
`[daemon.rpki].reject_invalid`, which has no default: RFC 8481 §5).
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc6811

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §2 validation algorithm (covering-ROA search, not just longest match) | `src/table.rs` | ✅ | `less_specific_roa_can_validate_when_more_specific_does_not`, `multiple_overlapping_roas_no_match_is_invalid_not_not_found`, `proptest: family_table_agrees_with_naive_model` |
| Multiple ROAs at the same prefix (different max-length/ASN) | `src/table.rs` | ✅ | `multiple_roas_at_same_prefix_any_match_wins`, `withdraw_of_one_of_several_leaves_others_intact` |
| IPv4 and IPv6 | `src/table.rs` | ✅ | `v6_exact_match_is_valid`, `v6_exceeds_max_len_is_invalid`, `v6_disjoint_is_not_found`, `roa_table_dispatches_v4_and_v6_independently` |
| Policy-layer filtering: reject `Invalid`, accept `Valid`/`NotFound`, when the operator sets `reject_invalid = true` | `crates/ironbgp-policy/src/rpki.rs`, `crates/ironbgpd/src/daemon/state.rs`, `crates/ironbgpd/src/daemon/rpki_feed.rs` | ✅ | `ironbgp-policy`: `matches_invalid_on_wrong_origin_asn`, `uncovered_prefix_is_not_found_not_invalid`, `end_to_end_through_policy_invalid_rejected_others_fall_to_default`; `ironbgpd`: `test_rov_accepts_route_with_valid_roa`, `test_rov_rejects_route_with_invalid_roa_wrong_origin_asn`, `test_rov_accepts_route_with_no_covering_roa`, `test_rov_not_installed_invalid_route_still_accepted` |
| RFC 8481 §5 (updates RFC 6811): "Absent specific operator configuration, policy MUST NOT be applied" | `crates/ironbgpd/src/config.rs` (`RpkiConfigFile`), `crates/ironbgpd/src/daemon/bootstrap.rs` (`attach_rpki`) | ✅ | Fixed 2026-12-13 (#550): a missing `reject_invalid` used to mean `true`, so configuring a cache applied a reject-Invalid policy. It is now required, and a `[daemon.rpki]` table without it is refused with the clause in the error. `ironbgpd`: `a_cache_without_reject_invalid_is_refused_with_what_to_set_and_why`, `the_written_reject_invalid_decides_at_startup_and_for_added_peers` (startup and `AddPeer`, IPv4 and IPv6, BLACKHOLE exemption kept), `a_cache_without_reject_invalid_is_refused_by_both` (`check` and a real start) |
| §2 "Route Origin ASN" derivation: final AS_PATH segment determines it — `AS_SEQUENCE` final ⇒ its rightmost ASN; `AS_CONFED_SEQUENCE`/`AS_CONFED_SET` final, or empty path ⇒ **substitute the local speaker's own AS number**; any other final segment type (e.g. terminal `AS_SET`) ⇒ the "NONE" sentinel, never matches | `crates/ironbgp-types/src/aspath.rs` `AsPath::origin_as` | ✅ | Fixed 2026-07-19 (`fix/rfc6811-origin-as-confederation-segments`). `origin_as` now takes `local_as: Asn` and matches directly on `self.segments.last()` — no more backward search past the final segment. `RoaValidityCondition` (the one production caller, in `crates/ironbgp-policy/src/rpki.rs`) gained a `local_as` field, threaded from `ironbgpd`'s `install_rpki_import_terms`. Tests: `test_aspath_origin_as_confed_sequence_final_substitutes_local_as`, `test_aspath_origin_as_confed_set_final_substitutes_local_as`, `test_aspath_origin_as_set_final_is_none`, `test_aspath_new_is_empty` (all four real-teeth verified — failed against the pre-fix backward-search logic, passed once fixed, failed again when temporarily reverted). Also corrected `empty_as_path_never_matches_and_never_panics` (now `empty_as_path_validates_against_local_as_not_never_matching`) in `crates/ironbgp-policy/src/rpki.rs`, which had codified the old (wrong) "locally originated routes are exempt from ROV" behavior — per the RFC, an empty AS_PATH now genuinely validates against `local_as`, a real, intentional behavior change from before this fix. |
| §2 "NONE" origin (terminal `AS_SET`) must still resolve Invalid-vs-NotFound via VRP coverage, not be treated as blanket-exempt from ROV | `crates/ironbgp-policy/src/rpki.rs`, `crates/ironbgp-rpki/src/table.rs` | ✅ | Caught by Codex's review of the row above's own PR. `RoaValidityCondition::matches` used to short-circuit to `false` on a `None` origin, silently exempting terminal-`AS_SET` routes from ROV instead of applying "at least one VRP Covers but none Matches ⇒ Invalid". Fixed by routing the "NONE" case through the normal lookup using ASN `0` — the same sentinel RFC 6811 §2's own pseudo-code uses ("no Route can be Matched by a VRP whose ASN is zero") — with `RoaTable::validate` (`table.rs`) gaining an explicit `e.asn != 0` guard so this is enforced structurally, not just assumed. Tests: `terminal_as_set_origin_none_is_invalid_when_covered_by_a_roa`, `terminal_as_set_origin_none_is_not_found_when_uncovered` (real-teeth verified against the pre-fix short-circuit). |

**Deferred:** `routemap::covering_matches()` — a native API that would let `validate()`'s
ancestor walk collapse to a single trie traversal. An optimization, not a
correctness gap.

## RFC 8893 — Egress Origin Validation

**Owns:** Nothing in this crate; validity comes from `RoaTable::validate`.
**Boundary:** `ironbgpd` appends the reject-Invalid term to every peer's export
policies (`DaemonState::install_rpki_export_terms`, `peering::install_rov_export_term`),
gated by `[daemon.rpki].reject_invalid_on_export` (default `false`, RFC 8481 §5), and
re-judges exports when the VRPs change (`rpki_feed::reevaluate_rov`). ADR-090.
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc8893

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §3: the same validation primitive on egress as on ingress, for every route sent, learned or locally originated, IPv4 and IPv6 | `crates/ironbgpd/src/daemon/state.rs`, `crates/ironbgpd/src/daemon/peering.rs`, `crates/ironbgpd/src/daemon/peer.rs` | ✅ | `ironbgpd`: `egress_validation_withholds_invalid_routes_learned_and_originated_in_both_families` (with a run without the term as control), `the_egress_check_fails_when_the_term_is_not_installed`, `a_peer_added_at_run_time_gets_egress_validation`, `egress_validation_is_installed_only_when_configured`; e2e `egress_validation_withholds_invalid_originated_routes` with control `without_egress_validation_every_originated_route_is_announced` |
| §1, §3: the "effective origin AS", "as it will (or would) be announced to the peer": AS prepended toward an external peer, confederation segments removed at the confederation's edge; a confederation-final or empty path validated against the confederation identifier (ADR-090) | `crates/ironbgpd/src/daemon/peering.rs` (`install_rov_export_term`, after `prepare_outbound` in `finish_export`) | ✅ | `egress_validation_judges_the_origin_a_confederation_sends`; proptest `a_peer_holds_a_route_unless_it_is_invalid_for_the_origin_it_would_be_sent` against an independent model of the outbound path and RFC 6811 §2 |
| §4: applied "after any existing non-validating outbound policies" | `crates/ironbgpd/src/daemon/peering.rs` | ✅ | The term is appended last; `egress_validation_is_installed_only_when_configured` checks one term is added to each family's export policy |
| RFC 6811 §4 / RFC 8893 §3: a VRP change re-judges what was sent — withdrawn when it becomes Invalid, announced when it stops being Invalid | `crates/ironbgpd/src/daemon/rpki_feed.rs`, `crates/ironbgpd/src/daemon/policy.rs` (`reevaluate_all_exports`) | ✅ | `egress_validation_follows_vrp_changes_with_withdrawals_and_announcements` (on the wire) |
| §4 SHOULD: "list announcements that were not sent to a peer, e.g., because they were marked Invalid" | `crates/ironbgpd/src/daemon/export_status.rs` | ⚠️ | The per-peer export readback lists a withheld route, with the reason `EXPORT_POLICY`; no reason specific to validation |

**Bug fixed 2026-07-02:** `ironbgpd::set_import_default` (the gRPC-triggered
`PolicyService` handler) used to fully replace the peer's `Policy`
(`Policy::new(action)`), silently discarding the installed ROV reject term along
with any other terms — found while auditing the equivalent RFC 9234 OTC exposure.
Any operator call to `ironbgp peer set-import-default` on a peer would have
silently disabled ROV for it. Fixed by adding `Policy::set_default` (changes only
the default action, leaves terms untouched) and using it instead. See
`crates/ironbgpd/RFC.md`'s RFC 9234 section for the fuller writeup. Direct regression
test: `test_set_import_default_preserves_rpki_rov_term` (a ROV-only peer with no
`role` configured, proving the fix isn't OTC-specific).
