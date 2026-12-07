fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("..").join("..").join("proto");
    let api_proto = proto_dir.join("api.proto");
    tonic_build::configure()
        .build_server(false)
        .build_client(false)
        .compile_protos(&[api_proto], std::slice::from_ref(&proto_dir))?;
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .extern_path(".kcore.api", "crate::api_proto")
        .compile_protos(
            &[proto_dir.join("network_provisioner.proto")],
            std::slice::from_ref(&proto_dir),
        )?;
    Ok(())
}
