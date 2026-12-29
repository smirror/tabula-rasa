use prost::Message;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=wire.proto");
    let descriptors = protox::compile(["wire.proto"], ["."])?;
    buffa_build::Config::new()
        .descriptor_set_bytes(descriptors.encode_to_vec())
        .files(&["wire.proto"])
        .lazy_views(true)
        .compile()?;
    Ok(())
}
