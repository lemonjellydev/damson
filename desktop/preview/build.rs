//! Compile the native parts of the bundled macOS service.
#![forbid(unsafe_code)]
use std::{env, error::Error, path::Path, process::Command};

/// Same version as in `desktop/build.rs` and `desktop/macos/Info.plist`.
const MACOS: &str = "14.4";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=src/service.m");
    println!("cargo:rerun-if-changed=src/clip.m");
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
    println!("cargo:rustc-env=MACOSX_DEPLOYMENT_TARGET={MACOS}");
    for name in ["service", "clip"] {
        let object = Path::new(&env::var("OUT_DIR")?).join(format!("{name}.o"));
        let source = format!("src/{name}.m");
        if !Command::new("clang")
            .args(["-fobjc-arc", "-Wall", "-Wextra", "-Werror", "-arch", arch])
            .args(["-O2", "-c", &source, "-o"])
            .arg(&object)
            .arg(format!("-mmacosx-version-min={MACOS}"))
            .status()?
            .success()
        {
            return Err(format!("cannot compile {source}").into());
        }
        println!(
            "cargo:rustc-link-arg-bin=damson-picture-service={}",
            object.display()
        );
    }
    for framework in [
        "AudioToolbox",
        "CoreFoundation",
        "CoreMedia",
        "CoreVideo",
        "Foundation",
        "Security",
        "VideoToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    Ok(())
}
