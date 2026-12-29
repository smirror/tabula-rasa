use prost::Message;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=wire.proto");
    println!("cargo:rustc-check-cfg=cfg(p20_archive)");
    println!("cargo:rerun-if-env-changed=SELECTION_P20");
    if std::env::var("SELECTION_P20").as_deref() == Ok("1") {
        println!("cargo:rustc-cfg=p20_archive");
    }
    println!("cargo:rerun-if-changed=src/sync_meter.c");
    if cfg!(feature = "sync-meter") {
        use std::{env, process::Command};
        assert_eq!(env::var("TARGET")?, "aarch64-apple-darwin");
        let out = env::var("OUT_DIR")?;
        let lib = format!("{out}/libselection_meter.dylib");
        let status = Command::new("clang")
            .args([
                "-dynamiclib",
                "-Wall",
                "-Werror",
                "-O2",
                "src/sync_meter.c",
                "-o",
                &lib,
            ])
            .status()?;
        assert!(status.success(), "meter build failed");
        println!("cargo:rustc-link-search=native={out}");
        println!("cargo:rustc-link-lib=dylib=selection_meter");
    }
    let descriptors = protox::compile(["wire.proto"], ["."])?;
    buffa_build::Config::new()
        .descriptor_set_bytes(descriptors.encode_to_vec())
        .files(&["wire.proto"])
        .lazy_views(true)
        .compile()?;
    Ok(())
}
