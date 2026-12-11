//! The management API's protobuf types, generated as `crates/ironbgpd/build.rs`
//! generates them, for the targets that compile daemon modules by path
//! (`originated_store` reads a route payload as `ironbgp.v1.Route`).
//!
//! Requires `protoc` on `PATH`, as the daemon's build does.

#![forbid(unsafe_code)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    let out_dir = std::env::var("OUT_DIR")?;
    let proto_root = std::path::Path::new(&manifest)
        .ancestors()
        .nth(2)
        .expect("the fuzz crate lives at tools/ironbgp-fuzz in the repository")
        .join("proto");

    tonic_prost_build::configure()
        .build_client(false)
        .skip_debug([".ironbgp.v1.AddPeerRequest"])
        .file_descriptor_set_path(std::path::Path::new(&out_dir).join("ironbgp_descriptor.bin"))
        .compile_protos(
            &[proto_root.join("ironbgp/v1/management.proto")],
            &[proto_root],
        )?;
    println!("cargo:rerun-if-changed=../../proto");
    Ok(())
}
