// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cfg(media)`: this build has the media plane (compositor, mixer, sources, outputs). Always on
//! Linux; on macOS with the `media` feature (Phase 3, #355), which needs GStreamer to build.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(media)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" || std::env::var_os("CARGO_FEATURE_MEDIA").is_some() {
        println!("cargo::rustc-cfg=media");
    }
}
