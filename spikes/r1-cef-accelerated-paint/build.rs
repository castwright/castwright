// SPDX-License-Identifier: AGPL-3.0-or-later
fn main() {
    // libcef.so sits next to the binary (cef-dll-sys copies it there).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
    }
}
