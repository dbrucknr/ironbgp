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
//! - `str::parse::<IpAddr>` for address strings. A converted address is the
//!   one the wire string names; the route peer `"local"` (documented on
//!   `Route.peer_address` in the schema) and an empty `next_hop` are absent.
//!
//! The conversions do not have to accept everything these sources allow: an
//! `UNSPECIFIED` value may be rejected. They must not accept anything else,
//! or change what they accept.

use std::net::IpAddr;

use prost::Message;

use crate::{
    error::ConvertError,
    proto,
    types::{
        AsSegmentType, Origin, PeerEvent, PeerEventType, PeerState, PeerType, PolicyDirection,
        ReplayOutcome, RoaValidity, Route, RouteEvent, RouteEventType, RpkiStatus, SessionState,
        StoredPolicy,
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

/// Formats a rejection: `Display` must not panic on any input either.
fn rejected<T>(result: Result<T, ConvertError>) -> Option<T> {
    result.map_err(|e| e.to_string()).ok()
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
        proto::RoaValidityState::Unspecified | proto::RoaValidityState::NotFound => {
            RoaValidity::NotFound
        }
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

fn route(wire: &proto::Route) {
    let Some(r) = rejected(Route::try_from(wire.clone())) else {
        return;
    };
    assert_eq!(r.prefix, wire.prefix);
    if wire.peer_address == "local" {
        assert_eq!(r.peer_address, None, "route peer \"local\"");
    } else {
        assert_eq!(r.peer_address, Some(address(&wire.peer_address)));
    }
    route_peer_type(wire.peer_type, r.peer_type);
    if wire.next_hop.is_empty() {
        assert_eq!(r.next_hop, None, "empty next_hop");
    } else {
        assert_eq!(r.next_hop, Some(address(&wire.next_hop)));
    }
    assert_eq!(r.as_path.len(), wire.as_path.len());
    for (segment, wire) in r.as_path.iter().zip(&wire.as_path) {
        segment_type(wire.r#type, segment.kind);
        assert_eq!(segment.asns, wire.asns);
    }
    origin(wire.origin, r.origin);
    assert_eq!((r.local_pref, r.med), (wire.local_pref, wire.med));
    assert_eq!(r.communities, wire.communities);
    assert_eq!(r.large_communities.len(), wire.large_communities.len());
    for (lc, wire) in r.large_communities.iter().zip(&wire.large_communities) {
        assert_eq!(
            (lc.global_admin, lc.local_data1, lc.local_data2),
            (wire.global_admin, wire.local_data1, wire.local_data2)
        );
    }
    // RFC 4360 §2: each extended community is 8 octets, carried unchanged.
    assert_eq!(
        r.extended_communities.len(),
        wire.extended_communities.len()
    );
    for (ec, wire) in r
        .extended_communities
        .iter()
        .zip(&wire.extended_communities)
    {
        assert_eq!(&ec[..], &wire[..], "extended community");
    }
    assert_eq!(r.atomic_aggregate, wire.atomic_aggregate);
    match (&r.aggregator, &wire.aggregator) {
        (None, None) => {}
        (Some(a), Some(w)) => {
            assert_eq!((a.asn, a.address), (w.asn, address(&w.address)));
        }
        _ => panic!("aggregator presence changed"),
    }
}

fn peer_state(wire: &proto::PeerState) {
    let Some(p) = rejected(PeerState::try_from(wire.clone())) else {
        return;
    };
    assert_eq!(p.address, address(&wire.address));
    session_state(wire.session_state, p.session_state);
    // A peer is never local; an undeclared or unspecified type is unknown.
    let expected_type = match proto::PeerType::try_from(wire.peer_type) {
        Ok(proto::PeerType::External) => Some(PeerType::External),
        Ok(proto::PeerType::Internal) => Some(PeerType::Internal),
        Ok(proto::PeerType::ConfedMember) => Some(PeerType::ConfedMember),
        Ok(proto::PeerType::Unspecified) | Err(_) => None,
    };
    assert_eq!(p.peer_type, expected_type, "PeerType {}", wire.peer_type);
    assert_eq!(
        (p.remote_as, p.local_as, p.hold_time, p.uptime_seconds),
        (
            wire.remote_as,
            wire.local_as,
            wire.hold_time,
            wire.uptime_seconds
        )
    );
    assert_eq!(
        (
            p.prefixes_received,
            p.prefixes_accepted,
            p.prefixes_advertised
        ),
        (
            wire.prefixes_received,
            wire.prefixes_accepted,
            wire.prefixes_advertised
        )
    );
    assert_eq!(
        p.configured_role.as_deref().unwrap_or_default(),
        wire.configured_role
    );
    assert_eq!(
        p.negotiated_role.as_deref().unwrap_or_default(),
        wire.negotiated_role
    );
}

fn route_event(wire: &proto::RouteEvent) {
    use proto::RouteEventType as W;
    let Some(e) = rejected(RouteEvent::try_from(wire.clone())) else {
        return;
    };
    let expected = match W::try_from(wire.r#type).expect("RouteEventType not in the schema") {
        W::Unspecified => panic!("accepted an unspecified RouteEventType"),
        W::Current => RouteEventType::Current,
        W::EndInitial => RouteEventType::EndInitial,
        W::Announced => RouteEventType::Announced,
        W::Withdrawn => RouteEventType::Withdrawn,
    };
    assert_eq!(e.event_type, expected, "RouteEventType {}", wire.r#type);
    assert_eq!(e.withdrawn_prefix, wire.withdrawn_prefix);
    assert_eq!(e.route.is_some(), wire.route.is_some(), "route presence");
    // The event's route is checked like any other.
    wire.route.iter().for_each(route);
}

fn peer_event(wire: &proto::PeerEvent) {
    use proto::PeerEventType as W;
    let Some(e) = rejected(PeerEvent::try_from(wire.clone())) else {
        return;
    };
    let expected = match W::try_from(wire.r#type).expect("PeerEventType not in the schema") {
        W::Unspecified => panic!("accepted an unspecified PeerEventType"),
        W::Current => PeerEventType::Current,
        W::EndInitial => PeerEventType::EndInitial,
        W::Changed => PeerEventType::Changed,
        W::Removed => PeerEventType::Removed,
    };
    assert_eq!(e.event_type, expected, "PeerEventType {}", wire.r#type);
    assert_eq!(e.peer.is_some(), wire.peer.is_some(), "peer presence");
    wire.peer.iter().for_each(peer_state);
}

fn stored_policy(wire: &proto::StoredPolicy) {
    let Some(p) = rejected(StoredPolicy::try_from(wire.clone())) else {
        return;
    };
    assert_eq!(p.peer, address(&wire.peer_address));
    let direction = match proto::PolicyDirection::try_from(wire.direction) {
        Ok(proto::PolicyDirection::Import) => PolicyDirection::Import,
        Ok(proto::PolicyDirection::Export) => PolicyDirection::Export,
        other => panic!("accepted PolicyDirection {other:?}"),
    };
    assert_eq!(p.direction, direction);
    assert_eq!(
        Some(p.accept),
        policy_action(wire.action),
        "a stored action is ACCEPT or REJECT"
    );
    assert_eq!(p.in_force_ipv4, policy_action(wire.effective_ipv4));
    assert_eq!(p.in_force_ipv6, policy_action(wire.effective_ipv6));
    assert_eq!(p.definition_changed, wire.definition_changed);
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn route_with(extended: Vec<Vec<u8>>, peer_address: &str) -> proto::Route {
        proto::Route {
            prefix: "192.0.2.0/24".into(),
            peer_address: peer_address.into(),
            peer_type: proto::PeerType::External as i32,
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
        }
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
        ) {
            let route = proto::Route {
                peer_type: enums[0],
                origin: enums[1],
                next_hop: next_hop.into(),
                as_path: vec![proto::AsSegment { r#type: enums[2], asns: vec![1, 2] }],
                ..route_with(extended, peer)
            };
            let event = proto::RouteEvent {
                r#type: enums[3],
                route: with_route.then_some(route),
                withdrawn_prefix: (!with_route).then(|| "192.0.2.0/24".into()),
            };
            convert_responses(&event.encode_to_vec());
        }
    }
}
