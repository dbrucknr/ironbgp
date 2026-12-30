// Generated protobuf/gRPC types.  Clippy lints are suppressed because this
// module is controlled by tonic_prost_build — we cannot fix what it emits.
#![allow(clippy::all, clippy::pedantic, clippy::nursery)]

tonic::include_proto!("ironbgp.v1");

/// Hand-written because `build.rs` turns off the derived `Debug`, which would
/// print `md5_password`. The destructuring makes a new proto field a compile
/// error here until it is listed.
impl std::fmt::Debug for AddPeerRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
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
        } = self;
        let md5_password = if md5_password.is_empty() {
            "<unset>"
        } else {
            "<redacted>"
        };
        f.debug_struct("AddPeerRequest")
            .field("address", address)
            .field("remote_as", remote_as)
            .field("port", port)
            .field("import_default", import_default)
            .field("export_default", export_default)
            .field("md5_password", &format_args!("{md5_password}"))
            .field("originated_next_hop_v4", originated_next_hop_v4)
            .field("originated_next_hop_v6", originated_next_hop_v6)
            .field("advertisement_interval", advertisement_interval)
            .field("max_prefixes_v4", max_prefixes_v4)
            .field("max_prefixes_v6", max_prefixes_v6)
            .field("max_prefixes_restart", max_prefixes_restart)
            .field("hold_time", hold_time)
            .field("connect_retry_time", connect_retry_time)
            .field("stale_route_time", stale_route_time)
            .field("role", role)
            .field("confederation_member", confederation_member)
            .field(
                "blackhole_authorized_prefixes",
                blackhole_authorized_prefixes,
            )
            .field("ebgp_multihop", ebgp_multihop)
            .field("ttl_security_hops", ttl_security_hops)
            .field("import_default_v6", import_default_v6)
            .field("next_hop_self", next_hop_self)
            .field("shutdown_message", shutdown_message)
            .field("idle_hold_time", idle_hold_time)
            .field("max_idle_hold_time", max_idle_hold_time)
            .field("automatic_retry_limit", automatic_retry_limit)
            .field("send_rate_limit", send_rate_limit)
            .finish()
    }
}

/// Binary file descriptor set emitted by `build.rs`.
///
/// Used by the gRPC server reflection service so clients (e.g. `grpcurl`)
/// can discover all services and their schemas without needing `--proto`
/// flags.
pub(crate) const FILE_DESCRIPTOR_SET: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/ironbgp_descriptor.bin"));

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::AddPeerRequest;

    fn request(md5_password: &str) -> AddPeerRequest {
        AddPeerRequest {
            address: "10.0.0.2".into(),
            remote_as: 65002,
            md5_password: md5_password.into(),
            ..Default::default()
        }
    }

    #[test]
    fn add_peer_request_debug_says_only_whether_md5_is_set() {
        assert!(format!("{:?}", request("")).contains("md5_password: <unset>"));
        assert!(format!("{:?}", request("k")).contains("md5_password: <redacted>"));
    }

    proptest! {
        /// A request off the wire is unvalidated, so this holds for any
        /// non-empty string, over-long ones included, and through the
        /// `tonic::Request` wrapper.
        #[test]
        fn prop_add_peer_request_debug_never_depends_on_the_password(
            password in "\\PC{1,100}"
        ) {
            let reference = request("reference");
            let req = request(&password);
            prop_assert_eq!(format!("{req:?}"), format!("{reference:?}"));
            prop_assert_eq!(format!("{req:#?}"), format!("{reference:#?}"));
            prop_assert_eq!(
                format!("{:?}", tonic::Request::new(req)),
                format!("{:?}", tonic::Request::new(reference))
            );
        }
    }
}
