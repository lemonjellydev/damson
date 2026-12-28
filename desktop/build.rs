use std::{env, error::Error, fs, path::Path};

/// Oldest supported macOS version, also in `desktop/macos/Info.plist`. The check of
/// the decoder services needs an XPC function from 14.4. Without a target, clang
/// assumes the version of the SDK and removes the checks for newer functions.
const MACOS: &str = "14.4";

fn main() -> Result<(), Box<dyn Error>> {
    if env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some("macos".as_ref()) {
        let arch = match env::var("CARGO_CFG_TARGET_ARCH")?.as_str() {
            "aarch64" => "arm64",
            "x86_64" => "x86_64",
            _ => return Err("unsupported macOS architecture".into()),
        };
        println!("cargo:rustc-env=MACOSX_DEPLOYMENT_TARGET={MACOS}");
        let out = env::var("OUT_DIR")?;
        for (source, object, flag) in [
            ("src/runtime/keychain.c", "keychain.o", "-std=c11"),
            (
                "src/runtime/files/decoder/channel.m",
                "channel.o",
                "-fobjc-arc",
            ),
            ("src/runtime/devices/queue.m", "queue.o", "-fobjc-arc"),
            ("src/hotkeys/mac.c", "hotkeys.o", "-std=c11"),
            ("src/runtime/screen/capture.m", "capture.o", "-fobjc-arc"),
        ] {
            println!("cargo:rerun-if-changed={source}");
            let object = Path::new(&out).join(object);
            let status = std::process::Command::new("/usr/bin/clang")
                .args([
                    flag, "-Wall", "-Wextra", "-Werror", "-arch", arch, "-O2", "-c", source, "-o",
                ])
                .arg(&object)
                .arg(format!("-mmacosx-version-min={MACOS}"))
                .status()?;
            if !status.success() {
                return Err(format!("cannot compile {source}").into());
            }
            println!("cargo:rustc-link-arg={}", object.display());
        }
        for framework in [
            "CoreFoundation",
            "Security",
            "Foundation",
            "AVFoundation",
            "AudioToolbox",
            "Carbon",
            "CoreGraphics",
            "CoreMedia",
            "CoreVideo",
            "ImageIO",
            "ScreenCaptureKit",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    // Use the same widget style on all supported platforms.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/windows.slint", config)?;
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        const ICON: &str = "logo/damson.ico";
        println!("cargo:rerun-if-changed={ICON}");
        let file = Path::new(&env::var("OUT_DIR")?).join("icon.res");
        let resources = resources(&fs::read(ICON)?).ok_or("damaged icon file")?;
        fs::write(&file, resources)?;
        println!("cargo:rustc-link-arg-bins={}", file.display());
    }
    Ok(())
}

/// Emit a Windows resource file for the MSVC and LLD linkers. Explorer
/// and the window initialization code both use icon group 1.
fn resources(ico: &[u8]) -> Option<Vec<u8>> {
    const ICON: u16 = 3;
    const ICON_GROUP: u16 = 14;
    let (head, rest) = ico.split_at_checked(6)?;
    let count = u16::from_le_bytes([head[4], head[5]]);
    if head[..4] != [0, 0, 1, 0] || count == 0 {
        return None;
    }
    let list = rest.as_chunks::<16>().0.get(..count.into())?;
    // Every resource file starts with an empty entry.
    let mut out = entry(0, 0, &[]);
    let mut group = head.to_vec();
    for (number, about) in (1..=count).zip(list) {
        let (parts, _) = about.as_chunks::<4>();
        let [size, start] = [parts[2], parts[3]].map(|part| u32::from_le_bytes(part) as usize);
        out.extend(entry(ICON, number, ico.get(start..)?.get(..size)?));
        // A group resource references individual images by ID, whereas ICO uses byte offsets.
        group.extend(&about[..12]);
        group.extend(number.to_le_bytes());
    }
    out.extend(entry(ICON_GROUP, 1, &group));
    Some(out)
}

fn entry(kind: u16, number: u16, data: &[u8]) -> Vec<u8> {
    const HEADER: u32 = 32;
    // Match the movable and discardable flags emitted by Windows resource compilers.
    let flags: u16 = if kind == 0 { 0 } else { 0x1010 };
    let mut out = Vec::new();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(HEADER.to_le_bytes());
    // Prefix integer resource IDs with 0xFFFF to distinguish them from string names.
    for part in [0xFFFF, kind, 0xFFFF, number] {
        out.extend(part.to_le_bytes());
    }
    out.extend([0; 4]);
    out.extend(flags.to_le_bytes());
    out.extend([0; 10]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}
