//! Conversions from generated proto types to [`crate::types`] domain objects.

use std::net::IpAddr;

use crate::types::{
    DaemonInstanceId, EndOfRibStatus, ExportAction, ExportDelivery, ExportEligibility,
    ExportFamilyScope, ExportPending, ExportQueue, ExportReadback, ExportScope, ExportStatus,
    ExportSuppression, ExportWalk, OriginatedRequest, OriginationLimit, OriginationLimits,
    RouteSource,
};
use crate::{
    error::ConvertError,
    proto,
    types::{
        AddPeerParams, AdvertisedNextHop, Aggregator, AsSegment, AsSegmentType, BgpRole,
        LargeCommunity, Md5Password, NextHopRequirement, Origin, OriginateRouteParams,
        OriginatedNextHop, PeerEvent, PeerState, PeerType, PolicyDirection, Prefix, ReplayOutcome,
        RoaValidity, Route, RouteEvent, RpkiStatus, SessionState, StoredPolicy,
    },
};

// ── Helpers ───────────────────────────────────────────────────────────────────

/// `None` for "unspecified", `Some(true)` for accept.
fn accepts(action: i32) -> Result<Option<bool>, ConvertError> {
    match proto::PolicyAction::try_from(action) {
        Ok(proto::PolicyAction::Unspecified) => Ok(None),
        Ok(proto::PolicyAction::Accept) => Ok(Some(true)),
        Ok(proto::PolicyAction::Reject) => Ok(Some(false)),
        Err(_) => Err(ConvertError::UnknownEnumValue("PolicyAction", action)),
    }
}

impl TryFrom<proto::StoredPolicy> for StoredPolicy {
    type Error = ConvertError;

    fn try_from(p: proto::StoredPolicy) -> Result<Self, Self::Error> {
        let direction = match proto::PolicyDirection::try_from(p.direction) {
            Ok(proto::PolicyDirection::Import) => PolicyDirection::Import,
            Ok(proto::PolicyDirection::Export) => PolicyDirection::Export,
            _ => {
                return Err(ConvertError::UnknownEnumValue(
                    "PolicyDirection",
                    p.direction,
                ));
            }
        };
        Ok(Self {
            peer: parse_addr(&p.peer_address)?,
            direction,
            accept: accepts(p.action)?
                .ok_or(ConvertError::UnknownEnumValue("PolicyAction", p.action))?,
            in_force_ipv4: accepts(p.effective_ipv4)?,
            in_force_ipv6: accepts(p.effective_ipv6)?,
            definition_changed: p.definition_changed,
        })
    }
}

fn parse_addr(s: &str) -> Result<IpAddr, ConvertError> {
    s.parse()
        .map_err(|_| ConvertError::InvalidAddress(s.to_owned()))
}

fn parse_addr_opt(s: &str) -> Result<Option<IpAddr>, ConvertError> {
    if s.is_empty() {
        Ok(None)
    } else {
        s.parse()
            .map(Some)
            .map_err(|_| ConvertError::InvalidAddress(s.to_owned()))
    }
}

fn parse_prefix(s: String) -> Result<Prefix, ConvertError> {
    Prefix::try_from(s).map_err(|e| ConvertError::InvalidPrefix(e.0))
}

/// A field `message` must carry.
fn required<T>(
    value: Option<T>,
    message: &'static str,
    field: &'static str,
) -> Result<T, ConvertError> {
    value.ok_or(ConvertError::MissingField { message, field })
}

/// A field `message` must not carry.
fn forbidden<T>(
    value: Option<&T>,
    message: &'static str,
    field: &'static str,
) -> Result<(), ConvertError> {
    match value {
        None => Ok(()),
        Some(_) => Err(ConvertError::UnexpectedField { message, field }),
    }
}

/// Parse a route peer address: "local" → None (locally originated route),
/// any other string → Some(IpAddr) or an error.
fn parse_route_peer(s: &str) -> Result<Option<IpAddr>, ConvertError> {
    if s == "local" {
        Ok(None)
    } else {
        parse_addr(s).map(Some)
    }
}

// ── SessionState ──────────────────────────────────────────────────────────────

impl TryFrom<i32> for ReplayOutcome {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, ConvertError> {
        match proto::ReplayOutcome::try_from(value) {
            Ok(proto::ReplayOutcome::Released) => Ok(Self::Released),
            Ok(proto::ReplayOutcome::AlreadyReleased) => Ok(Self::AlreadyReleased),
            Ok(proto::ReplayOutcome::TimedOut) => Ok(Self::TimedOut),
            Ok(proto::ReplayOutcome::NotEnabled) => Ok(Self::NotEnabled),
            Ok(proto::ReplayOutcome::Unspecified) | Err(_) => {
                Err(ConvertError::UnknownEnumValue("ReplayOutcome", value))
            }
        }
    }
}

impl TryFrom<i32> for SessionState {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            // proto SessionState::SessionStateIdle = 1
            // proto SessionState::SessionStateUnspecified = 0  (treat as Idle)
            0 | 1 => Ok(Self::Idle),
            // proto SessionState::SessionStateEstablished = 2
            2 => Ok(Self::Established),
            other => Err(ConvertError::UnknownEnumValue("SessionState", other)),
        }
    }
}

// ── PeerType ──────────────────────────────────────────────────────────────────

/// A configured peer's type: `None` when the schema's UNSPECIFIED says there
/// is no session to have one. A value this client does not know is an error,
/// not an absent type.
fn session_peer_type(value: i32) -> Result<Option<PeerType>, ConvertError> {
    match PeerType::try_from(value)? {
        // A configured peer is never local.
        PeerType::Local => Ok(None),
        known => Ok(Some(known)),
    }
}

impl TryFrom<i32> for PeerType {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(PeerType::Local), // Unspecified proto value = locally originated route
            1 => Ok(PeerType::External),
            2 => Ok(PeerType::Internal),
            3 => Ok(PeerType::ConfedMember),
            _ => Err(ConvertError::UnknownEnumValue("PeerType", value)),
        }
    }
}

// ── Origin ────────────────────────────────────────────────────────────────────

impl TryFrom<i32> for Origin {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Igp),
            1 => Ok(Self::Egp),
            2 => Ok(Self::Incomplete),
            other => Err(ConvertError::UnknownEnumValue("Origin", other)),
        }
    }
}

// ── AsSegmentType ─────────────────────────────────────────────────────────────

impl TryFrom<i32> for AsSegmentType {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Sequence),
            2 => Ok(Self::Set),
            3 => Ok(Self::ConfedSequence),
            4 => Ok(Self::ConfedSet),
            other => Err(ConvertError::UnknownEnumValue("AsSegmentType", other)),
        }
    }
}

// ── AsSegment ─────────────────────────────────────────────────────────────────

impl TryFrom<proto::AsSegment> for AsSegment {
    type Error = ConvertError;

    fn try_from(p: proto::AsSegment) -> Result<Self, Self::Error> {
        Ok(Self {
            kind: AsSegmentType::try_from(p.r#type)?,
            asns: p.asns,
        })
    }
}

// ── LargeCommunity ────────────────────────────────────────────────────────────

impl From<proto::LargeCommunity> for LargeCommunity {
    fn from(p: proto::LargeCommunity) -> Self {
        Self {
            global_admin: p.global_admin,
            local_data1: p.local_data1,
            local_data2: p.local_data2,
        }
    }
}

// ── Aggregator ────────────────────────────────────────────────────────────────

impl TryFrom<proto::Aggregator> for Aggregator {
    type Error = ConvertError;

    fn try_from(p: proto::Aggregator) -> Result<Self, Self::Error> {
        Ok(Self {
            asn: p.asn,
            address: parse_addr(&p.address)?,
        })
    }
}

// ── ExtendedCommunity ─────────────────────────────────────────────────────────

fn ext_community_from_bytes(b: Vec<u8>) -> Result<[u8; 8], ConvertError> {
    let len = b.len();
    b.try_into()
        .map_err(|_| ConvertError::BadExtendedCommunityLen(len))
}

// ── Route ─────────────────────────────────────────────────────────────────────

impl TryFrom<proto::Route> for Route {
    type Error = ConvertError;

    fn try_from(p: proto::Route) -> Result<Self, Self::Error> {
        let as_path = p
            .as_path
            .into_iter()
            .map(AsSegment::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        let large_communities = p
            .large_communities
            .into_iter()
            .map(LargeCommunity::from)
            .collect();

        let extended_communities = p
            .extended_communities
            .into_iter()
            .map(ext_community_from_bytes)
            .collect::<Result<Vec<_>, _>>()?;

        let aggregator = p.aggregator.map(Aggregator::try_from).transpose()?;
        let advertised_next_hops = p
            .advertised_next_hops
            .into_iter()
            .map(AdvertisedNextHop::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        let peer_address = parse_route_peer(&p.peer_address)?;
        let peer_type = PeerType::try_from(p.peer_type)?;
        if peer_address.is_none() != (peer_type == PeerType::Local) {
            return Err(ConvertError::RoutePeerMismatch {
                peer_address: p.peer_address,
                peer_type: p.peer_type,
            });
        }

        Ok(Self {
            prefix: parse_prefix(p.prefix)?,
            peer_address,
            peer_type,
            next_hop: parse_addr_opt(&p.next_hop)?,
            as_path,
            origin: Origin::try_from(p.origin)?,
            local_pref: p.local_pref,
            med: p.med,
            communities: p.communities,
            large_communities,
            extended_communities,
            atomic_aggregate: p.atomic_aggregate,
            aggregator,
            advertised_next_hops,
            next_hop_required: p.next_hop_required,
        })
    }
}

impl TryFrom<proto::AdvertisedNextHop> for AdvertisedNextHop {
    type Error = ConvertError;

    fn try_from(p: proto::AdvertisedNextHop) -> Result<Self, Self::Error> {
        Ok(Self {
            peer_address: parse_addr(&p.peer_address)?,
            next_hop: parse_addr(&p.next_hop)?,
        })
    }
}

// ── OriginatedNextHop ─────────────────────────────────────────────────────────

impl TryFrom<i32> for OriginatedNextHop {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match proto::OriginatedNextHopMode::try_from(value) {
            // An older daemon sends nothing: that was the rewrite.
            Ok(
                proto::OriginatedNextHopMode::Unspecified | proto::OriginatedNextHopMode::Rewrite,
            ) => Ok(Self::Rewrite),
            Ok(proto::OriginatedNextHopMode::Preserve) => Ok(Self::Preserve),
            Err(_) => Err(ConvertError::UnknownEnumValue(
                "OriginatedNextHopMode",
                value,
            )),
        }
    }
}

impl From<OriginatedNextHop> for i32 {
    fn from(mode: OriginatedNextHop) -> Self {
        match mode {
            OriginatedNextHop::Rewrite => proto::OriginatedNextHopMode::Rewrite as i32,
            OriginatedNextHop::Preserve => proto::OriginatedNextHopMode::Preserve as i32,
        }
    }
}

// ── PeerState ─────────────────────────────────────────────────────────────────

impl TryFrom<proto::PeerState> for PeerState {
    type Error = ConvertError;

    fn try_from(p: proto::PeerState) -> Result<Self, Self::Error> {
        Ok(Self {
            address: parse_addr(&p.address)?,
            remote_as: p.remote_as,
            local_as: p.local_as,
            session_state: SessionState::try_from(p.session_state)?,
            peer_type: session_peer_type(p.peer_type)?,
            hold_time: p.hold_time,
            uptime_seconds: p.uptime_seconds,
            prefixes_received: p.prefixes_received,
            prefixes_accepted: p.prefixes_accepted,
            prefixes_advertised: p.prefixes_advertised,
            eor_ipv4_received: p.eor_ipv4_received,
            eor_ipv6_received: p.eor_ipv6_received,
            peer_gr_restart_time: p.peer_gr_restart_time,
            configured_role: (!p.configured_role.is_empty()).then_some(p.configured_role),
            negotiated_role: (!p.negotiated_role.is_empty()).then_some(p.negotiated_role),
            originated_next_hop_v4: OriginatedNextHop::try_from(p.originated_next_hop_v4)?,
            originated_next_hop_v6: OriginatedNextHop::try_from(p.originated_next_hop_v6)?,
            opened_without_capabilities: p.opened_without_capabilities,
            send_rate_limit: p.send_rate_limit,
        })
    }
}

// ── OriginateRouteParams → proto ──────────────────────────────────────────────

impl From<BgpRole> for proto::BgpRole {
    /// By name: the numbers are not those of the capability.
    fn from(role: BgpRole) -> Self {
        match role {
            BgpRole::Provider => Self::Provider,
            BgpRole::Rs => Self::Rs,
            BgpRole::RsClient => Self::RsClient,
            BgpRole::Customer => Self::Customer,
            BgpRole::Peer => Self::Peer,
        }
    }
}

impl From<AddPeerParams> for proto::AddPeerRequest {
    fn from(p: AddPeerParams) -> Self {
        // `None` leaves the field `Unspecified`: the daemon applies RFC 8212.
        let action = |default: Option<bool>| match default {
            None => proto::PolicyAction::Unspecified as i32,
            Some(true) => proto::PolicyAction::Accept as i32,
            Some(false) => proto::PolicyAction::Reject as i32,
        };
        Self {
            address: p.address.to_string(),
            remote_as: p.remote_as,
            port: u32::from(p.port.unwrap_or(0)),
            import_default: action(p.import_default),
            export_default: action(p.export_default),
            // proto3 spells "unset" as "". An `Md5Password` is never empty,
            // so `Some` can never be read by the daemon as "no MD5".
            md5_password: p
                .md5_password
                .map(Md5Password::into_secret)
                .unwrap_or_default(),
            originated_next_hop_v4: p.originated_next_hop_v4.into(),
            originated_next_hop_v6: p.originated_next_hop_v6.into(),
            advertisement_interval: p.advertisement_interval.map(u32::from),
            max_prefixes_v4: p.max_prefixes_v4,
            max_prefixes_v6: p.max_prefixes_v6,
            max_prefixes_restart: p.max_prefixes_restart.map(u32::from),
            hold_time: p.hold_time.map(u32::from),
            connect_retry_time: p.connect_retry_time.map(u32::from),
            stale_route_time: p.stale_route_time.map(u32::from),
            role: p
                .role
                .map_or(proto::BgpRole::Unspecified, proto::BgpRole::from)
                .into(),
            confederation_member: p.confederation_member,
            blackhole_authorized_prefixes: p.blackhole_authorized_prefixes,
            ebgp_multihop: p.ebgp_multihop.map(u32::from),
            ttl_security_hops: p.ttl_security_hops.map(u32::from),
            import_default_v6: action(p.import_default_v6),
            next_hop_self: p.next_hop_self,
            shutdown_message: p.shutdown_message,
            idle_hold_time: p.idle_hold_time.map(u32::from),
            max_idle_hold_time: p.max_idle_hold_time.map(u32::from),
            automatic_retry_limit: p.automatic_retry_limit.map(u32::from),
            send_rate_limit: p.send_rate_limit,
        }
    }
}

impl From<OriginateRouteParams> for proto::OriginateRouteRequest {
    /// For any daemon process: the client adds the one it expects.
    fn from(p: OriginateRouteParams) -> Self {
        Self {
            expect_daemon_instance_id: None,
            prefix: p.prefix,
            next_hop: p.next_hop,
            origin: match p.origin {
                Origin::Igp => 0,
                Origin::Egp => 1,
                Origin::Incomplete => 2,
            },
            communities: p.communities,
            large_communities: p
                .large_communities
                .into_iter()
                .map(|lc| proto::LargeCommunity {
                    global_admin: lc.global_admin,
                    local_data1: lc.local_data1,
                    local_data2: lc.local_data2,
                })
                .collect(),
            extended_communities: p
                .extended_communities
                .into_iter()
                .map(|arr| arr.to_vec())
                .collect(),
            local_pref: p.local_pref,
            med: p.med,
            next_hop_requirement: match p.next_hop_requirement {
                NextHopRequirement::ExportPolicy => proto::NextHopRequirement::ExportPolicy as i32,
                NextHopRequirement::Exact => proto::NextHopRequirement::Exact as i32,
            },
        }
    }
}

// ── RouteEvent ────────────────────────────────────────────────────────────────

/// The payload rules are the schema's: `route` is present for CURRENT and
/// ANNOUNCED and `withdrawn_prefix` for WITHDRAWN, each absent otherwise.
impl TryFrom<proto::RouteEvent> for RouteEvent {
    type Error = ConvertError;

    fn try_from(p: proto::RouteEvent) -> Result<Self, Self::Error> {
        use proto::RouteEventType as Type;

        // Taken apart so that a route moves into its event: a snapshot has one
        // event for every route in the table.
        // `daemon_instance_id` is an event of its own: see `watch::Message`.
        let proto::RouteEvent {
            r#type,
            route,
            withdrawn_prefix,
            daemon_instance_id: _,
        } = p;
        let (event, message): (fn(Route) -> Self, _) = match Type::try_from(r#type) {
            Ok(Type::Current) => (Self::Current, "CURRENT RouteEvent"),
            Ok(Type::Announced) => (Self::Announced, "ANNOUNCED RouteEvent"),
            Ok(Type::Withdrawn) => {
                let message = "WITHDRAWN RouteEvent";
                forbidden(route.as_ref(), message, "route")?;
                let prefix = required(withdrawn_prefix, message, "withdrawn_prefix")?;
                return Ok(Self::Withdrawn(parse_prefix(prefix)?));
            }
            Ok(Type::EndInitial) => {
                let message = "END_INITIAL RouteEvent";
                forbidden(route.as_ref(), message, "route")?;
                forbidden(withdrawn_prefix.as_ref(), message, "withdrawn_prefix")?;
                return Ok(Self::EndInitial);
            }
            Ok(Type::Unspecified) | Err(_) => {
                return Err(ConvertError::UnknownEnumValue("RouteEventType", r#type));
            }
        };
        forbidden(withdrawn_prefix.as_ref(), message, "withdrawn_prefix")?;
        let route = required(route, message, "route")?;
        Ok(event(Route::try_from(route)?))
    }
}

// ── PeerEvent ─────────────────────────────────────────────────────────────────

/// The payload rules are the schema's: `peer` is present for CURRENT, CHANGED
/// and REMOVED, and absent for END_INITIAL.
impl TryFrom<proto::PeerEvent> for PeerEvent {
    type Error = ConvertError;

    fn try_from(p: proto::PeerEvent) -> Result<Self, Self::Error> {
        use proto::PeerEventType as Type;

        let (event, message): (fn(PeerState) -> Self, _) = match Type::try_from(p.r#type) {
            Ok(Type::Current) => (Self::Current, "CURRENT PeerEvent"),
            Ok(Type::Changed) => (Self::Changed, "CHANGED PeerEvent"),
            Ok(Type::Removed) => (Self::Removed, "REMOVED PeerEvent"),
            Ok(Type::EndInitial) => {
                forbidden(p.peer.as_ref(), "END_INITIAL PeerEvent", "peer")?;
                return Ok(Self::EndInitial);
            }
            Ok(Type::Unspecified) | Err(_) => {
                return Err(ConvertError::UnknownEnumValue("PeerEventType", p.r#type));
            }
        };
        let peer = required(p.peer, message, "peer")?;
        Ok(event(PeerState::try_from(peer)?))
    }
}

// ── RouteResponse ─────────────────────────────────────────────────────────────

/// `route` is "present only when found is true".
pub(crate) fn best_route(p: proto::RouteResponse) -> Result<Option<Route>, ConvertError> {
    if p.found {
        let route = required(p.route, "RouteResponse with found", "route")?;
        Route::try_from(route).map(Some)
    } else {
        forbidden(p.route.as_ref(), "RouteResponse without found", "route")?;
        Ok(None)
    }
}

// ── RPKI ──────────────────────────────────────────────────────────────────────

impl TryFrom<i32> for RoaValidity {
    type Error = ConvertError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            // ROA_VALIDITY_STATE_VALID = 1
            1 => Ok(Self::Valid),
            // ROA_VALIDITY_STATE_INVALID = 2
            2 => Ok(Self::Invalid),
            // ROA_VALIDITY_STATE_NOT_FOUND = 3
            3 => Ok(Self::NotFound),
            // ROA_VALIDITY_STATE_UNSPECIFIED = 0 is what proto3 reads from an
            // unset field. It is no RFC 6811 state, so it is not a result.
            other => Err(ConvertError::UnknownEnumValue("RoaValidityState", other)),
        }
    }
}

impl From<proto::GetRpkiStatusResponse> for RpkiStatus {
    fn from(p: proto::GetRpkiStatusResponse) -> Self {
        Self {
            enabled: p.enabled,
            connected: p.connected,
            rtr_version: p.rtr_version,
            serial: p.serial,
            roa_count: p.roa_count,
            last_update_unix: p.last_update_unix,
            last_error: (!p.last_error.is_empty()).then_some(p.last_error),
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

// ── Export readback ───────────────────────────────────────────────────────────

fn unknown(name: &'static str, value: i32) -> ConvertError {
    ConvertError::UnknownEnumValue(name, value)
}

impl TryFrom<proto::GetOriginationLimitsResponse> for OriginationLimits {
    type Error = ConvertError;

    fn try_from(r: proto::GetOriginationLimitsResponse) -> Result<Self, ConvertError> {
        let missing = |field| ConvertError::MissingField {
            message: "GetOriginationLimitsResponse",
            field,
        };
        let limit = |l: proto::OriginationLimit| OriginationLimit {
            max_routes: l.max_routes,
            originated: l.originated,
            in_progress: l.in_progress,
        };
        if r.daemon_instance_id.is_empty() {
            return Err(missing("daemon_instance_id"));
        }
        Ok(Self {
            daemon_instance_id: DaemonInstanceId(r.daemon_instance_id),
            ipv4: r.ipv4.map(limit).ok_or_else(|| missing("ipv4"))?,
            ipv6: r.ipv6.map(limit).ok_or_else(|| missing("ipv6"))?,
        })
    }
}

fn end_of_rib(value: i32) -> Result<EndOfRibStatus, ConvertError> {
    use proto::EndOfRibStatus as P;
    Ok(
        match P::try_from(value).map_err(|_| unknown("EndOfRibStatus", value))? {
            P::NotDue => EndOfRibStatus::NotDue,
            P::AwaitingReplay => EndOfRibStatus::AwaitingReplay,
            P::ReplayBarrier => EndOfRibStatus::ReplayBarrier,
            P::InitialUpdate => EndOfRibStatus::InitialUpdate,
            P::Ready => EndOfRibStatus::Ready,
            P::Sent => EndOfRibStatus::Sent,
            P::Unspecified => return Err(unknown("EndOfRibStatus", value)),
        },
    )
}

fn family_scope(f: Option<proto::ExportFamilyScope>) -> Result<ExportFamilyScope, ConvertError> {
    let f = f.ok_or(ConvertError::MissingField {
        message: "ExportScope",
        field: "ipv4/ipv6",
    })?;
    Ok(ExportFamilyScope {
        negotiated: f.negotiated,
        selection_deferred: f.selection_deferred,
        end_of_rib: end_of_rib(f.end_of_rib)?,
    })
}

impl TryFrom<proto::ExportScope> for ExportScope {
    type Error = ConvertError;

    fn try_from(s: proto::ExportScope) -> Result<Self, ConvertError> {
        Ok(Self {
            peer: parse_addr(&s.peer_address)?,
            daemon_instance_id: DaemonInstanceId(s.daemon_instance_id),
            config_generation: s.config_generation,
            established: s.established,
            session_generation: s.session_generation,
            ipv4: family_scope(s.ipv4)?,
            ipv6: family_scope(s.ipv6)?,
            session_queue_depth: s.session_queue_depth,
        })
    }
}

fn suppression(value: i32) -> Result<ExportSuppression, ConvertError> {
    use proto::ExportSuppression as P;
    Ok(
        match P::try_from(value).map_err(|_| unknown("ExportSuppression", value))? {
            P::NoSelectedRoute => ExportSuppression::NoSelectedRoute,
            P::ExportPolicy => ExportSuppression::ExportPolicy,
            P::NextHopRequired => ExportSuppression::NextHopRequired,
            P::PeersOwnAddress => ExportSuppression::PeersOwnAddress,
            P::NoNextHop => ExportSuppression::NoNextHop,
            P::NoLocalIpv6 => ExportSuppression::NoLocalIpv6,
            P::SourcePeer => ExportSuppression::SourcePeer,
            P::Reflection => ExportSuppression::Reflection,
            P::IbgpSplitHorizon => ExportSuppression::IbgpSplitHorizon,
            P::OriginatorUnknown => ExportSuppression::OriginatorUnknown,
            P::FamilyNotNegotiated => ExportSuppression::FamilyNotNegotiated,
            P::NoLocalIpv4 => ExportSuppression::NoLocalIpv4,
            P::Unspecified => return Err(unknown("ExportSuppression", value)),
        },
    )
}

fn walk(value: i32) -> Result<Option<ExportWalk>, ConvertError> {
    use proto::ExportWalk as P;
    Ok(
        match P::try_from(value).map_err(|_| unknown("ExportWalk", value))? {
            P::Unspecified => None,
            P::Initial => Some(ExportWalk::Initial),
            P::Reevaluate => Some(ExportWalk::Reevaluate),
            P::Refresh => Some(ExportWalk::Refresh),
        },
    )
}

fn delivery(s: &proto::ExportStatus) -> Result<ExportDelivery, ConvertError> {
    use proto::ExportDelivery as P;
    Ok(
        match P::try_from(s.delivery).map_err(|_| unknown("ExportDelivery", s.delivery))? {
            P::Pending => {
                ExportDelivery::Pending(match proto::ExportPending::try_from(s.pending) {
                    Ok(proto::ExportPending::NoSession) => ExportPending::NoSession,
                    Ok(proto::ExportPending::SelectionDeferred) => ExportPending::SelectionDeferred,
                    _ => return Err(unknown("ExportPending", s.pending)),
                })
            }
            P::Queued => ExportDelivery::Queued {
                queue: match proto::ExportQueue::try_from(s.queue) {
                    Ok(proto::ExportQueue::Mrai) => ExportQueue::Mrai,
                    Ok(proto::ExportQueue::Coalescing) => ExportQueue::Coalescing,
                    Ok(proto::ExportQueue::Changes) => ExportQueue::Changes,
                    Ok(proto::ExportQueue::Walked) => ExportQueue::Walked,
                    Ok(proto::ExportQueue::Walk) => ExportQueue::Walk,
                    Ok(proto::ExportQueue::FollowUp) => ExportQueue::FollowUp,
                    _ => return Err(unknown("ExportQueue", s.queue)),
                },
                action: match proto::ExportAction::try_from(s.queued_action) {
                    Ok(proto::ExportAction::Announce) => ExportAction::Announce,
                    Ok(proto::ExportAction::Withdraw) => ExportAction::Withdraw,
                    _ => return Err(unknown("ExportAction", s.queued_action)),
                },
                walk: walk(s.walk)?,
            },
            P::Sent => ExportDelivery::Sent,
            P::NotAdvertised => ExportDelivery::NotAdvertised,
            P::Unspecified => return Err(unknown("ExportDelivery", s.delivery)),
        },
    )
}

impl TryFrom<proto::ExportStatus> for ExportStatus {
    type Error = ConvertError;

    fn try_from(s: proto::ExportStatus) -> Result<Self, ConvertError> {
        let selected = match proto::RouteSource::try_from(s.selected_source) {
            Ok(proto::RouteSource::Unspecified) => None,
            Ok(proto::RouteSource::Originated) => Some(RouteSource::Originated),
            Ok(proto::RouteSource::Learned) => {
                Some(RouteSource::Learned(parse_addr(&s.selected_peer)?))
            }
            Err(_) => return Err(unknown("RouteSource", s.selected_source)),
        };
        let originated = if s.originated {
            Some(OriginatedRequest {
                next_hop: parse_addr_opt(&s.requested_next_hop)?,
                requirement: match proto::NextHopRequirement::try_from(s.next_hop_requirement) {
                    Ok(proto::NextHopRequirement::Exact) => NextHopRequirement::Exact,
                    Ok(_) => NextHopRequirement::ExportPolicy,
                    Err(_) => return Err(unknown("NextHopRequirement", s.next_hop_requirement)),
                },
                resolves: s.requested_next_hop_resolves,
            })
        } else {
            None
        };
        let eligibility = match proto::ExportEligibility::try_from(s.eligibility) {
            Ok(proto::ExportEligibility::Eligible) => ExportEligibility::Eligible,
            Ok(proto::ExportEligibility::Suppressed) => {
                ExportEligibility::Suppressed(suppression(s.suppression)?)
            }
            _ => return Err(unknown("ExportEligibility", s.eligibility)),
        };
        Ok(Self {
            delivery: delivery(&s)?,
            prefix: parse_prefix(s.prefix)?,
            selected,
            selected_next_hop: parse_addr_opt(&s.selected_next_hop)?,
            originated,
            eligibility,
            export_next_hop: parse_addr_opt(&s.export_next_hop)?,
            outbound_next_hop: parse_addr_opt(&s.outbound_next_hop)?,
        })
    }
}

impl TryFrom<proto::GetExportStatusResponse> for ExportReadback {
    type Error = ConvertError;

    fn try_from(r: proto::GetExportStatusResponse) -> Result<Self, ConvertError> {
        Ok(Self {
            scope: r
                .scope
                .ok_or(ConvertError::MissingField {
                    message: "GetExportStatusResponse",
                    field: "scope",
                })?
                .try_into()?,
            statuses: r
                .statuses
                .into_iter()
                .map(ExportStatus::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use proptest::prelude::*;

    use super::*;
    use crate::error::ConvertError;

    // ── Response contract (issue #117) ────────────────────────────────────────
    //
    // Expected results come from the schema: the comments on `RouteEvent`,
    // `PeerEvent`, `Route`, `RoaValidityState` and `PeerState.peer_type`.

    #[derive(Debug, Clone, Copy)]
    enum Payload {
        Nothing,
        Route,
        Prefix,
        Both,
    }

    /// Schema: `route` is "Present for CURRENT and ANNOUNCED; absent for
    /// WITHDRAWN and END_INITIAL", `withdrawn_prefix` is "Present for
    /// WITHDRAWN; absent otherwise". Every type against every combination.
    #[test]
    fn route_event_payload_must_match_its_type() {
        use proto::RouteEventType as T;
        for kind in [T::Current, T::EndInitial, T::Announced, T::Withdrawn] {
            for payload in [
                Payload::Nothing,
                Payload::Route,
                Payload::Prefix,
                Payload::Both,
            ] {
                let valid = matches!(
                    (kind, payload),
                    (T::Current | T::Announced, Payload::Route)
                        | (T::Withdrawn, Payload::Prefix)
                        | (T::EndInitial, Payload::Nothing)
                );
                let event = proto::RouteEvent {
                    r#type: kind as i32,
                    route: matches!(payload, Payload::Route | Payload::Both)
                        .then(minimal_proto_route),
                    withdrawn_prefix: matches!(payload, Payload::Prefix | Payload::Both)
                        .then(|| "10.0.0.0/8".to_owned()),
                    daemon_instance_id: String::new(),
                };
                assert_eq!(
                    RouteEvent::try_from(event).is_ok(),
                    valid,
                    "{kind:?} with {payload:?}"
                );
            }
        }
    }

    /// Schema: `peer` is present for CURRENT, CHANGED and REMOVED, and absent
    /// for END_INITIAL.
    #[test]
    fn peer_event_payload_must_match_its_type() {
        use proto::PeerEventType as T;
        for kind in [T::Current, T::EndInitial, T::Changed, T::Removed] {
            for with_peer in [false, true] {
                let event = proto::PeerEvent {
                    r#type: kind as i32,
                    peer: with_peer.then(minimal_proto_peer_state),
                    daemon_instance_id: String::new(),
                };
                assert_eq!(
                    PeerEvent::try_from(event).is_ok(),
                    with_peer != (kind == T::EndInitial),
                    "{kind:?}, peer present: {with_peer}"
                );
            }
        }
    }

    #[test]
    fn a_route_prefix_must_be_cidr() {
        for bad in [
            "",
            "not-a-prefix",
            "10.0.0.0",
            "10.0.0.0/33",
            "2001:db8::/129",
        ] {
            let mut route = minimal_proto_route();
            route.prefix = bad.into();
            assert!(Route::try_from(route).is_err(), "route {bad:?}");

            let withdrawal = proto::RouteEvent {
                r#type: proto::RouteEventType::Withdrawn as i32,
                route: None,
                withdrawn_prefix: Some(bad.into()),
                daemon_instance_id: String::new(),
            };
            assert!(
                RouteEvent::try_from(withdrawal).is_err(),
                "withdrawn {bad:?}"
            );
        }
    }

    /// Schema: UNSPECIFIED is not one of the three RFC 6811 states.
    #[test]
    fn unspecified_validity_is_not_a_result() {
        assert!(matches!(
            RoaValidity::try_from(proto::RoaValidityState::Unspecified as i32),
            Err(ConvertError::UnknownEnumValue("RoaValidityState", 0))
        ));
    }

    /// Schema: `PeerState.peer_type` is UNSPECIFIED when there is no session.
    /// A value the client does not know is not the same as none.
    #[test]
    fn an_unknown_peer_type_is_not_read_as_absent() {
        for unknown in [-1, 4, 99] {
            let mut peer = minimal_proto_peer_state();
            peer.peer_type = unknown;
            assert!(
                matches!(
                    PeerState::try_from(peer),
                    Err(ConvertError::UnknownEnumValue("PeerType", v)) if v == unknown
                ),
                "{unknown}"
            );
        }
    }

    /// Schema: `Route.peer_address` is "local" for originated routes, and only
    /// those have no peer type.
    #[test]
    fn a_local_route_and_only_a_local_route_has_no_peer_type() {
        use proto::PeerType as T;
        for peer_address in ["local", "192.0.2.1"] {
            for kind in [T::Unspecified, T::External, T::Internal, T::ConfedMember] {
                let mut route = minimal_proto_route();
                route.peer_address = peer_address.into();
                route.peer_type = kind as i32;
                assert_eq!(
                    Route::try_from(route).is_ok(),
                    (peer_address == "local") == (kind == T::Unspecified),
                    "{peer_address} {kind:?}"
                );
            }
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    /// Build a minimal valid proto Route (all required fields populated, all
    /// optional fields absent) for use as a base in targeted tests.
    fn minimal_proto_route() -> proto::Route {
        proto::Route {
            prefix: "10.0.0.0/8".into(),
            peer_address: "192.0.2.1".into(),
            peer_type: 1, // External
            next_hop: String::new(),
            as_path: vec![],
            origin: 0, // Igp
            local_pref: None,
            med: None,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            atomic_aggregate: false,
            aggregator: None,
            advertised_next_hops: Vec::new(),
            next_hop_required: false,
        }
    }

    /// Build a minimal valid proto PeerState.
    fn minimal_proto_peer_state() -> proto::PeerState {
        proto::PeerState {
            address: "192.0.2.1".into(),
            remote_as: 65001,
            local_as: 65000,
            session_state: 1, // Idle
            peer_type: 0,     // Unspecified → None
            hold_time: 0,
            uptime_seconds: 0,
            prefixes_received: 0,
            prefixes_accepted: 0,
            prefixes_advertised: 0,
            eor_ipv4_received: false,
            eor_ipv6_received: false,
            peer_gr_restart_time: 0,
            configured_role: String::new(),
            negotiated_role: String::new(),
            opened_without_capabilities: false,
            send_rate_limit: None,
            originated_next_hop_v4: Default::default(),
            originated_next_hop_v6: Default::default(),
        }
    }

    // ── parse_addr ────────────────────────────────────────────────────────────

    #[test]
    fn parse_addr_ipv4() {
        let ip = parse_addr("192.0.2.1").unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
    }

    #[test]
    fn parse_addr_ipv6() {
        let ip = parse_addr("2001:db8::1").unwrap();
        assert_eq!(ip, IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()));
    }

    #[test]
    fn parse_addr_empty_is_error() {
        assert!(matches!(
            parse_addr(""),
            Err(ConvertError::InvalidAddress(s)) if s.is_empty()
        ));
    }

    #[test]
    fn parse_addr_garbage_is_error() {
        assert!(matches!(
            parse_addr("not-an-ip"),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── parse_addr_opt ────────────────────────────────────────────────────────

    #[test]
    fn parse_addr_opt_empty_is_none() {
        assert_eq!(parse_addr_opt("").unwrap(), None);
    }

    #[test]
    fn parse_addr_opt_valid_ipv4() {
        let ip = parse_addr_opt("10.0.0.1").unwrap();
        assert_eq!(ip, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
    }

    #[test]
    fn parse_addr_opt_valid_ipv6() {
        let ip = parse_addr_opt("::1").unwrap();
        assert_eq!(ip, Some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn parse_addr_opt_garbage_is_error() {
        assert!(matches!(
            parse_addr_opt("garbage"),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── SessionState ──────────────────────────────────────────────────────────

    #[test]
    fn session_state_unspecified_maps_to_idle() {
        // Proto SESSION_STATE_UNSPECIFIED = 0. We treat it as Idle rather than
        // returning an error so that old/forward-compatible daemons don't break
        // the client.
        assert_eq!(SessionState::try_from(0).unwrap(), SessionState::Idle);
    }

    #[test]
    fn session_state_idle() {
        assert_eq!(SessionState::try_from(1).unwrap(), SessionState::Idle);
    }

    #[test]
    fn session_state_established() {
        assert_eq!(
            SessionState::try_from(2).unwrap(),
            SessionState::Established
        );
    }

    #[test]
    fn session_state_unknown_is_error() {
        for v in [3, 99, -1, i32::MAX, i32::MIN] {
            assert!(
                matches!(
                    SessionState::try_from(v),
                    Err(ConvertError::UnknownEnumValue("SessionState", _))
                ),
                "expected Err for SessionState discriminant {v}"
            );
        }
    }

    // ── PeerType ──────────────────────────────────────────────────────────────

    #[test]
    fn peer_type_external() {
        assert_eq!(PeerType::try_from(1).unwrap(), PeerType::External);
    }

    #[test]
    fn peer_type_internal() {
        assert_eq!(PeerType::try_from(2).unwrap(), PeerType::Internal);
    }

    #[test]
    fn peer_type_confed_member() {
        // RFC 5065: PEER_TYPE_CONFED_MEMBER (3).
        assert_eq!(PeerType::try_from(3).unwrap(), PeerType::ConfedMember);
    }

    /// Discriminant 0 is PEER_TYPE_UNSPECIFIED. For routes, this maps to
    /// `PeerType::Local` (locally originated). A `PeerState` reads it as no
    /// type.
    #[test]
    fn peer_type_unspecified_maps_to_local_via_try_from() {
        assert_eq!(PeerType::try_from(0).unwrap(), PeerType::Local);
    }

    #[test]
    fn peer_type_unknown_is_error() {
        for v in [4, 99, -1, i32::MAX] {
            assert!(
                matches!(
                    PeerType::try_from(v),
                    Err(ConvertError::UnknownEnumValue("PeerType", _))
                ),
                "expected Err for PeerType discriminant {v}"
            );
        }
    }

    #[test]
    fn session_peer_type_values() {
        assert!(matches!(session_peer_type(0), Ok(None)));
        assert!(matches!(session_peer_type(1), Ok(Some(PeerType::External))));
        assert!(matches!(session_peer_type(2), Ok(Some(PeerType::Internal))));
        assert!(matches!(
            session_peer_type(3),
            Ok(Some(PeerType::ConfedMember))
        ));
    }

    // ── Origin ────────────────────────────────────────────────────────────────

    #[test]
    fn origin_all_known_values() {
        assert_eq!(Origin::try_from(0).unwrap(), Origin::Igp);
        assert_eq!(Origin::try_from(1).unwrap(), Origin::Egp);
        assert_eq!(Origin::try_from(2).unwrap(), Origin::Incomplete);
    }

    #[test]
    fn origin_unknown_is_error() {
        for v in [3, 99, -1, i32::MAX] {
            assert!(
                matches!(
                    Origin::try_from(v),
                    Err(ConvertError::UnknownEnumValue("Origin", _))
                ),
                "expected Err for Origin discriminant {v}"
            );
        }
    }

    // ── AsSegmentType ─────────────────────────────────────────────────────────

    #[test]
    fn as_segment_type_all_known_values() {
        assert_eq!(AsSegmentType::try_from(1).unwrap(), AsSegmentType::Sequence);
        assert_eq!(AsSegmentType::try_from(2).unwrap(), AsSegmentType::Set);
        assert_eq!(
            AsSegmentType::try_from(3).unwrap(),
            AsSegmentType::ConfedSequence
        );
        assert_eq!(
            AsSegmentType::try_from(4).unwrap(),
            AsSegmentType::ConfedSet
        );
    }

    /// Discriminant 0 is TYPE_UNSPECIFIED — the proto allows it but we reject
    /// it because a segment with no type is meaningless in path processing.
    #[test]
    fn as_segment_type_unspecified_is_error() {
        assert!(matches!(
            AsSegmentType::try_from(0),
            Err(ConvertError::UnknownEnumValue("AsSegmentType", 0))
        ));
    }

    #[test]
    fn as_segment_type_unknown_is_error() {
        for v in [5, 99, -1, i32::MAX] {
            assert!(
                matches!(
                    AsSegmentType::try_from(v),
                    Err(ConvertError::UnknownEnumValue("AsSegmentType", _))
                ),
                "expected Err for AsSegmentType discriminant {v}"
            );
        }
    }

    // ── ext_community_from_bytes ──────────────────────────────────────────────

    #[test]
    fn ext_community_exactly_8_bytes_ok() {
        let arr = ext_community_from_bytes(vec![0, 1, 2, 3, 4, 5, 6, 7]).unwrap();
        assert_eq!(arr, [0, 1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn ext_community_preserves_byte_values() {
        let bytes = vec![0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64];
        let arr = ext_community_from_bytes(bytes).unwrap();
        assert_eq!(arr[1], 0x02);
        assert_eq!(arr[7], 0x64);
    }

    #[test]
    fn ext_community_wrong_lengths_are_errors() {
        for len in [0usize, 1, 7, 9, 16, 100] {
            let bytes = vec![0u8; len];
            assert!(
                matches!(
                    ext_community_from_bytes(bytes),
                    Err(ConvertError::BadExtendedCommunityLen(n)) if n == len
                ),
                "expected Err for ext community of {len} bytes"
            );
        }
    }

    // ── AsSegment ─────────────────────────────────────────────────────────────

    #[test]
    fn as_segment_valid_sequence() {
        let p = proto::AsSegment {
            r#type: 1, // Sequence
            asns: vec![65000, 65001, 65002],
        };
        let seg = AsSegment::try_from(p).unwrap();
        assert_eq!(seg.kind, AsSegmentType::Sequence);
        assert_eq!(seg.asns, vec![65000, 65001, 65002]);
    }

    #[test]
    fn as_segment_invalid_type_is_error() {
        let p = proto::AsSegment {
            r#type: 0, // Unspecified
            asns: vec![65000],
        };
        assert!(matches!(
            AsSegment::try_from(p),
            Err(ConvertError::UnknownEnumValue("AsSegmentType", 0))
        ));
    }

    #[test]
    fn as_segment_empty_asns_is_valid() {
        let p = proto::AsSegment {
            r#type: 1,
            asns: vec![],
        };
        let seg = AsSegment::try_from(p).unwrap();
        assert!(seg.asns.is_empty());
    }

    // ── LargeCommunity ────────────────────────────────────────────────────────

    #[test]
    fn large_community_field_preservation() {
        let p = proto::LargeCommunity {
            global_admin: 65000,
            local_data1: 100,
            local_data2: 200,
        };
        let lc = LargeCommunity::from(p);
        assert_eq!(lc.global_admin, 65000);
        assert_eq!(lc.local_data1, 100);
        assert_eq!(lc.local_data2, 200);
    }

    #[test]
    fn large_community_max_values() {
        let p = proto::LargeCommunity {
            global_admin: u32::MAX,
            local_data1: u32::MAX,
            local_data2: u32::MAX,
        };
        let lc = LargeCommunity::from(p);
        assert_eq!(lc.global_admin, u32::MAX);
    }

    // ── Aggregator ────────────────────────────────────────────────────────────

    #[test]
    fn aggregator_valid_ipv4() {
        let p = proto::Aggregator {
            asn: 65001,
            address: "10.0.0.1".into(),
        };
        let agg = Aggregator::try_from(p).unwrap();
        assert_eq!(agg.asn, 65001);
        assert_eq!(agg.address, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
    }

    #[test]
    fn aggregator_valid_ipv6() {
        let p = proto::Aggregator {
            asn: 65001,
            address: "2001:db8::1".into(),
        };
        let agg = Aggregator::try_from(p).unwrap();
        assert_eq!(agg.asn, 65001);
        assert!(matches!(agg.address, IpAddr::V6(_)));
    }

    #[test]
    fn aggregator_invalid_address_is_error() {
        let p = proto::Aggregator {
            asn: 65001,
            address: "not-an-ip".into(),
        };
        assert!(matches!(
            Aggregator::try_from(p),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── Route ─────────────────────────────────────────────────────────────────

    #[test]
    fn route_minimal_valid() {
        let r = Route::try_from(minimal_proto_route()).unwrap();
        assert_eq!(r.prefix, "10.0.0.0/8");
        assert_eq!(
            r.peer_address,
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
        );
        assert_eq!(r.peer_type, PeerType::External);
        assert_eq!(r.next_hop, None);
        assert!(r.as_path.is_empty());
        assert_eq!(r.origin, Origin::Igp);
        assert_eq!(r.local_pref, None);
        assert_eq!(r.med, None);
        assert!(r.communities.is_empty());
        assert!(r.large_communities.is_empty());
        assert!(r.extended_communities.is_empty());
        assert!(!r.atomic_aggregate);
        assert_eq!(r.aggregator, None);
    }

    #[test]
    fn route_with_next_hop() {
        let mut p = minimal_proto_route();
        p.next_hop = "10.0.0.254".into();
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.next_hop, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 254))));
    }

    #[test]
    fn route_with_local_pref_and_med() {
        let mut p = minimal_proto_route();
        p.local_pref = Some(100);
        p.med = Some(50);
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.local_pref, Some(100));
        assert_eq!(r.med, Some(50));
    }

    #[test]
    fn route_with_communities() {
        let mut p = minimal_proto_route();
        p.communities = vec![0x0001_0064, 0xFFFF_FFFE];
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.communities, vec![0x0001_0064, 0xFFFF_FFFE]);
    }

    #[test]
    fn route_with_large_communities() {
        let mut p = minimal_proto_route();
        p.large_communities = vec![proto::LargeCommunity {
            global_admin: 65000,
            local_data1: 1,
            local_data2: 2,
        }];
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.large_communities.len(), 1);
        assert_eq!(r.large_communities[0].global_admin, 65000);
    }

    #[test]
    fn route_with_extended_communities() {
        let mut p = minimal_proto_route();
        p.extended_communities = vec![vec![0, 2, 0, 0, 0, 0, 0, 100]];
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.extended_communities.len(), 1);
        assert_eq!(r.extended_communities[0], [0, 2, 0, 0, 0, 0, 0, 100]);
    }

    #[test]
    fn route_with_as_path() {
        let mut p = minimal_proto_route();
        p.as_path = vec![proto::AsSegment {
            r#type: 1, // Sequence
            asns: vec![65001, 65002],
        }];
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.as_path.len(), 1);
        assert_eq!(r.as_path[0].asns, vec![65001, 65002]);
    }

    #[test]
    fn route_with_aggregator() {
        let mut p = minimal_proto_route();
        p.aggregator = Some(proto::Aggregator {
            asn: 65001,
            address: "10.0.0.1".into(),
        });
        p.atomic_aggregate = true;
        let r = Route::try_from(p).unwrap();
        assert!(r.atomic_aggregate);
        let agg = r.aggregator.unwrap();
        assert_eq!(agg.asn, 65001);
    }

    #[test]
    fn route_ibgp_peer_type() {
        let mut p = minimal_proto_route();
        p.peer_type = 2; // Internal
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.peer_type, PeerType::Internal);
    }

    #[test]
    fn route_bad_peer_address_is_error() {
        let mut p = minimal_proto_route();
        p.peer_address = "bad".into();
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    #[test]
    fn route_local_peer_address_maps_to_none() {
        let mut p = minimal_proto_route();
        p.peer_address = "local".into();
        p.peer_type = proto::PeerType::Unspecified as i32;
        let r = Route::try_from(p).unwrap();
        assert_eq!(r.peer_address, None);
    }

    #[test]
    fn route_bad_next_hop_is_error() {
        let mut p = minimal_proto_route();
        p.next_hop = "bad-ip".into();
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    #[test]
    fn route_unspecified_peer_type_maps_to_local() {
        // Proto PeerType::Unspecified (0) is emitted for locally originated
        // routes. It maps to PeerType::Local on the client side.
        let mut p = minimal_proto_route();
        p.peer_address = "local".into();
        p.peer_type = 0;
        let route = Route::try_from(p).unwrap();
        assert_eq!(route.peer_type, PeerType::Local);
    }

    #[test]
    fn route_unknown_origin_is_error() {
        let mut p = minimal_proto_route();
        p.origin = 99;
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::UnknownEnumValue("Origin", 99))
        ));
    }

    #[test]
    fn route_bad_as_segment_type_is_error() {
        let mut p = minimal_proto_route();
        p.as_path = vec![proto::AsSegment {
            r#type: 0, // Unspecified
            asns: vec![65001],
        }];
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::UnknownEnumValue("AsSegmentType", 0))
        ));
    }

    #[test]
    fn route_bad_extended_community_len_is_error() {
        let mut p = minimal_proto_route();
        p.extended_communities = vec![vec![0u8; 7]]; // 7 bytes — not 8
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::BadExtendedCommunityLen(7))
        ));
    }

    #[test]
    fn route_bad_aggregator_address_is_error() {
        let mut p = minimal_proto_route();
        p.aggregator = Some(proto::Aggregator {
            asn: 1,
            address: "not-an-ip".into(),
        });
        assert!(matches!(
            Route::try_from(p),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── PeerState ─────────────────────────────────────────────────────────────

    #[test]
    fn peer_state_minimal_valid() {
        let ps = PeerState::try_from(minimal_proto_peer_state()).unwrap();
        assert_eq!(ps.address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(ps.remote_as, 65001);
        assert_eq!(ps.local_as, 65000);
        assert_eq!(ps.session_state, SessionState::Idle);
        assert_eq!(ps.peer_type, None); // unspecified
    }

    #[test]
    fn peer_state_established() {
        let mut p = minimal_proto_peer_state();
        p.session_state = 2; // Established
        p.peer_type = 1; // External
        p.hold_time = 90;
        p.uptime_seconds = 3600;
        let ps = PeerState::try_from(p).unwrap();
        assert_eq!(ps.session_state, SessionState::Established);
        assert_eq!(ps.peer_type, Some(PeerType::External));
        assert_eq!(ps.hold_time, 90);
        assert_eq!(ps.uptime_seconds, 3600);
    }

    #[test]
    fn peer_state_ibgp() {
        let mut p = minimal_proto_peer_state();
        p.session_state = 2;
        p.peer_type = 2; // Internal
        let ps = PeerState::try_from(p).unwrap();
        assert_eq!(ps.peer_type, Some(PeerType::Internal));
    }

    #[test]
    fn peer_state_prefix_counters() {
        let mut p = minimal_proto_peer_state();
        p.prefixes_received = 100;
        p.prefixes_accepted = 80;
        p.prefixes_advertised = 50;
        let ps = PeerState::try_from(p).unwrap();
        assert_eq!(ps.prefixes_received, 100);
        assert_eq!(ps.prefixes_accepted, 80);
        assert_eq!(ps.prefixes_advertised, 50);
    }

    #[test]
    fn peer_state_role_absent_maps_to_none() {
        let ps = PeerState::try_from(minimal_proto_peer_state()).unwrap();
        assert_eq!(ps.configured_role, None);
        assert_eq!(ps.negotiated_role, None);
    }

    #[test]
    fn peer_state_role_present_maps_to_some() {
        let mut p = minimal_proto_peer_state();
        p.configured_role = "customer".into();
        p.negotiated_role = "provider".into();
        let ps = PeerState::try_from(p).unwrap();
        assert_eq!(ps.configured_role, Some("customer".to_owned()));
        assert_eq!(ps.negotiated_role, Some("provider".to_owned()));
    }

    #[test]
    fn peer_state_bad_address_is_error() {
        let mut p = minimal_proto_peer_state();
        p.address = "not-an-ip".into();
        assert!(matches!(
            PeerState::try_from(p),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    #[test]
    fn peer_state_unknown_session_state_is_error() {
        let mut p = minimal_proto_peer_state();
        p.session_state = 99;
        assert!(matches!(
            PeerState::try_from(p),
            Err(ConvertError::UnknownEnumValue("SessionState", 99))
        ));
    }

    // ── Error Display ─────────────────────────────────────────────────────────

    #[test]
    fn convert_error_display_invalid_address() {
        let e = ConvertError::InvalidAddress("bad".into());
        assert_eq!(e.to_string(), r#"invalid IP address: "bad""#);
    }

    #[test]
    fn convert_error_display_unknown_enum() {
        let e = ConvertError::UnknownEnumValue("Origin", 99);
        assert_eq!(e.to_string(), "unknown Origin discriminant: 99");
    }

    #[test]
    fn convert_error_display_bad_ext_community() {
        let e = ConvertError::BadExtendedCommunityLen(7);
        assert_eq!(e.to_string(), "extended community must be 8 bytes, got 7");
    }

    // ── Proptest ──────────────────────────────────────────────────────────────

    proptest! {
        /// Any Vec<u8> of length != 8 must fail; length == 8 must succeed.
        #[test]
        fn prop_ext_community_succeeds_iff_exactly_8_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..=32)) {
            let len = bytes.len();
            let result = ext_community_from_bytes(bytes);
            if len == 8 {
                prop_assert!(result.is_ok());
            } else {
                prop_assert!(matches!(result, Err(ConvertError::BadExtendedCommunityLen(n)) if n == len));
            }
        }

        /// SessionState conversion must never panic and must succeed only for
        /// discriminants 0, 1, 2.
        #[test]
        fn prop_session_state_total(v: i32) {
            let result = SessionState::try_from(v);
            match v {
                0 | 1 => prop_assert_eq!(result.unwrap(), SessionState::Idle),
                2     => prop_assert_eq!(result.unwrap(), SessionState::Established),
                _     => prop_assert!(result.is_err()),
            }
        }

        /// Origin conversion must never panic and must succeed only for 0, 1, 2.
        #[test]
        fn prop_origin_total(v: i32) {
            let result = Origin::try_from(v);
            match v {
                0 => prop_assert_eq!(result.unwrap(), Origin::Igp),
                1 => prop_assert_eq!(result.unwrap(), Origin::Egp),
                2 => prop_assert_eq!(result.unwrap(), Origin::Incomplete),
                _ => prop_assert!(result.is_err()),
            }
        }

        /// AsSegmentType conversion must never panic; succeeds only for 1–4.
        #[test]
        fn prop_as_segment_type_total(v: i32) {
            let result = AsSegmentType::try_from(v);
            match v {
                1 => prop_assert_eq!(result.unwrap(), AsSegmentType::Sequence),
                2 => prop_assert_eq!(result.unwrap(), AsSegmentType::Set),
                3 => prop_assert_eq!(result.unwrap(), AsSegmentType::ConfedSequence),
                4 => prop_assert_eq!(result.unwrap(), AsSegmentType::ConfedSet),
                _ => prop_assert!(result.is_err()),
            }
        }

        /// PeerType try_from must never panic; succeeds for 0, 1, 2, 3.
        #[test]
        fn prop_peer_type_total(v: i32) {
            let result = PeerType::try_from(v);
            match v {
                0 => prop_assert_eq!(result.unwrap(), PeerType::Local),
                1 => prop_assert_eq!(result.unwrap(), PeerType::External),
                2 => prop_assert_eq!(result.unwrap(), PeerType::Internal),
                3 => prop_assert_eq!(result.unwrap(), PeerType::ConfedMember),
                _ => prop_assert!(result.is_err()),
            }
        }

        /// session_peer_type never panics, and accepts exactly the schema's
        /// four values.
        #[test]
        fn prop_session_peer_type_total(v: i32) {
            let result = session_peer_type(v);
            match v {
                0 => prop_assert!(matches!(result, Ok(None))),
                1 => prop_assert!(matches!(result, Ok(Some(PeerType::External)))),
                2 => prop_assert!(matches!(result, Ok(Some(PeerType::Internal)))),
                3 => prop_assert!(matches!(result, Ok(Some(PeerType::ConfedMember)))),
                _ => prop_assert!(result.is_err()),
            }
        }

        /// parse_addr must never panic, regardless of input.
        #[test]
        fn prop_parse_addr_never_panics(s in ".*") {
            let _ = parse_addr(&s);
        }

        /// parse_addr_opt must never panic; empty string always returns Ok(None).
        #[test]
        fn prop_parse_addr_opt_empty_always_none(s in ".*") {
            let _ = parse_addr_opt(&s);
        }

        #[test]
        fn prop_parse_addr_opt_empty_string_is_always_none(_: ()) {
            prop_assert_eq!(parse_addr_opt("").unwrap(), None);
        }

        /// A Route conversion with a valid peer_address, peer_type, and origin
        /// but an arbitrarily-lengthed extended community should succeed iff
        /// every byte slice is exactly 8 bytes.
        #[test]
        fn prop_route_ext_community_gatekeeping(
            lens in proptest::collection::vec(0usize..=16, 0..=8)
        ) {
            let mut p = minimal_proto_route();
            p.extended_communities = lens.iter().map(|&n| vec![0u8; n]).collect();
            let all_8 = lens.iter().all(|&n| n == 8);
            let result = Route::try_from(p);
            if all_8 {
                prop_assert!(result.is_ok());
            } else {
                prop_assert!(matches!(result, Err(ConvertError::BadExtendedCommunityLen(_))));
            }
        }
    }

    // ── AddPeerParams → proto::AddPeerRequest ─────────────────────────────────

    fn add_peer_request(md5_password: Option<Md5Password>) -> proto::AddPeerRequest {
        proto::AddPeerRequest::from(add_peer_params(md5_password))
    }

    fn add_peer_params(md5_password: Option<Md5Password>) -> AddPeerParams {
        AddPeerParams {
            port: Some(1179),
            import_default: Some(true),
            md5_password,
            ..AddPeerParams::new("10.0.0.1".parse().unwrap(), 65001)
        }
    }

    #[test]
    fn add_peer_request_carries_every_field() {
        let req = add_peer_request(None);
        assert_eq!(req.address, "10.0.0.1");
        assert_eq!(req.remote_as, 65001);
        assert_eq!(req.port, 1179);
        assert_eq!(req.import_default, proto::PolicyAction::Accept as i32);
        assert_eq!(req.export_default, proto::PolicyAction::Unspecified as i32);
        assert_eq!(req.md5_password, "");
        assert!(format!("{req:?}").contains("md5_password: <unset>"));
        assert_eq!(
            (
                req.max_prefixes_v4,
                req.max_prefixes_v6,
                req.max_prefixes_restart
            ),
            (None, None, None),
            "unset is sent as unset: no limit"
        );
    }

    /// Issue #170: each maximum-prefix setting reaches the request in its own
    /// field, the restart widened from 16 bits without change.
    #[test]
    fn add_peer_request_carries_the_maximum_prefix_limits() {
        let req = proto::AddPeerRequest::from(AddPeerParams {
            max_prefixes_v4: Some(500_000),
            max_prefixes_v6: Some(100_000),
            max_prefixes_restart: Some(u16::MAX),
            ..add_peer_params(None)
        });
        assert_eq!(req.max_prefixes_v4, Some(500_000));
        assert_eq!(req.max_prefixes_v6, Some(100_000));
        assert_eq!(req.max_prefixes_restart, Some(u32::from(u16::MAX)));
    }

    proptest! {
        /// The generated request holds the password byte for byte, and its
        /// `Debug` output is the same for every password.
        #[test]
        fn prop_add_peer_request_sends_but_never_prints_the_password(
            text in "\\PC{1,20}"
        ) {
            let req = add_peer_request(Some(Md5Password::new(text.as_str()).unwrap()));
            prop_assert_eq!(&req.md5_password, &text);

            let reference = add_peer_request(Some("reference".parse().unwrap()));
            prop_assert_eq!(format!("{req:?}"), format!("{reference:?}"));
            prop_assert_eq!(format!("{req:#?}"), format!("{reference:#?}"));
            let shown = format!("{req:?}");
            prop_assert!(shown.contains("md5_password: <redacted>"));
        }
    }

    // ── OriginateRouteParams → proto::OriginateRouteRequest ───────────────────

    fn minimal_originate_params() -> OriginateRouteParams {
        OriginateRouteParams {
            prefix: "192.0.2.0/24".to_owned(),
            next_hop: "10.0.0.1".to_owned(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: Default::default(),
        }
    }

    #[test]
    fn originate_params_minimal_converts() {
        let req = proto::OriginateRouteRequest::from(minimal_originate_params());
        assert_eq!(req.prefix, "192.0.2.0/24");
        assert_eq!(req.next_hop, "10.0.0.1");
        assert_eq!(req.origin, 0); // Igp
        assert!(req.communities.is_empty());
        assert!(req.large_communities.is_empty());
        assert!(req.extended_communities.is_empty());
        assert!(req.local_pref.is_none());
        assert!(req.med.is_none());
    }

    #[test]
    fn originate_params_all_origins() {
        for (origin, expected) in [(Origin::Igp, 0), (Origin::Egp, 1), (Origin::Incomplete, 2)] {
            let mut p = minimal_originate_params();
            p.origin = origin;
            let req = proto::OriginateRouteRequest::from(p);
            assert_eq!(req.origin, expected, "origin mismatch for {origin:?}");
        }
    }

    #[test]
    fn originate_params_with_large_communities() {
        use crate::types::LargeCommunity;
        let mut p = minimal_originate_params();
        p.large_communities = vec![LargeCommunity {
            global_admin: 65000,
            local_data1: 1,
            local_data2: 2,
        }];
        let req = proto::OriginateRouteRequest::from(p);
        assert_eq!(req.large_communities.len(), 1);
        assert_eq!(req.large_communities[0].global_admin, 65000);
        assert_eq!(req.large_communities[0].local_data1, 1);
        assert_eq!(req.large_communities[0].local_data2, 2);
    }

    #[test]
    fn originate_params_with_extended_communities() {
        let mut p = minimal_originate_params();
        p.extended_communities = vec![[0x00, 0x02, 0xFD, 0xE9, 0x00, 0x00, 0x00, 0x64]];
        let req = proto::OriginateRouteRequest::from(p);
        assert_eq!(req.extended_communities.len(), 1);
        assert_eq!(
            req.extended_communities[0],
            vec![0x00, 0x02, 0xFD, 0xE9, 0x00, 0x00, 0x00, 0x64]
        );
    }

    #[test]
    fn originate_params_with_local_pref_and_med() {
        let mut p = minimal_originate_params();
        p.local_pref = Some(200);
        p.med = Some(50);
        let req = proto::OriginateRouteRequest::from(p);
        assert_eq!(req.local_pref, Some(200));
        assert_eq!(req.med, Some(50));
    }

    // ── RouteEvent ────────────────────────────────────────────────────────────

    fn route_event(r#type: i32, route: Option<proto::Route>, prefix: Option<&str>) -> RouteEvent {
        RouteEvent::try_from(proto::RouteEvent {
            r#type,
            route,
            withdrawn_prefix: prefix.map(str::to_owned),
            daemon_instance_id: String::new(),
        })
        .unwrap()
    }

    /// Each type becomes the variant of the same name, holding its payload.
    #[test]
    fn route_events_carry_their_payload() {
        let route = Route::try_from(minimal_proto_route()).unwrap();
        assert_eq!(
            route_event(1, Some(minimal_proto_route()), None),
            RouteEvent::Current(route.clone())
        );
        assert_eq!(route_event(2, None, None), RouteEvent::EndInitial);
        assert_eq!(
            route_event(3, Some(minimal_proto_route()), None),
            RouteEvent::Announced(route)
        );
        assert_eq!(
            route_event(4, None, Some("192.0.2.0/24")),
            RouteEvent::Withdrawn("192.0.2.0/24".parse().unwrap())
        );
    }

    #[test]
    fn route_event_unknown_type_is_error() {
        for v in [0, 5, 99, -1, i32::MAX] {
            let event = proto::RouteEvent {
                r#type: v,
                route: None,
                withdrawn_prefix: None,
                daemon_instance_id: String::new(),
            };
            assert!(
                matches!(
                    RouteEvent::try_from(event),
                    Err(ConvertError::UnknownEnumValue("RouteEventType", got)) if got == v
                ),
                "{v}"
            );
        }
    }

    #[test]
    fn route_event_bad_route_propagates_error() {
        let mut bad_route = minimal_proto_route();
        bad_route.peer_address = "not-an-ip".to_owned();
        let ev = proto::RouteEvent {
            r#type: 1, // Current
            route: Some(bad_route),
            withdrawn_prefix: None,
            daemon_instance_id: String::new(),
        };
        assert!(matches!(
            RouteEvent::try_from(ev),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── PeerEvent ─────────────────────────────────────────────────────────────

    #[test]
    fn peer_events_carry_their_payload() {
        let peer = PeerState::try_from(minimal_proto_peer_state()).unwrap();
        let event = |r#type: i32, with_peer: bool| {
            PeerEvent::try_from(proto::PeerEvent {
                r#type,
                peer: with_peer.then(minimal_proto_peer_state),
                daemon_instance_id: String::new(),
            })
            .unwrap()
        };
        assert_eq!(event(1, true), PeerEvent::Current(peer.clone()));
        assert_eq!(event(2, false), PeerEvent::EndInitial);
        assert_eq!(event(3, true), PeerEvent::Changed(peer.clone()));
        assert_eq!(event(4, true), PeerEvent::Removed(peer));
    }

    #[test]
    fn peer_event_unknown_type_is_error() {
        for v in [0, 5, 99, -1, i32::MAX] {
            let event = proto::PeerEvent {
                r#type: v,
                peer: None,
                daemon_instance_id: String::new(),
            };
            assert!(
                matches!(
                    PeerEvent::try_from(event),
                    Err(ConvertError::UnknownEnumValue("PeerEventType", got)) if got == v
                ),
                "{v}"
            );
        }
    }

    #[test]
    fn peer_event_bad_peer_propagates_error() {
        let mut bad_peer = minimal_proto_peer_state();
        bad_peer.address = "not-an-ip".to_owned();
        let ev = proto::PeerEvent {
            r#type: 1,
            peer: Some(bad_peer),
            daemon_instance_id: String::new(),
        };
        assert!(matches!(
            PeerEvent::try_from(ev),
            Err(ConvertError::InvalidAddress(_))
        ));
    }

    // ── RoaValidity / RpkiStatus ─────────────────────────────────────────────

    #[test]
    fn roa_validity_valid() {
        assert_eq!(RoaValidity::try_from(1).unwrap(), RoaValidity::Valid);
    }

    #[test]
    fn roa_validity_invalid() {
        assert_eq!(RoaValidity::try_from(2).unwrap(), RoaValidity::Invalid);
    }

    #[test]
    fn roa_validity_not_found() {
        assert_eq!(RoaValidity::try_from(3).unwrap(), RoaValidity::NotFound);
    }

    #[test]
    fn roa_validity_unknown_value_is_error() {
        assert!(RoaValidity::try_from(99).is_err());
    }

    #[test]
    fn rpki_status_from_proto_disabled() {
        let p = proto::GetRpkiStatusResponse {
            enabled: false,
            ..Default::default()
        };
        let status = RpkiStatus::from(p);
        assert!(!status.enabled);
        assert!(status.last_error.is_none());
    }

    #[test]
    fn rpki_status_from_proto_empty_error_string_maps_to_none() {
        let p = proto::GetRpkiStatusResponse {
            enabled: true,
            connected: true,
            last_error: String::new(),
            ..Default::default()
        };
        assert_eq!(RpkiStatus::from(p).last_error, None);
    }

    #[test]
    fn rpki_status_from_proto_nonempty_error_string_is_preserved() {
        let p = proto::GetRpkiStatusResponse {
            last_error: "connection refused".to_string(),
            ..Default::default()
        };
        assert_eq!(
            RpkiStatus::from(p).last_error,
            Some("connection refused".to_string())
        );
    }

    #[test]
    fn rpki_status_from_proto_preserves_serial_and_roa_count() {
        let p = proto::GetRpkiStatusResponse {
            enabled: true,
            connected: true,
            rtr_version: "1".to_string(),
            serial: Some(42),
            roa_count: 1000,
            last_update_unix: Some(1_700_000_000),
            last_error: String::new(),
            largest_answer_records: 1000,
            max_answer_records: 2_000_000,
        };
        let status = RpkiStatus::from(p);
        assert_eq!(status.serial, Some(42));
        assert_eq!(status.roa_count, 1000);
        assert_eq!(status.last_update_unix, Some(1_700_000_000));
        assert_eq!(status.rtr_version, "1");
    }

    #[test]
    fn stored_policy_converts_and_refuses_unknown_values() {
        let wire = proto::StoredPolicy {
            peer_address: "192.0.2.1".to_owned(),
            direction: proto::PolicyDirection::Export as i32,
            action: proto::PolicyAction::Reject as i32,
            effective_ipv4: proto::PolicyAction::Accept as i32,
            effective_ipv6: proto::PolicyAction::Unspecified as i32,
            definition_changed: true,
        };
        let policy = StoredPolicy::try_from(wire.clone()).unwrap();
        assert_eq!(policy.direction, PolicyDirection::Export);
        assert!(!policy.accept);
        assert_eq!(
            (policy.in_force_ipv4, policy.in_force_ipv6),
            (Some(true), None)
        );

        for bad in [
            proto::StoredPolicy {
                direction: 0,
                ..wire.clone()
            },
            proto::StoredPolicy {
                action: 0,
                ..wire.clone()
            },
            proto::StoredPolicy {
                effective_ipv4: 9,
                ..wire.clone()
            },
        ] {
            assert!(StoredPolicy::try_from(bad).is_err());
        }
    }

    #[test]
    fn route_carries_the_advertised_next_hops_and_the_exact_flag() {
        let mut wire = minimal_proto_route();
        wire.next_hop_required = true;
        wire.advertised_next_hops = vec![proto::AdvertisedNextHop {
            peer_address: "192.0.2.1".into(),
            next_hop: "192.0.2.254".into(),
        }];
        let route = Route::try_from(wire).unwrap();
        assert!(route.next_hop_required);
        assert_eq!(route.advertised_next_hops.len(), 1);
        assert_eq!(
            route.advertised_next_hops[0].next_hop,
            "192.0.2.254".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn advertised_next_hop_refuses_a_malformed_address() {
        for (peer, next_hop) in [("not-an-ip", "192.0.2.1"), ("192.0.2.1", "")] {
            let wire = proto::AdvertisedNextHop {
                peer_address: peer.into(),
                next_hop: next_hop.into(),
            };
            assert!(
                AdvertisedNextHop::try_from(wire).is_err(),
                "{peer} {next_hop}"
            );
        }
    }

    #[test]
    fn originated_next_hop_mode_maps_both_ways_and_refuses_unknown() {
        assert_eq!(
            OriginatedNextHop::try_from(0).unwrap(),
            OriginatedNextHop::Rewrite
        );
        for mode in [OriginatedNextHop::Rewrite, OriginatedNextHop::Preserve] {
            assert_eq!(OriginatedNextHop::try_from(i32::from(mode)).unwrap(), mode);
        }
        assert!(OriginatedNextHop::try_from(99).is_err());
    }

    #[test]
    fn peer_state_carries_the_originated_next_hop_settings() {
        let mut wire = minimal_proto_peer_state();
        wire.originated_next_hop_v4 = i32::from(OriginatedNextHop::Preserve);
        let peer = PeerState::try_from(wire).unwrap();
        assert_eq!(peer.originated_next_hop_v4, OriginatedNextHop::Preserve);
        assert_eq!(peer.originated_next_hop_v6, OriginatedNextHop::Rewrite);
    }

    #[test]
    fn peer_state_carries_the_send_rate_limit() {
        for limit in [None, Some(10_000)] {
            let mut wire = minimal_proto_peer_state();
            wire.send_rate_limit = limit;
            assert_eq!(PeerState::try_from(wire).unwrap().send_rate_limit, limit);
        }
    }

    #[test]
    fn peer_state_carries_a_session_opened_without_capabilities() {
        for opened in [false, true] {
            let mut wire = minimal_proto_peer_state();
            wire.opened_without_capabilities = opened;
            let peer = PeerState::try_from(wire).unwrap();
            assert_eq!(peer.opened_without_capabilities, opened);
        }
    }

    #[test]
    fn originate_request_carries_the_next_hop_requirement() {
        let request = |requirement| {
            proto::OriginateRouteRequest::from(OriginateRouteParams {
                prefix: "192.0.2.0/24".into(),
                next_hop: "192.0.2.1".into(),
                origin: Origin::Igp,
                communities: vec![],
                large_communities: vec![],
                extended_communities: vec![],
                local_pref: None,
                med: None,
                next_hop_requirement: requirement,
            })
            .next_hop_requirement
        };
        assert_eq!(
            request(NextHopRequirement::Exact),
            proto::NextHopRequirement::Exact as i32
        );
        assert_eq!(
            request(NextHopRequirement::ExportPolicy),
            proto::NextHopRequirement::ExportPolicy as i32
        );
    }

    fn export_status() -> proto::ExportStatus {
        proto::ExportStatus {
            prefix: "203.0.113.7/32".into(),
            selected_source: proto::RouteSource::Originated as i32,
            selected_next_hop: "198.51.100.1".into(),
            originated: true,
            requested_next_hop: "198.51.100.1".into(),
            next_hop_requirement: proto::NextHopRequirement::Exact as i32,
            requested_next_hop_resolves: true,
            eligibility: proto::ExportEligibility::Eligible as i32,
            export_next_hop: "198.51.100.1".into(),
            delivery: proto::ExportDelivery::Queued as i32,
            queue: proto::ExportQueue::Walked as i32,
            queued_action: proto::ExportAction::Withdraw as i32,
            walk: proto::ExportWalk::Reevaluate as i32,
            ..Default::default()
        }
    }

    #[test]
    fn an_export_status_keeps_its_two_axes_apart() {
        let status = ExportStatus::try_from(export_status()).unwrap();
        assert_eq!(status.selected, Some(RouteSource::Originated));
        assert_eq!(status.eligibility, ExportEligibility::Eligible);
        assert_eq!(
            status.delivery,
            ExportDelivery::Queued {
                queue: ExportQueue::Walked,
                action: ExportAction::Withdraw,
                walk: Some(ExportWalk::Reevaluate),
            }
        );
        assert_eq!(
            status.originated.unwrap().requirement,
            NextHopRequirement::Exact
        );
        assert_eq!(status.outbound_next_hop, None);
    }

    #[test]
    fn an_export_status_without_its_detail_is_refused() {
        // QUEUED needs a stage, SUPPRESSED a reason, and PENDING a cause: a
        // value this client cannot name is an error, not a default.
        let mut s = export_status();
        s.queue = 0;
        assert!(matches!(
            ExportStatus::try_from(s),
            Err(ConvertError::UnknownEnumValue("ExportQueue", 0))
        ));
        let mut s = export_status();
        s.eligibility = proto::ExportEligibility::Suppressed as i32;
        assert!(matches!(
            ExportStatus::try_from(s),
            Err(ConvertError::UnknownEnumValue("ExportSuppression", 0))
        ));
        let mut s = export_status();
        s.delivery = 99;
        assert!(matches!(
            ExportStatus::try_from(s),
            Err(ConvertError::UnknownEnumValue("ExportDelivery", 99))
        ));
        let response = proto::GetExportStatusResponse::default();
        assert!(matches!(
            ExportReadback::try_from(response),
            Err(ConvertError::MissingField { field: "scope", .. })
        ));
    }

    /// A family without a limit is `None`, never a number; a family the answer
    /// leaves out, or an answer that names no process, is an error, not zeros.
    #[test]
    fn origination_limits_keep_no_limit_apart_and_need_every_part() {
        let wire = proto::GetOriginationLimitsResponse {
            daemon_instance_id: "one".to_owned(),
            ipv4: Some(proto::OriginationLimit {
                max_routes: Some(5),
                originated: 3,
                in_progress: 1,
            }),
            ipv6: Some(proto::OriginationLimit {
                max_routes: None,
                originated: 4,
                in_progress: 0,
            }),
        };
        assert_eq!(
            OriginationLimits::try_from(wire.clone()).unwrap(),
            OriginationLimits {
                daemon_instance_id: DaemonInstanceId("one".to_owned()),
                ipv4: OriginationLimit {
                    max_routes: Some(5),
                    originated: 3,
                    in_progress: 1,
                },
                ipv6: OriginationLimit {
                    max_routes: None,
                    originated: 4,
                    in_progress: 0,
                },
            }
        );
        let without = |leave_out: &str| {
            let mut wire = wire.clone();
            match leave_out {
                "ipv4" => wire.ipv4 = None,
                "ipv6" => wire.ipv6 = None,
                _ => wire.daemon_instance_id.clear(),
            }
            wire
        };
        for field in ["daemon_instance_id", "ipv4", "ipv6"] {
            match OriginationLimits::try_from(without(field)) {
                Err(ConvertError::MissingField { field: named, .. }) => assert_eq!(named, field),
                other => panic!("{field}: {other:?}"),
            }
        }
    }
}
