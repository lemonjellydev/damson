//! Compile only the native entry point of the bundled macOS service.
#![forbid(unsafe_code)]
use std::{env, error::Error, path::Path, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=src/service.m");
    if env::var_os("CARGO_FEATURE_XPC").is_none()
        || env::var_os("CARGO_CFG_TARGET_OS").as_deref() != Some("macos".as_ref())
    {
        return Ok(());
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH")?.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        _ => return Err("unsupported macOS architecture".into()),
    };
    let object = Path::new(&env::var("OUT_DIR")?).join("service.o");
    if !Command::new("clang")
        .args([
            "-fobjc-arc",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-arch",
            arch,
            "-O2",
            "-c",
            "src/service.m",
            "-o",
        ])
        .arg(&object)
        .status()?
        .success()
    {
        return Err("cannot compile the XPC service".into());
    }
    println!(
        "cargo:rustc-link-arg-bin=damson-picture-service={}",
        object.display()
    );
    println!("cargo:rustc-link-lib=framework=Security");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=Foundation");
    Ok(())
}
