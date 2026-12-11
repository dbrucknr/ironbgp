//! Code generation for the gRPC management API.
//!
//! Requires `protoc` on `PATH`.  On macOS: `brew install protobuf`.
//! On Debian/Ubuntu: `apt install -y protobuf-compiler`.

#![forbid(unsafe_code)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    let out_dir = std::env::var("OUT_DIR")?;
    let proto_root = std::path::Path::new(&manifest)
        .ancestors()
        .nth(2)
        .expect("ironbgpd crate must live at crates/ironbgpd in the workspace")
        .join("proto");

    tonic_prost_build::configure()
        .build_client(false)
        // AddPeerRequest carries a TCP MD5 password; `src/proto.rs` writes
        // its `Debug` by hand.
        .skip_debug([".ironbgp.v1.AddPeerRequest"])
        .file_descriptor_set_path(std::path::Path::new(&out_dir).join("ironbgp_descriptor.bin"))
        .compile_protos(
            &[proto_root.join("ironbgp/v1/management.proto")],
            &[proto_root],
        )?;

    Ok(())
}
