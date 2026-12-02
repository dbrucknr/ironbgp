# RFC Requirements — pathvector-bmp

This crate is a **BMP monitoring station** (receiver): it accepts connections
from monitored routers, decodes every BMP message, and rebuilds a RIB view per
monitored peer from Route Monitoring. It does not send BMP; exporting BMP from
`pathvectord` is a separate scope item (#335).

Every row below was checked against the RFC text, fetched from rfc-editor.org,
not against memory. RFC 7854 is amended by RFC 8671, RFC 9069, RFC 9515 and
RFC 9736 (its "Updated by" list); the amended clauses are applied where they
change what a receiver does. RFC 9515 changes only IANA registration
procedures and has no receiver requirement.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started | — Not applicable to a receiver
**Verified by key:** `test_name` — test in `tests/` | `interop:gobgp` — replay of a GoBGP 4.12.0 capture (`tests/interop_gobgp.rs`)

---

## RFC 7854 — BGP Monitoring Protocol (BMP)

**Owns:** BMP decoding, the station's per-session state and the per-peer RIB views.
**Boundary:** Embedded BGP PDUs (OPEN, UPDATE, NOTIFICATION) are decoded by the
`pathvector-session` codec; views are `pathvector-rib` `AdjRibIn` tables.
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc7854

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §3.2 Station is passive: listens, never sends a BMP message to the router | `station.rs` | ✅ | `the_station_closes_the_connection_after_termination` (reads 0 bytes) |
| §3.2 Station as the *active* party, with retry backoff (30 s initial, 720 s max suggested) | — | ❌ | — (passive only; #332) |
| §3.3 Session state lives exactly as long as the TCP session (also when the session task is cancelled); a new session re-sends everything | `station.rs`, `monitor.rs` | ✅ | `a_router_session_builds_and_drops_its_adj_rib_in`, `an_aborted_session_leaves_no_state` |
| §4.1 Common header: version 3, length covering the whole message, type | `message.rs`, `codec.rs` | ✅ | `waits_for_the_whole_message_then_splits_exactly_one`, `a_length_that_disagrees_with_the_bytes_is_refused` |
| §4.1 Version other than 3 (1, 2 were drafts with a different layout) ends the session | `codec.rs` | ✅ | `a_version_other_than_3_ends_the_stream`, `an_invalid_version_ends_the_session_with_an_error` |
| §4.1 "MUST ignore unrecognized message types upon receipt" | `codec.rs`, `monitor.rs` | ✅ | `an_unknown_message_type_is_still_framed`, `unknown_message_and_peer_types_are_ignored` |
| §4.2 Per-peer header: type, flags, distinguisher, address, AS, BGP ID, timestamp | `message.rs` | ✅ | `ipv4_peer_address_is_the_last_four_of_sixteen_bytes` |
| §4.2 V flag: IPv6 peer address; IPv4 in the last 4 of 16 bytes | `message.rs` | ✅ | `v_flag_selects_a_16_byte_ipv6_peer_address`, `ipv6_peers_are_keyed_by_their_ipv6_address` |
| §4.2 L flag: pre-/post-policy are separate streams (§5: withdraw L flag matches the announcement's) | `monitor.rs` | ✅ | `pre_and_post_policy_streams_are_separate_views` |
| §4.2 A flag: UPDATE uses two-octet `AS_PATH`; `AS4_PATH` merged per RFC 6793 §4.2.3 | `monitor.rs` | ✅ | `a_flag_decodes_a_two_octet_as_path`, `a_two_octet_update_merges_as4_path` |
| §4.2 Reserved flag bits "MUST be ignored on receipt" | `message.rs` | ✅ | `reserved_peer_flag_bits_are_ignored` |
| §4.2 Peer identity: type + distinguisher + address | `monitor.rs` (`PeerKey`) | ✅ | `route_monitoring_builds_an_adj_rib_in_per_peer` |
| §4.2 / §5 Timestamp = when the routes were received; 0 = unavailable | `update.rs` | ✅ | `the_per_peer_timestamp_becomes_the_routes_receive_time` |
| §4.3 Initiation MUST be the first message | `monitor.rs` | ⚠️ | `a_session_not_starting_with_initiation_is_flagged_but_processed` — reported as an anomaly, session not closed |
| §4.3 A later Initiation replaces the earlier | `monitor.rs` | ✅ | `a_later_initiation_replaces_the_earlier` |
| §4.4 Information TLVs: String (repeatable, order preserved), sysDescr, sysName | `message.rs` | ✅ | `initiation_keeps_sysdescr_sysname_and_string_order`, `interop:gobgp` |
| §4.5 Termination TLVs: String, Reason (codes 0–4) | `message.rs` | ✅ | `termination_reason_and_strings` |
| §4.5 Station "MUST close the TCP session after receiving a termination message" — even a malformed one | `monitor.rs`, `station.rs` | ✅ | `termination_closes_the_session_even_when_malformed`, `the_station_closes_the_connection_after_termination`, `termination_closes_even_when_the_event_channel_is_full` |
| §4.5 Session may end with no Termination; a partial trailing message is dropped | `codec.rs` | ✅ | `a_message_cut_off_by_the_close_is_dropped` |
| §4.6 / §5 Route Monitoring: one BGP UPDATE PDU feeds the peer's view for its L/O flags | `monitor.rs`, `update.rs` | ✅ | `route_monitoring_builds_an_adj_rib_in_per_peer`, `ipv6_routes_and_their_end_of_rib`, `interop:gobgp` |
| §5 End-of-RIB marks the end of a peer's initial dump (per family), recognized from the UPDATE as sent (RFC 4724 §2: IPv4 is the minimum-length UPDATE; other families an UPDATE with only an empty `MP_UNREACH_NLRI`) | `update.rs` | ✅ | `route_monitoring_builds_an_adj_rib_in_per_peer`, `ipv6_routes_and_their_end_of_rib`, `an_update_left_empty_by_decoding_is_not_end_of_rib`, `an_mp_unreach_with_another_attribute_is_not_end_of_rib`, `an_extended_length_mp_unreach_end_of_rib_is_recognized` |
| §5 Withdrawals remove routes; §9 "bogus withdraw it can safely ignore" | `update.rs` | ✅ | `withdrawals_remove_routes_and_bogus_withdrawals_are_ignored` |
| §2 Pre-policy Adj-RIB-In is "unprocessed": attributes stored as received (no receive-side BGP rules) | `update.rs` | ✅ | `local_pref_from_an_ebgp_peer_is_recorded_as_received` |
| §4.7 / §6 Route Mirroring TLVs (BGP Message, Errored PDU, Messages Lost); never applied to a view | `message.rs`, `monitor.rs` | ✅ | `route_mirroring_tlvs` |
| §4.8 Stats Report: counters (32-bit), gauges (64-bit), per-AFI/SAFI gauges | `message.rs` | ✅ | `statistics_counters_gauges_and_per_family_gauges`, `interop:gobgp` |
| §4.8 "MUST ignore unrecognized stat types ... and ... unexpected data in the Stat Data field" | `message.rs` | ✅ | `unknown_stat_types_and_unexpected_stat_data_are_not_read` |
| §4.9 Peer Down reasons 1–5 (NOTIFICATION PDU, FSM event code) | `message.rs` | ✅ | `peer_down_reasons` |
| §4.9 "A Peer Down message implicitly withdraws all routes", whatever its data | `monitor.rs` | ✅ | `peer_down_withdraws_every_route_of_every_view`, `peer_down_with_an_unreadable_notification_is_still_a_peer_down`, `peer_down_with_a_malformed_notification_still_withdraws` |
| §4.10 Peer Up: local address/ports, sent and received OPEN, optional TLVs | `message.rs` | ✅ | `peer_up_splits_the_two_opens_by_their_own_lengths`, `peer_up_without_information_tlvs`, `ipv6_local_address_in_peer_up` |
| §3.3 Route Monitoring before the peer's Peer Up is not applied | `monitor.rs` | ✅ | `route_monitoring_before_peer_up_is_ignored` |
| §4.10 Repeated Peer Up without Peer Down (decision: discard earlier routes) | `monitor.rs` | ✅ | `a_repeated_peer_up_discards_the_earlier_sessions_routes` |
| §11 Manual configuration of monitored devices (address allowlist) | `station.rs` | ✅ | `a_router_not_in_the_allowlist_is_refused` |
| §11 Authenticated / confidential transport | — | ❌ | — (RFC suggests IPsec; out of the crate's scope) |
| Malformed message skipped, session continues (framing intact) | `monitor.rs` | ✅ | `a_malformed_message_is_skipped_and_the_session_continues`, fuzz target `bmp_stream` |
| §3.2 Connection limits and rate limits | — | — | Router-side requirements |

### Decisions the RFC leaves open

- **Repeated Peer Up.** A Peer Up for a peer already up means its session
  restarted without a reported Peer Down (RFC 8671 §7.2 and RFC 9069 §6.1.3
  bounce peers with Peer Down/Peer Up), so the earlier routes are discarded.
  Loc-RIB peers are the exception (see RFC 9069 below).
- **Initiation not first.** Reported as `Anomaly::NotInitiatedFirst`; the
  session is processed anyway, since closing would lose data and gain nothing.
- **Duplicate sysName/sysDescr.** First wins in the accessors; all TLVs are kept
  in order in `Initiation::tlvs`.
- **UPDATE errors (RFC 7606).** Attribute discard: the attribute is absent.
  Treat-as-withdraw, and a missing `ORIGIN`/`AS_PATH`/`NEXT_HOP` (§3(d)): the
  announced prefixes are withdrawn. Errors a BGP speaker answers with a session
  reset are also treated as withdraw, as the station cannot reset anything. An
  UPDATE that does not decode at all is reported and changes nothing.
- **Withdrawn and announced in one UPDATE.** No RFC settles the order;
  withdrawals are applied first, as `pathvectord` does, so the prefix ends up
  announced.
- **Families.** Views hold IPv4 and IPv6 unicast; other families' prefixes are
  counted (`AppliedUpdate::other_families`) and not stored.

### Not implemented

- **Station as active party** (§3.2): only the passive listener is provided (#332).
- **ADD-PATH Route Monitoring** (RFC 7911; #331, needing #330): the session codec cannot read Path
  Identifiers, so Route Monitoring in a direction where the Peer Up OPENs show
  ADD-PATH in use is refused (`Anomaly::AddPathUnsupported`), never misread.
  Verified by `add_path_inbound_refuses_adj_rib_in_but_not_adj_rib_out`,
  `add_path_advertised_by_one_side_only_is_not_in_use`,
  `an_add_path_capability_with_an_invalid_send_receive_is_ignored` and
  `interop:gobgp` (GoBGP's Loc-RIB carries Path Identifiers).

---

## RFC 8671 — Support for Adj-RIB-Out in BMP

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §4 O flag: Adj-RIB-Out (1) vs Adj-RIB-In (0); separate views | `monitor.rs` | ✅ | `adj_rib_out_is_not_mixed_into_adj_rib_in` |
| §5.1/§5.2 L flag selects pre/post-policy Adj-RIB-Out | `monitor.rs` | ✅ | `adj_rib_out_is_not_mixed_into_adj_rib_in`, `add_path_inbound_refuses_adj_rib_in_but_not_adj_rib_out` |
| §5.2 Pre-policy Adj-RIB-Out with *empty* mandatory attributes ("treat ... as self-originated") | `update.rs` | ⚠️ | — zero-valued attributes decode; an empty-length `NEXT_HOP` is treat-as-withdraw by the codec (RFC 7606 §7.3); #333 |
| §6.2 Stat types 14–17 | `message.rs` | ✅ | `statistics_counters_gauges_and_per_family_gauges` |
| §6.3 O flag ignored in Peer Up/Down | `monitor.rs` | ✅ | (`PeerKey` does not include flags) |
| §6.3.1 Admin Label TLV (type 4), order preserved | `message.rs` | ✅ | `peer_up_splits_the_two_opens_by_their_own_lengths` |

---

## RFC 9069 — Support for Local RIB in BMP

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §4.1 Peer type 3, Loc-RIB Instance Peer | `message.rs`, `monitor.rs` | ✅ | `loc_rib_peer_f_flag_is_not_read_as_v` |
| §4.2 F flag replaces V/L/A/O for peer type 3 | `message.rs` | ✅ | `loc_rib_peer_f_flag_is_not_read_as_v` |
| §5.1 Address zero-filled; identity is distinguisher + BGP ID (§6.1.1) | `monitor.rs` | ✅ | `a_repeated_loc_rib_peer_up_keeps_its_routes` |
| §5.2 Fabricated OPENs: ADD-PATH presence means Path Identifiers are used | `monitor.rs` | ✅ | `interop:gobgp` |
| §5.2.1 VRF/Table Name TLV (type 3), order preserved | `message.rs` | ✅ | `peer_up_splits_the_two_opens_by_their_own_lengths` |
| §5.3 Peer Down reason 6 with TLVs | `message.rs` | ✅ | `peer_down_reasons` |
| §5.4.1 Loc-RIB Route Monitoring is always four-octet ASN | `message.rs` | ✅ | (`is_legacy_as_path` false for type 3) |
| §5.5 Route Mirroring for Loc-RIB "SHOULD be ignored" | `monitor.rs` | ✅ | (Route Mirroring never changes a view) |
| §6.1.1 Several emulated peers for one Loc-RIB: repeated Peer Up keeps routes | `monitor.rs` | ✅ | `a_repeated_loc_rib_peer_up_keeps_its_routes` |

---

## RFC 9736 — BMP Peer Up Message Namespace

| Requirement | File | Status | Verified by |
|---|---|---|---|
| §3.1/§3.3 Peer Up TLVs have their own namespace (0 String, 3 VRF/Table Name, 4 Admin Label) | `message.rs` | ✅ | `peer_up_splits_the_two_opens_by_their_own_lengths` |
| §2 Strings are UTF-8, length-terminated | `message.rs` | ✅ | (`InfoTlv::as_text`, lossy on invalid UTF-8) |
