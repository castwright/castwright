// SPDX-License-Identifier: AGPL-3.0-or-later
fn main() {
    // libcef.so and its resources sit next to the binary (cef-dll-sys copies them there);
    // look for them there at run time.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
    }
}
