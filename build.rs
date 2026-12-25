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
    let sysroot = std::env::var("HAIKU_SYSROOT").unwrap_or_else(|_| {
        "/home/ltouati/projects/haiku/haiku-nvmm/generated.x86_64/cross-tools-x86_64/sysroot"
            .to_string()
    });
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
