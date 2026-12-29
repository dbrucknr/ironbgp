//! What an `AddPeer` request says, as the [`PeerConfig`] a `[[peers]]` entry
//! with the same settings gives (ADR-117).
//!
//! This only translates: what cannot be a value of the setting's type is
//! refused here, and every rule about the values is
//! [`validate_peer`](crate::validation::validate_peer)'s, which the config
//! file's peers pass too. Both the request and the peer are taken apart and
//! built field by field, so a new setting on either side is a compile error
//! here until something is decided about it.

use std::net::IpAddr;

use tonic::Status;

use crate::{
    blackhole::BlackholeScope,
    config::{
        ExportDefault, ImportDefault, Md5Password, OriginatedNextHop, PeerConfig, PeerRole,
        StaleRouteTime,
    },
    proto::{self, AddPeerRequest, PolicyAction},
    shutdown::ShutdownMessage,
};

/// The peer `request` describes, or `INVALID_ARGUMENT` naming the setting that
/// cannot be read. Nothing comes from the config file: a setting left out has
/// its default.
pub(super) fn peer_from_request(request: AddPeerRequest) -> Result<PeerConfig, Status> {
    let AddPeerRequest {
        address,
        remote_as,
        port,
        import_default,
        export_default,
        md5_password,
        originated_next_hop_v4,
        originated_next_hop_v6,
        advertisement_interval,
        max_prefixes_v4,
        max_prefixes_v6,
        max_prefixes_restart,
        hold_time,
        connect_retry_time,
        stale_route_time,
        role,
        confederation_member,
        blackhole_authorized_prefixes,
        ebgp_multihop,
        ttl_security_hops,
        import_default_v6,
        next_hop_self,
        shutdown_message,
        idle_hold_time,
        max_idle_hold_time,
        automatic_retry_limit,
        send_rate_limit,
    } = request;

    let address: IpAddr = address
        .parse()
        .map_err(|_| Status::invalid_argument("address must be a valid IP address"))?;
    let port = if port == 0 {
        179
    } else {
        u16::try_from(port)
            .map_err(|_| Status::invalid_argument("port must be in range 1–65535"))?
    };
    // proto3 cannot tell an unset string from an empty one, so "" means
    // "no TCP MD5". Anything else must be a valid key (1–80 bytes).
    let md5_password = if md5_password.is_empty() {
        None
    } else {
        Some(
            Md5Password::try_from(md5_password)
                .map_err(|e| Status::invalid_argument(format!("md5_password: {e}")))?,
        )
    };
    let shutdown_message = shutdown_message
        .map(ShutdownMessage::try_from)
        .transpose()
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
    // An empty list is how proto3 sends an unset one: no agreement.
    let blackhole_authorized_prefixes = if blackhole_authorized_prefixes.is_empty() {
        None
    } else {
        Some(
            BlackholeScope::new(&blackhole_authorized_prefixes).map_err(|e| {
                Status::invalid_argument(format!("blackhole_authorized_prefixes: {e}"))
            })?,
        )
    };

    Ok(PeerConfig {
        address,
        port,
        remote_as,
        import_default: import_default_from_proto(import_default, "import_default")?,
        import_default_v6: import_default_from_proto(import_default_v6, "import_default_v6")?,
        export_default: export_default_from_proto(export_default)?,
        md5_password,
        ebgp_multihop: sixteen_bits("ebgp_multihop", ebgp_multihop)?,
        ttl_security_hops: sixteen_bits("ttl_security_hops", ttl_security_hops)?,
        // Not in the request: which peers are clients, and with it whether this
        // speaker is a reflector, is fixed when the daemon starts.
        is_rr_client: false,
        next_hop_self,
        originated_next_hop_v4: originated_next_hop_from_proto(
            originated_next_hop_v4,
            "originated_next_hop_v4",
        )?,
        originated_next_hop_v6: originated_next_hop_from_proto(
            originated_next_hop_v6,
            "originated_next_hop_v6",
        )?,
        hold_time: sixteen_bits("hold_time", hold_time)?,
        shutdown_message,
        connect_retry_time: sixteen_bits("connect_retry_time", connect_retry_time)?,
        advertisement_interval: sixteen_bits("advertisement_interval", advertisement_interval)?,
        idle_hold_time: sixteen_bits("idle_hold_time", idle_hold_time)?,
        max_idle_hold_time: sixteen_bits("max_idle_hold_time", max_idle_hold_time)?,
        automatic_retry_limit: sixteen_bits("automatic_retry_limit", automatic_retry_limit)?,
        send_rate_limit,
        max_prefixes_v4,
        max_prefixes_v6,
        max_prefixes_restart: sixteen_bits("max_prefixes_restart", max_prefixes_restart)?,
        role: role_from_proto(role)?,
        confederation_member,
        stale_route_time: sixteen_bits("stale_route_time", stale_route_time)?
            .map_or_else(StaleRouteTime::default, StaleRouteTime::from),
        blackhole_authorized_prefixes,
    })
}

/// A setting that is 16 bits in the config file and 32 on the wire, where
/// protobuf has nothing smaller. A larger value is refused, never cut short.
fn sixteen_bits(name: &str, value: Option<u32>) -> Result<Option<u16>, Status> {
    value
        .map(|value| {
            u16::try_from(value).map_err(|_| {
                Status::invalid_argument(format!(
                    "{name}: {value} is out of range (it does not fit in 16 bits)"
                ))
            })
        })
        .transpose()
}

/// An unset field is the default; a value this daemon does not know is refused,
/// not read as the default, so a newer client's setting is never silently
/// dropped.
fn originated_next_hop_from_proto(value: i32, field: &str) -> Result<OriginatedNextHop, Status> {
    match proto::OriginatedNextHopMode::try_from(value) {
        Ok(proto::OriginatedNextHopMode::Unspecified | proto::OriginatedNextHopMode::Rewrite) => {
            Ok(OriginatedNextHop::Rewrite)
        }
        Ok(proto::OriginatedNextHopMode::Preserve) => Ok(OriginatedNextHop::Preserve),
        Err(_) => Err(Status::invalid_argument(format!(
            "{field}: {value} is not a known originated next-hop mode"
        ))),
    }
}

/// RFC 9234 §4.1, Table 1, by name: the wire enum's numbers are its own.
fn role_from_proto(value: i32) -> Result<Option<PeerRole>, Status> {
    Ok(match proto::BgpRole::try_from(value) {
        Ok(proto::BgpRole::Unspecified) => None,
        Ok(proto::BgpRole::Provider) => Some(PeerRole::Provider),
        Ok(proto::BgpRole::Rs) => Some(PeerRole::RouteServer),
        Ok(proto::BgpRole::RsClient) => Some(PeerRole::RsClient),
        Ok(proto::BgpRole::Customer) => Some(PeerRole::Customer),
        Ok(proto::BgpRole::Peer) => Some(PeerRole::Peer),
        Err(_) => {
            return Err(Status::invalid_argument(format!(
                "role: {value} is not a known BGP Role"
            )));
        }
    })
}

/// `None` is an unset field. A value this daemon does not know is refused:
/// read as unset, it would give the peer a default the caller did not ask for.
fn policy_action(value: i32, field: &str) -> Result<Option<bool>, Status> {
    match PolicyAction::try_from(value) {
        Ok(PolicyAction::Accept) => Ok(Some(true)),
        Ok(PolicyAction::Reject) => Ok(Some(false)),
        Ok(PolicyAction::Unspecified) => Ok(None),
        Err(_) => Err(Status::invalid_argument(format!(
            "{field}: {value} is not a known policy action"
        ))),
    }
}

fn import_default_from_proto(value: i32, field: &str) -> Result<Option<ImportDefault>, Status> {
    Ok(policy_action(value, field)?.map(|accept| {
        if accept {
            ImportDefault::Accept
        } else {
            ImportDefault::Reject
        }
    }))
}

fn export_default_from_proto(value: i32) -> Result<Option<ExportDefault>, Status> {
    Ok(policy_action(value, "export_default")?.map(|accept| {
        if accept {
            ExportDefault::Accept
        } else {
            ExportDefault::Reject
        }
    }))
}

#[cfg(test)]
#[path = "grpc_peer_settings_tests.rs"]
mod tests;
