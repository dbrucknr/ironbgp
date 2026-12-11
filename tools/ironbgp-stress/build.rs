#![forbid(unsafe_code)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    // GoBGP v4 protos import each other as "api/<name>.proto", so the include
    // root must be proto/ (with the files living at proto/api/*.proto).
    let proto_dir = std::path::Path::new(&manifest).join("proto");
    let api_dir = proto_dir.join("api");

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

    // ironbgpd's management API, for the `capacity` binary's paged
    // `ListOriginatedRoutes` and `CompleteReplay` (ironbgp-client keeps its
    // generated types private).
    let ironbgp_proto = std::path::Path::new(&manifest)
        .ancestors()
        .nth(2)
        .expect("crate lives at tools/ironbgp-stress in the workspace")
        .join("proto");
    tonic_prost_build::configure()
        .build_server(false)
        .compile_protos(
            &[ironbgp_proto.join("ironbgp/v1/management.proto")],
            &[ironbgp_proto],
        )?;

    Ok(())
}
