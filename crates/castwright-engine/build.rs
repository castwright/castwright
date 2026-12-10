// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cfg(media)`: this build has the media plane (compositor, mixer, sources, outputs). Always on
//! Linux; on macOS with the `media` feature (Phase 3, #355), which needs GStreamer to build.
//!
//! On macOS the engine binary also carries an Info.plist in `__TEXT,__info_plist` (#347). A
//! bare executable has no bundle, and macOS reads the camera and microphone usage strings
//! from that section when the engine asks for them, so the permission prompt has its text.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(media)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" || std::env::var_os("CARGO_FEATURE_MEDIA").is_some() {
        println!("cargo::rustc-cfg=media");
    }
    if os == "macos" {
        embed_info_plist();
    }
}

fn embed_info_plist() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>dev.castwright.engine</string>
	<key>CFBundleName</key>
	<string>Castwright engine</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>LSMinimumSystemVersion</key>
	<string>15.0</string>
	<key>NSCameraUsageDescription</key>
	<string>Castwright shows your cameras and capture cards in your stream and recordings.</string>
	<key>NSMicrophoneUsageDescription</key>
	<string>Castwright mixes your microphones and audio interfaces into your stream and recordings.</string>
</dict>
</plist>
"#
    );
    let path = out.join("Info.plist");
    std::fs::write(&path, plist).expect("write Info.plist");
    println!(
        "cargo::rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        path.display()
    );
}
