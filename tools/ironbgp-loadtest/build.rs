#![forbid(unsafe_code)]
//! `GoBGP`'s gRPC API, for `headtohead --mode outbound`, which loads routes
//! into `GoBGP` and `RustyBGP` through `AddPathStream`. The protos are the ones
//! `ironbgp-stress` (`capacity`) already carries, compiled from there rather
//! than copied.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    // GoBGP v4 protos import each other as "api/<name>.proto", so the include
    // root is proto/ (with the files at proto/api/*.proto).
    let proto_dir = std::path::Path::new(&manifest).join("../ironbgp-stress/proto");
    let api_dir = proto_dir.join("api");
    println!("cargo:rerun-if-changed={}", api_dir.display());
    tonic_prost_build::configure()
        .build_server(false)
        .compile_protos(
            &[
                api_dir.join("gobgp.proto"),
                api_dir.join("attribute.proto"),
                api_dir.join("nlri.proto"),
            ],
            &[proto_dir],
        )?;
    Ok(())
}
