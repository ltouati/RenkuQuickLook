// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "haiku" {
        return;
    }

    println!("cargo:rerun-if-changed=cpp/quicklook_bridge.cpp");
    println!("cargo:rerun-if-changed=cpp/media_player_bridge.cpp");
    println!("cargo:rerun-if-changed=cpp/color_convert.h");
    println!("cargo:rerun-if-changed=cpp/media_ring.h");
    println!("cargo:rerun-if-env-changed=HAIKU_SYSROOT");
    println!("cargo:rerun-if-env-changed=RENKU_CROSS_TOOLS");
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");

    let sysroot = std::env::var("HAIKU_SYSROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("RENKU_CROSS_TOOLS")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|r| format!("{r}/sysroot"))
        })
        .or_else(|| {
            let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok()?;
            flags.split('\x1f').find_map(|p| {
                p.strip_prefix("link-arg=--sysroot=")
                    .or_else(|| p.strip_prefix("--sysroot="))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        })
        .or_else(|| {
            for var in ["CARGO_MANIFEST_DIR", "OUT_DIR"] {
                if let Ok(base) = std::env::var(var) {
                    for anc in std::path::Path::new(&base).ancestors() {
                        let cand = anc.join("haiku-nvmm/generated.x86_64/cross-tools-x86_64/sysroot");
                        if cand.is_dir() {
                            return Some(cand.to_string_lossy().into_owned());
                        }
                    }
                }
            }
            None
        })
        .expect("set HAIKU_SYSROOT or RENKU_CROSS_TOOLS when targeting Haiku");
    let inc = format!("{sysroot}/boot/system/develop/headers");
    let inc_os = format!("{inc}/os");
    cc::Build::new()
        .cpp(true)
        .file("cpp/quicklook_bridge.cpp")
        .file("cpp/media_player_bridge.cpp")
        .include(&inc)
        .include(&inc_os)
        .include(format!("{inc_os}/app"))
        .include(format!("{inc_os}/interface"))
        .include(format!("{inc_os}/media"))
        .include(format!("{inc_os}/storage"))
        .include(format!("{inc_os}/support"))
        .include(format!("{inc_os}/translation"))
        .include(format!("{inc_os}/kernel"))
        .flag("-std=c++17")
        .flag("-fno-exceptions")
        .flag("-Wall")
        .flag("-Wextra")
        .compile("renku_quicklook_bridge");
    println!("cargo:rustc-link-lib=be");
    println!("cargo:rustc-link-lib=media");
    println!("cargo:rustc-link-lib=translation");
}
