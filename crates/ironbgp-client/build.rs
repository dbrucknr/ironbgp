#![forbid(unsafe_code)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let proto_root = manifest.join("proto");

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        // AddPeerRequest carries a TCP MD5 password; `src/proto.rs` writes
        // its `Debug` by hand.
        .skip_debug([".ironbgp.v1.AddPeerRequest"])
        .compile_protos(
            &[proto_root.join("ironbgp/v1/management.proto")],
            &[proto_root],
        )?;

    Ok(())
}
