fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure()
        .bytes(".rua.controller.v1.ModelAsset.content")
        .build_server(std::env::var_os("CARGO_FEATURE_SERVER").is_some())
        .compile_protos(&["controller.proto"], &["."])?;
    Ok(())
}
