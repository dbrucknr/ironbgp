//! Fuzzing entry point for the response conversion layer (`convert.rs`).
//!
//! A daemon response is untrusted input: a faulty or compromised daemon can
//! send any bytes. [`convert_responses`] decodes `data` as every response
//! message the client converts and runs each through its conversion. It
//! panics only when an invariant below fails, so a fuzzer reports any panic
//! as a bug.
//!
//! The expectations come from sources other than `convert.rs`:
//!
//! - The `.proto` schema, through the enums `prost` generates from it: a
//!   conversion that succeeds read an enum value the schema declares, and maps
//!   it to the domain variant of the same name.
//! - RFC 4360 §2, "Each Extended Community is encoded as an 8-octet quantity":
//!   a converted route carries its extended communities unchanged, and only if
//!   each is 8 octets.
//! - The payload rules the schema states on `RouteEvent`, `PeerEvent` and
//!   `RouteResponse`: which fields each carries and which it must not.
//! - The schema's "CIDR notation" for prefixes: an address `str::parse`
//!   accepts, `/`, and a decimal length within the family.
//! - `str::parse::<IpAddr>` for address strings. A converted address is the
//!   one the wire string names; the route peer `"local"` (documented on
//!   `Route.peer_address` in the schema) and an empty `next_hop` are absent.
//!
//! The conversions do not have to accept everything these sources allow: an
//! `UNSPECIFIED` value may be rejected. They must not accept anything else,
//! or change what they accept. Events are held to both: one is rejected only
//! if its type, its payload's presence or its nested value is wrong.
//!
//! A message that holds other converted messages (an event's route or peer,
//! a route's AS_PATH segments, aggregator and advertised next hops, an
//! origination result's next hops) is checked through what *it* produced:
//! each nested value it returns is compared with its own wire message, field
//! by field, and must be one the nested type's own conversion accepts.

use std::net::IpAddr;

use prost::Message;

use crate::{
    error::ConvertError,
    proto,
    types::{
        AdvertisedNextHop, Aggregator, AsSegment, AsSegmentType, LargeCommunity, Origin,
        OriginatedNextHop, OriginationLimits, PeerEvent, PeerState, PeerType, PolicyDirection,
        ReplayOutcome, RoaValidity, Route, RouteEvent, RpkiStatus, SessionState, StoredPolicy,
    },
};

/// Decodes `data` as each response message the client converts and checks
/// every conversion. Panics if a conversion breaks an invariant in the
/// module documentation.
pub fn convert_responses(data: &[u8]) {
    if let Ok(m) = proto::ListPeersResponse::decode(data) {
        m.peers.iter().for_each(peer_state);
    }
    if let Ok(m) = proto::PeerState::decode(data) {
        peer_state(&m);
    }
    if let Ok(m) = proto::PeerEvent::decode(data) {
        peer_event(&m);
    }
    if let Ok(m) = proto::RouteResponse::decode(data) {
        m.route.iter().for_each(route);
        route_response(&m);
    }
    if let Ok(m) = proto::ListRoutesResponse::decode(data) {
        m.routes.iter().for_each(route);
    }
    if let Ok(m) = proto::ListOriginatedRoutesResponse::decode(data) {
        m.routes.iter().for_each(route);
    }
    if let Ok(m) = proto::RouteEvent::decode(data) {
        route_event(&m);
    }
    if let Ok(m) = proto::GetOriginationLimitsResponse::decode(data) {
        origination_limits(&m);
    }
    // A status's details are whatever bytes the trailer held.
    let status = tonic::Status::with_details(tonic::Code::Unknown, "", data.to_vec().into());
    let refusal = crate::error::ClientError::Rpc(status);
    let _ = refusal.origination_limit_exceeded();
    let _ = refusal.wrong_daemon_instance();
    if let Ok(m) = proto::OriginateRouteResponse::decode(data) {
        m.advertised_next_hops.iter().for_each(advertised_next_hop);
    }
    if let Ok(m) = proto::ListStoredPoliciesResponse::decode(data) {
        m.policies.iter().for_each(stored_policy);
    }
    if let Ok(m) = proto::CompleteReplayResponse::decode(data) {
        replay_outcome(m.outcome);
    }
    if let Ok(m) = proto::ValidateRoaResponse::decode(data) {
        roa_validity(m.state);
    }
    if let Ok(m) = proto::GetRpkiStatusResponse::decode(data) {
        let wire = m.clone();
        let status = RpkiStatus::from(m);
        assert_eq!(
            status.last_error.is_none(),
            wire.last_error.is_empty(),
            "last_error"
        );
    }
}

/// The numbers of `GetOriginationLimits` unchanged, with the family they came
/// from; no answer is accepted without both families and the process's ID.
fn origination_limits(wire: &proto::GetOriginationLimitsResponse) {
    let Some(limits) = rejected(OriginationLimits::try_from(wire.clone())) else {
        assert!(
            wire.ipv4.is_none() || wire.ipv6.is_none() || wire.daemon_instance_id.is_empty(),
            "rejected limits the schema allows: {wire:?}"
        );
        return;
    };
    assert_eq!(limits.daemon_instance_id.0, wire.daemon_instance_id);
    for (limit, wire) in [(limits.ipv4, wire.ipv4), (limits.ipv6, wire.ipv6)] {
        let wire = wire.expect("accepted limits without a family");
        assert_eq!(
            (limit.max_routes, limit.originated, limit.in_progress),
            (wire.max_routes, wire.originated, wire.in_progress)
        );
    }
}

/// Formats a rejection: `Display` must not panic on any input either.
fn rejected<T>(result: Result<T, ConvertError>) -> Option<T> {
    result.map_err(|e| e.to_string()).ok()
}

/// Whether `s` is CIDR notation.
fn is_cidr(s: &str) -> bool {
    s.split_once('/').is_some_and(|(address, length)| {
        address.parse::<IpAddr>().is_ok_and(|address| {
            let longest = if address.is_ipv4() { 32 } else { 128 };
            length.chars().all(|c| c.is_ascii_digit())
                && length.parse::<u32>().is_ok_and(|length| length <= longest)
        })
    })
}

/// The address `s` names, by the standard library's parser.
fn address(s: &str) -> IpAddr {
    s.parse()
        .unwrap_or_else(|_| panic!("accepted {s:?}, which is not an address"))
}

// ── Enums: accepted values are declared in the schema, under the same name ──

fn origin(raw: i32, converted: Origin) {
    let declared = proto::Origin::try_from(raw).expect("Origin not in the schema");
    let expected = match declared {
        proto::Origin::Igp => Origin::Igp,
        proto::Origin::Egp => Origin::Egp,
        proto::Origin::Incomplete => Origin::Incomplete,
    };
    assert_eq!(converted, expected, "Origin {raw}");
}

fn route_peer_type(raw: i32, converted: PeerType) {
    let declared = proto::PeerType::try_from(raw).expect("PeerType not in the schema");
    let expected = match declared {
        // A route's peer type is unspecified only for a local route.
        proto::PeerType::Unspecified => PeerType::Local,
        proto::PeerType::External => PeerType::External,
        proto::PeerType::Internal => PeerType::Internal,
        proto::PeerType::ConfedMember => PeerType::ConfedMember,
    };
    assert_eq!(converted, expected, "PeerType {raw}");
}

fn segment_type(raw: i32, converted: AsSegmentType) {
    use proto::as_segment::Type;
    let expected = match Type::try_from(raw).expect("AsSegment.Type not in the schema") {
        Type::Unspecified => panic!("accepted an unspecified AS_PATH segment type"),
        Type::Sequence => AsSegmentType::Sequence,
        Type::Set => AsSegmentType::Set,
        Type::ConfedSequence => AsSegmentType::ConfedSequence,
        Type::ConfedSet => AsSegmentType::ConfedSet,
    };
    assert_eq!(converted, expected, "AsSegment.Type {raw}");
}

fn originated_next_hop(raw: i32, converted: OriginatedNextHop) {
    use proto::OriginatedNextHopMode as W;
    let expected = match W::try_from(raw).expect("OriginatedNextHopMode not in the schema") {
        // The schema names REWRITE the default for UNSPECIFIED.
        W::Unspecified | W::Rewrite => OriginatedNextHop::Rewrite,
        W::Preserve => OriginatedNextHop::Preserve,
    };
    assert_eq!(converted, expected, "OriginatedNextHopMode {raw}");
}

fn session_state(raw: i32, converted: SessionState) {
    let declared = proto::SessionState::try_from(raw).expect("SessionState not in the schema");
    let expected = match declared {
        proto::SessionState::Unspecified | proto::SessionState::Idle => SessionState::Idle,
        proto::SessionState::Established => SessionState::Established,
    };
    assert_eq!(converted, expected, "SessionState {raw}");
}

fn replay_outcome(raw: i32) {
    let Some(converted) = rejected(ReplayOutcome::try_from(raw)) else {
        return;
    };
    let declared = proto::ReplayOutcome::try_from(raw).expect("ReplayOutcome not in the schema");
    let expected = match declared {
        proto::ReplayOutcome::Unspecified => panic!("accepted an unspecified ReplayOutcome"),
        proto::ReplayOutcome::Released => ReplayOutcome::Released,
        proto::ReplayOutcome::AlreadyReleased => ReplayOutcome::AlreadyReleased,
        proto::ReplayOutcome::TimedOut => ReplayOutcome::TimedOut,
        proto::ReplayOutcome::NotEnabled => ReplayOutcome::NotEnabled,
    };
    assert_eq!(converted, expected, "ReplayOutcome {raw}");
}

fn roa_validity(raw: i32) {
    let Some(converted) = rejected(RoaValidity::try_from(raw)) else {
        return;
    };
    let declared =
        proto::RoaValidityState::try_from(raw).expect("RoaValidityState not in the schema");
    let expected = match declared {
        proto::RoaValidityState::Valid => RoaValidity::Valid,
        proto::RoaValidityState::Invalid => RoaValidity::Invalid,
        proto::RoaValidityState::Unspecified => panic!("accepted an unspecified ROA state"),
        proto::RoaValidityState::NotFound => RoaValidity::NotFound,
    };
    assert_eq!(converted, expected, "RoaValidityState {raw}");
}

/// `Some(accept)` for ACCEPT or REJECT, `None` for UNSPECIFIED.
fn policy_action(raw: i32) -> Option<bool> {
    match proto::PolicyAction::try_from(raw).expect("PolicyAction not in the schema") {
        proto::PolicyAction::Unspecified => None,
        proto::PolicyAction::Accept => Some(true),
        proto::PolicyAction::Reject => Some(false),
    }
}

// ── Messages ────────────────────────────────────────────────────────────────
//
// `check_*` compares a converted value with the wire message it came from.
// Each destructures the converted value, so a new field is a compile error
// here until it is checked.

/// `wire` is nested in a message that converted: the nested type's own
/// conversion must accept it too.
fn accepted_alone<W: Clone, D: TryFrom<W>>(wire: &W, what: &str) {
    assert!(
        D::try_from(wire.clone()).is_ok(),
        "accepted a nested {what} that is rejected on its own"
    );
}

/// Same length, and each converted element checked against its wire element.
fn check_each<W, D>(wire: &[W], converted: &[D], check: fn(&W, &D)) {
    assert_eq!(converted.len(), wire.len(), "element count");
    for (wire, converted) in wire.iter().zip(converted) {
        check(wire, converted);
    }
}

fn route(wire: &proto::Route) {
    if let Some(r) = rejected(Route::try_from(wire.clone())) {
        check_route(wire, &r);
    }
}

fn check_route(wire: &proto::Route, r: &Route) {
    let Route {
        prefix,
        peer_address,
        peer_type,
        next_hop,
        as_path,
        origin: converted_origin,
        local_pref,
        med,
        communities,
        large_communities,
        extended_communities,
        atomic_aggregate,
        aggregator,
        advertised_next_hops,
        next_hop_required,
    } = r;
    assert!(is_cidr(&wire.prefix), "accepted prefix {:?}", wire.prefix);
    assert_eq!(prefix, &wire.prefix);
    assert_eq!(
        wire.peer_address == "local",
        wire.peer_type == proto::PeerType::Unspecified as i32,
        "a route is local by address and by type, or by neither"
    );
    if wire.peer_address == "local" {
        assert_eq!(*peer_address, None, "route peer \"local\"");
    } else {
        assert_eq!(*peer_address, Some(address(&wire.peer_address)));
    }
    route_peer_type(wire.peer_type, *peer_type);
    if wire.next_hop.is_empty() {
        assert_eq!(*next_hop, None, "empty next_hop");
    } else {
        assert_eq!(*next_hop, Some(address(&wire.next_hop)));
    }
    check_each(&wire.as_path, as_path, check_segment);
    origin(wire.origin, *converted_origin);
    assert_eq!((*local_pref, *med), (wire.local_pref, wire.med));
    assert_eq!(communities, &wire.communities);
    check_each(&wire.large_communities, large_communities, |w, lc| {
        let LargeCommunity {
            global_admin,
            local_data1,
            local_data2,
        } = lc;
        assert_eq!(
            (*global_admin, *local_data1, *local_data2),
            (w.global_admin, w.local_data1, w.local_data2)
        );
    });
    // RFC 4360 §2: each extended community is 8 octets, carried unchanged.
    check_each(&wire.extended_communities, extended_communities, |w, ec| {
        assert_eq!(&ec[..], &w[..], "extended community");
    });
    assert_eq!(*atomic_aggregate, wire.atomic_aggregate);
    match (aggregator, &wire.aggregator) {
        (None, None) => {}
        (Some(a), Some(w)) => {
            accepted_alone::<_, Aggregator>(w, "aggregator");
            let Aggregator { asn, address: a } = a;
            assert_eq!((*asn, *a), (w.asn, address(&w.address)));
        }
        _ => panic!("aggregator presence changed"),
    }
    check_each(
        &wire.advertised_next_hops,
        advertised_next_hops,
        check_advertised_next_hop,
    );
    assert_eq!(*next_hop_required, wire.next_hop_required);
}

fn check_segment(wire: &proto::AsSegment, segment: &AsSegment) {
    accepted_alone::<_, AsSegment>(wire, "AS_PATH segment");
    let AsSegment { kind, asns } = segment;
    segment_type(wire.r#type, *kind);
    assert_eq!(asns, &wire.asns);
}

fn advertised_next_hop(wire: &proto::AdvertisedNextHop) {
    if let Some(a) = rejected(AdvertisedNextHop::try_from(wire.clone())) {
        check_advertised_next_hop(wire, &a);
    }
}

fn check_advertised_next_hop(wire: &proto::AdvertisedNextHop, a: &AdvertisedNextHop) {
    accepted_alone::<_, AdvertisedNextHop>(wire, "advertised next hop");
    let AdvertisedNextHop {
        peer_address,
        next_hop,
    } = a;
    assert_eq!(*peer_address, address(&wire.peer_address));
    assert_eq!(*next_hop, address(&wire.next_hop));
}

fn peer_state(wire: &proto::PeerState) {
    if let Some(p) = rejected(PeerState::try_from(wire.clone())) {
        check_peer_state(wire, &p);
    }
}

fn check_peer_state(wire: &proto::PeerState, p: &PeerState) {
    let PeerState {
        address: peer_address,
        remote_as,
        local_as,
        session_state: state,
        peer_type,
        hold_time,
        uptime_seconds,
        prefixes_received,
        prefixes_accepted,
        prefixes_advertised,
        eor_ipv4_received,
        eor_ipv6_received,
        peer_gr_restart_time,
        configured_role,
        negotiated_role,
        originated_next_hop_v4,
        originated_next_hop_v6,
        opened_without_capabilities,
        send_rate_limit,
    } = p;
    assert_eq!(*send_rate_limit, wire.send_rate_limit);
    assert_eq!(
        *opened_without_capabilities,
        wire.opened_without_capabilities
    );
    assert_eq!(*peer_address, address(&wire.address));
    session_state(wire.session_state, *state);
    // A peer is never local, and UNSPECIFIED says there is no session. A
    // value outside the schema is not the same as that.
    let declared = proto::PeerType::try_from(wire.peer_type);
    let expected_type = match declared.expect("accepted an undeclared PeerType") {
        proto::PeerType::External => Some(PeerType::External),
        proto::PeerType::Internal => Some(PeerType::Internal),
        proto::PeerType::ConfedMember => Some(PeerType::ConfedMember),
        proto::PeerType::Unspecified => None,
    };
    assert_eq!(*peer_type, expected_type, "PeerType {}", wire.peer_type);
    assert_eq!(
        (*remote_as, *local_as, *hold_time, *uptime_seconds),
        (
            wire.remote_as,
            wire.local_as,
            wire.hold_time,
            wire.uptime_seconds
        )
    );
    assert_eq!(
        (*prefixes_received, *prefixes_accepted, *prefixes_advertised),
        (
            wire.prefixes_received,
            wire.prefixes_accepted,
            wire.prefixes_advertised
        )
    );
    assert_eq!(
        (
            *eor_ipv4_received,
            *eor_ipv6_received,
            *peer_gr_restart_time
        ),
        (
            wire.eor_ipv4_received,
            wire.eor_ipv6_received,
            wire.peer_gr_restart_time
        )
    );
    assert_eq!(
        configured_role.as_deref().unwrap_or_default(),
        wire.configured_role
    );
    assert!(
        configured_role.as_deref() != Some(""),
        "empty configured_role"
    );
    assert_eq!(
        negotiated_role.as_deref().unwrap_or_default(),
        wire.negotiated_role
    );
    assert!(
        negotiated_role.as_deref() != Some(""),
        "empty negotiated_role"
    );
    originated_next_hop(wire.originated_next_hop_v4, *originated_next_hop_v4);
    originated_next_hop(wire.originated_next_hop_v6, *originated_next_hop_v6);
}

fn route_event(wire: &proto::RouteEvent) {
    if let Some(e) = rejected(RouteEvent::try_from(wire.clone())) {
        check_route_event(wire, &e);
    } else {
        assert!(
            !route_event_is_in_contract(wire),
            "rejected a RouteEvent the schema allows: {wire:?}"
        );
    }
}

/// Whether the schema allows this event: "`route`: Present for CURRENT and
/// ANNOUNCED; absent for WITHDRAWN and END_INITIAL. `withdrawn_prefix`:
/// Present for WITHDRAWN; absent otherwise."
fn route_event_is_in_contract(wire: &proto::RouteEvent) -> bool {
    use proto::RouteEventType as W;
    let route_ok = |w: &proto::Route| Route::try_from(w.clone()).is_ok();
    match (
        W::try_from(wire.r#type),
        &wire.route,
        &wire.withdrawn_prefix,
    ) {
        (Ok(W::Current | W::Announced), Some(route), None) => route_ok(route),
        (Ok(W::Withdrawn), None, Some(prefix)) => is_cidr(prefix),
        (Ok(W::EndInitial), None, None) => true,
        _ => false,
    }
}

fn check_route_event(wire: &proto::RouteEvent, e: &RouteEvent) {
    use proto::RouteEventType as W;
    assert!(
        route_event_is_in_contract(wire),
        "accepted a RouteEvent the schema rules out: {wire:?}"
    );
    let kind = W::try_from(wire.r#type).expect("RouteEventType not in the schema");
    match e {
        RouteEvent::Current(r) | RouteEvent::Announced(r) => {
            let expected = if matches!(e, RouteEvent::Current(_)) {
                W::Current
            } else {
                W::Announced
            };
            assert_eq!(kind, expected, "RouteEventType {}", wire.r#type);
            let w = wire.route.as_ref().expect("route presence changed");
            accepted_alone::<_, Route>(w, "route");
            check_route(w, r);
        }
        RouteEvent::Withdrawn(prefix) => {
            assert_eq!(kind, W::Withdrawn, "RouteEventType {}", wire.r#type);
            assert_eq!(Some(prefix.as_str()), wire.withdrawn_prefix.as_deref());
        }
        RouteEvent::EndInitial => assert_eq!(kind, W::EndInitial),
        RouteEvent::Instance(_) => panic!("a message became the event for its process"),
    }
}

fn peer_event(wire: &proto::PeerEvent) {
    if let Some(e) = rejected(PeerEvent::try_from(wire.clone())) {
        check_peer_event(wire, &e);
    } else {
        assert!(
            !peer_event_is_in_contract(wire),
            "rejected a PeerEvent the schema allows: {wire:?}"
        );
    }
}

/// Whether the schema allows this event: `peer` is "Present for CURRENT,
/// CHANGED and REMOVED; absent for END_INITIAL."
fn peer_event_is_in_contract(wire: &proto::PeerEvent) -> bool {
    use proto::PeerEventType as W;
    match (W::try_from(wire.r#type), &wire.peer) {
        (Ok(W::Current | W::Changed | W::Removed), Some(peer)) => {
            PeerState::try_from(peer.clone()).is_ok()
        }
        (Ok(W::EndInitial), None) => true,
        _ => false,
    }
}

fn check_peer_event(wire: &proto::PeerEvent, e: &PeerEvent) {
    use proto::PeerEventType as W;
    assert!(
        peer_event_is_in_contract(wire),
        "accepted a PeerEvent the schema rules out: {wire:?}"
    );
    let (expected, peer) = match e {
        PeerEvent::Current(p) => (W::Current, Some(p)),
        PeerEvent::Changed(p) => (W::Changed, Some(p)),
        PeerEvent::Removed(p) => (W::Removed, Some(p)),
        PeerEvent::EndInitial => (W::EndInitial, None),
        PeerEvent::Instance(_) => panic!("a message became the event for its process"),
    };
    assert_eq!(
        W::try_from(wire.r#type),
        Ok(expected),
        "PeerEventType {}",
        wire.r#type
    );
    if let Some(p) = peer {
        let w = wire.peer.as_ref().expect("peer presence changed");
        accepted_alone::<_, PeerState>(w, "peer");
        check_peer_state(w, p);
    }
}

/// `route` is "present only when found is true".
fn route_response(wire: &proto::RouteResponse) {
    let route_ok = wire
        .route
        .as_ref()
        .is_some_and(|w| Route::try_from(w.clone()).is_ok());
    match crate::convert::best_route(wire.clone()) {
        Ok(Some(r)) => {
            assert!(wire.found && route_ok, "accepted {wire:?}");
            check_route(wire.route.as_ref().expect("found a route"), &r);
        }
        Ok(None) => assert!(!wire.found && wire.route.is_none(), "dropped a route"),
        Err(_) => assert!(
            wire.found != wire.route.is_some() || (wire.found && !route_ok),
            "rejected a RouteResponse the schema allows: {wire:?}"
        ),
    }
}

fn stored_policy(wire: &proto::StoredPolicy) {
    let Some(p) = rejected(StoredPolicy::try_from(wire.clone())) else {
        return;
    };
    let StoredPolicy {
        peer,
        direction,
        accept,
        in_force_ipv4,
        in_force_ipv6,
        definition_changed,
    } = p;
    assert_eq!(peer, address(&wire.peer_address));
    let expected = match proto::PolicyDirection::try_from(wire.direction) {
        Ok(proto::PolicyDirection::Import) => PolicyDirection::Import,
        Ok(proto::PolicyDirection::Export) => PolicyDirection::Export,
        other => panic!("accepted PolicyDirection {other:?}"),
    };
    assert_eq!(direction, expected);
    assert_eq!(
        Some(accept),
        policy_action(wire.action),
        "a stored action is ACCEPT or REJECT"
    );
    assert_eq!(in_force_ipv4, policy_action(wire.effective_ipv4));
    assert_eq!(in_force_ipv6, policy_action(wire.effective_ipv6));
    assert_eq!(definition_changed, wire.definition_changed);
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn route_with(extended: Vec<Vec<u8>>, peer_address: &str) -> proto::Route {
        proto::Route {
            prefix: "192.0.2.0/24".into(),
            peer_address: peer_address.into(),
            peer_type: if peer_address == "local" {
                proto::PeerType::Unspecified
            } else {
                proto::PeerType::External
            } as i32,
            next_hop: "192.0.2.1".into(),
            as_path: vec![proto::AsSegment {
                r#type: proto::as_segment::Type::Sequence as i32,
                asns: vec![64_496],
            }],
            origin: proto::Origin::Incomplete as i32,
            local_pref: None,
            med: Some(5),
            communities: vec![1],
            large_communities: vec![],
            extended_communities: extended,
            atomic_aggregate: false,
            aggregator: Some(proto::Aggregator {
                asn: 64_496,
                address: "2001:db8::1".into(),
            }),
            advertised_next_hops: vec![proto::AdvertisedNextHop {
                peer_address: "198.51.100.7".into(),
                next_hop: "192.0.2.254".into(),
            }],
            next_hop_required: true,
        }
    }

    fn peer_with(address: &str) -> proto::PeerState {
        proto::PeerState {
            address: address.into(),
            remote_as: 64_497,
            session_state: proto::SessionState::Established as i32,
            peer_type: proto::PeerType::Internal as i32,
            negotiated_role: "customer".into(),
            originated_next_hop_v4: proto::OriginatedNextHopMode::Preserve as i32,
            ..Default::default()
        }
    }

    /// Whether `check` panics, with the panic message kept off the output.
    fn detects(check: impl FnOnce() + std::panic::UnwindSafe) -> bool {
        std::panic::catch_unwind(check).is_err()
    }

    /// Regression for the review of #372: a wrapper's own nested result is
    /// checked, so corrupting the route, peer or next hop *inside* a
    /// converted event or result fails the oracle even though the wire
    /// message (and its standalone conversion) is fine.
    #[test]
    fn corruption_inside_a_wrapper_is_detected() {
        let route_wire = proto::RouteEvent {
            r#type: proto::RouteEventType::Announced as i32,
            route: Some(route_with(vec![], "192.0.2.1")),
            withdrawn_prefix: None,
            daemon_instance_id: String::new(),
        };
        let good = RouteEvent::try_from(route_wire.clone()).unwrap();
        check_route_event(&route_wire, &good);
        let corruptions: [fn(&mut Route); 5] = [
            |r| r.prefix = "203.0.113.0/24".parse().unwrap(),
            |r| r.next_hop = None,
            |r| r.advertised_next_hops[0].next_hop = "192.0.2.253".parse().unwrap(),
            |r| r.aggregator.as_mut().unwrap().asn += 1,
            |r| r.next_hop_required = !r.next_hop_required,
        ];
        let RouteEvent::Announced(route) = &good else {
            panic!("{good:?}");
        };
        for corrupt in corruptions {
            let mut bad = route.clone();
            corrupt(&mut bad);
            let bad = RouteEvent::Announced(bad);
            assert!(detects(|| check_route_event(&route_wire, &bad)), "{bad:?}");
        }
        // The right payload under another event's name.
        let renamed = RouteEvent::Current(route.clone());
        assert!(detects(|| check_route_event(&route_wire, &renamed)));

        let peer_wire = proto::PeerEvent {
            r#type: proto::PeerEventType::Changed as i32,
            peer: Some(peer_with("192.0.2.9")),
            daemon_instance_id: String::new(),
        };
        let good = PeerEvent::try_from(peer_wire.clone()).unwrap();
        check_peer_event(&peer_wire, &good);
        let corruptions: [fn(&mut PeerState); 6] = [
            |p| p.address = "192.0.2.10".parse().unwrap(),
            |p| p.remote_as += 1,
            |p| p.originated_next_hop_v4 = OriginatedNextHop::Rewrite,
            |p| p.negotiated_role = None,
            |p| p.opened_without_capabilities ^= true,
            |p| p.send_rate_limit = Some(1),
        ];
        let PeerEvent::Changed(peer) = &good else {
            panic!("{good:?}");
        };
        for corrupt in corruptions {
            let mut bad = peer.clone();
            corrupt(&mut bad);
            let bad = PeerEvent::Changed(bad);
            assert!(detects(|| check_peer_event(&peer_wire, &bad)), "{bad:?}");
        }
        let renamed = PeerEvent::Removed(peer.clone());
        assert!(detects(|| check_peer_event(&peer_wire, &renamed)));
    }

    /// A wrapper may not accept a nested value its own conversion rejects,
    /// even if the wrapper passes it through unchanged.
    #[test]
    fn a_nested_value_rejected_alone_fails_the_oracle() {
        let mut route = route_with(vec![], "192.0.2.1");
        route.origin = 3;
        let wire = proto::RouteEvent {
            r#type: proto::RouteEventType::Announced as i32,
            route: Some(route),
            withdrawn_prefix: None,
            daemon_instance_id: String::new(),
        };
        let mut lenient = RouteEvent::try_from(proto::RouteEvent {
            route: Some(route_with(vec![], "192.0.2.1")),
            ..wire.clone()
        })
        .unwrap();
        let RouteEvent::Announced(route) = &mut lenient else {
            panic!("{lenient:?}");
        };
        route.origin = Origin::Incomplete;
        assert!(detects(|| check_route_event(&wire, &lenient)));
    }

    /// A conversion that let a payload the schema rules out through, by
    /// dropping the extra field, fails the oracle.
    #[test]
    fn a_dropped_extra_payload_fails_the_oracle() {
        let wire = proto::RouteEvent {
            r#type: proto::RouteEventType::EndInitial as i32,
            route: Some(route_with(vec![], "192.0.2.1")),
            withdrawn_prefix: None,
            daemon_instance_id: String::new(),
        };
        assert!(detects(|| check_route_event(
            &wire,
            &RouteEvent::EndInitial
        )));
        let wire = proto::PeerEvent {
            r#type: proto::PeerEventType::EndInitial as i32,
            peer: Some(peer_with("192.0.2.9")),
            daemon_instance_id: String::new(),
        };
        assert!(detects(|| check_peer_event(&wire, &PeerEvent::EndInitial)));
    }

    /// Well-formed responses of every kind pass the checks.
    #[test]
    fn valid_responses_pass() {
        let routes = proto::ListRoutesResponse {
            routes: vec![
                route_with(vec![vec![0, 2, 0, 1, 0, 0, 0, 1]], "198.51.100.7"),
                route_with(vec![], "local"),
            ],
            next_page_token: String::new(),
        };
        convert_responses(&routes.encode_to_vec());
        let event = proto::PeerEvent {
            r#type: proto::PeerEventType::Changed as i32,
            peer: Some(proto::PeerState {
                address: "192.0.2.9".into(),
                session_state: proto::SessionState::Established as i32,
                peer_type: proto::PeerType::Internal as i32,
                negotiated_role: "customer".into(),
                ..Default::default()
            }),
            daemon_instance_id: String::new(),
        };
        convert_responses(&event.encode_to_vec());
        let policies = proto::ListStoredPoliciesResponse {
            policies: vec![proto::StoredPolicy {
                peer_address: "192.0.2.9".into(),
                direction: proto::PolicyDirection::Export as i32,
                action: proto::PolicyAction::Reject as i32,
                effective_ipv4: proto::PolicyAction::Accept as i32,
                effective_ipv6: proto::PolicyAction::Unspecified as i32,
                definition_changed: true,
            }],
        };
        convert_responses(&policies.encode_to_vec());
        let originated = proto::OriginateRouteResponse {
            persistence: 0,
            advertised_next_hops: route_with(vec![], "local").advertised_next_hops,
        };
        convert_responses(&originated.encode_to_vec());
    }

    /// Conversions reject what the schema and RFC 4360 rule out, so the
    /// checks above never see it accepted.
    #[test]
    fn out_of_contract_routes_are_rejected() {
        for bad in [
            route_with(vec![vec![0; 7]], "192.0.2.1"),
            route_with(vec![vec![0; 9]], "192.0.2.1"),
            route_with(vec![], "not-an-address"),
            proto::Route {
                origin: 3,
                ..route_with(vec![], "local")
            },
        ] {
            assert!(Route::try_from(bad).is_err());
        }
    }

    proptest! {
        /// Arbitrary bytes, as a faulty daemon could send, never panic. The
        /// fuzz target `client_convert` runs the same function with coverage
        /// guidance; this runs it on every `cargo test`.
        #[test]
        fn arbitrary_bytes_never_break_an_invariant(
            data in proptest::collection::vec(any::<u8>(), 0..512)
        ) {
            convert_responses(&data);
        }

        /// Random bytes seldom decode to a nested message, so this builds
        /// routes and events from the values that matter: enum numbers just
        /// past each end of the schema's range, addresses valid and not, and
        /// extended communities of every length around 8.
        #[test]
        fn structured_responses_never_break_an_invariant(
            enums in proptest::collection::vec(-1i32..7, 4),
            peer in prop::sample::select(vec!["local", "", "192.0.2.1", "2001:db8::2", "::ffff:192.0.2.3", "192.0.2.256", "LOCAL"]),
            next_hop in prop::sample::select(vec!["", "0.0.0.0", "fe80::1%eth0", "198.51.100.1", "x"]),
            extended in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 6..11), 0..3),
            with_route in any::<bool>(),
            withdrawn in prop::sample::select(vec![
                None,
                Some("192.0.2.0/24"),
                Some("2001:db8::/129"),
                Some("not-a-prefix"),
            ]),
            prefix in prop::sample::select(vec!["192.0.2.0/24", "192.0.2.0", "::/0"]),
        ) {
            let route = proto::Route {
                prefix: prefix.into(),
                peer_type: enums[0],
                origin: enums[1],
                next_hop: next_hop.into(),
                as_path: vec![proto::AsSegment { r#type: enums[2], asns: vec![1, 2] }],
                ..route_with(extended, peer)
            };
            let event = proto::RouteEvent {
                r#type: enums[3],
                route: with_route.then_some(route),
                withdrawn_prefix: withdrawn.map(str::to_owned), daemon_instance_id: String::new() };
            convert_responses(&event.encode_to_vec());
        }

        /// The same for peer events, whose nested peer converts often.
        #[test]
        fn structured_peer_events_never_break_an_invariant(
            enums in proptest::collection::vec(-1i32..7, 5),
            address in prop::sample::select(vec!["", "192.0.2.9", "2001:db8::9", "192.0.2", "local"]),
            role in prop::sample::select(vec!["", "customer"]),
            remote_as in any::<u32>(),
            with_peer in any::<bool>(),
        ) {
            let peer = proto::PeerState {
                session_state: enums[0],
                peer_type: enums[1],
                originated_next_hop_v4: enums[2],
                originated_next_hop_v6: enums[3],
                remote_as,
                configured_role: role.into(),
                ..peer_with(address)
            };
            let event = proto::PeerEvent {
                r#type: enums[4],
                peer: with_peer.then_some(peer), daemon_instance_id: String::new() };
            convert_responses(&event.encode_to_vec());
            let response = proto::RouteResponse {
                found: with_peer,
                route: (remote_as % 2 == 0).then(|| route_with(vec![], address)),
            };
            convert_responses(&response.encode_to_vec());
        }

        /// And origination results, whose next hops must both parse.
        #[test]
        fn structured_origination_results_never_break_an_invariant(
            peers in proptest::collection::vec(prop::sample::select(vec!["192.0.2.1", "2001:db8::1", "", "x"]), 0..3),
            next_hop in prop::sample::select(vec!["192.0.2.254", "fe80::1", "", "1.2.3"]),
        ) {
            let response = proto::OriginateRouteResponse {
                persistence: 0,
                advertised_next_hops: peers
                    .iter()
                    .map(|p| proto::AdvertisedNextHop {
                        peer_address: (*p).into(),
                        next_hop: next_hop.into(),
                    })
                    .collect(),
            };
            convert_responses(&response.encode_to_vec());
        }
    }
}
