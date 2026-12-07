fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("..").join("..").join("proto");
    let controller_proto = proto_dir.join("controller.proto");
    let node_proto = proto_dir.join("node.proto");

    let api_proto = proto_dir.join("api.proto");
    tonic_build::configure()
        .build_server(false)
        .build_client(false)
        .compile_protos(&[api_proto], std::slice::from_ref(&proto_dir))?;

    tonic_build::configure()
        .build_server(false)
        .build_client(true)
        .extern_path(".kcore.api", "crate::api_proto")
        .compile_protos(&[controller_proto], std::slice::from_ref(&proto_dir))?;

    tonic_build::configure()
        .build_server(false)
        .build_client(true)
        .extern_path(".kcore.api", "crate::api_proto")
        .compile_protos(&[node_proto], std::slice::from_ref(&proto_dir))?;

    let vault_install_proto = proto_dir.join("vault_install.proto");
    tonic_build::configure()
        .build_server(false)
        .build_client(true)
        .compile_protos(&[vault_install_proto], std::slice::from_ref(&proto_dir))?;

    Ok(())
}
