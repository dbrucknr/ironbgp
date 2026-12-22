// Generated protobuf/gRPC types and client stubs.
// Clippy lints are suppressed — this module is controlled by tonic_prost_build.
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
            .field("originated_next_hop_v4", originated_next_hop_v4)
            .field("originated_next_hop_v6", originated_next_hop_v6)
            .field("advertisement_interval", advertisement_interval)
            .field("max_prefixes_v4", max_prefixes_v4)
            .field("max_prefixes_v6", max_prefixes_v6)
            .field("max_prefixes_restart", max_prefixes_restart)
            .field("md5_password", &format_args!("{md5_password}"))
            .finish()
    }
}
