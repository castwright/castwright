// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where user themes (`*.cwtheme.toml`, castwright/castwright#167) live:
//! `CASTWRIGHT_THEMES_DIR` when set, otherwise `castwright/themes` in the platform's config
//! folder (`$XDG_CONFIG_HOME` or `~/.config` on Linux, `~/Library/Application Support` on
//! macOS, `%APPDATA%` on Windows; see [`castwright_core::paths`]). The folder needn't exist; the built-in dark and light themes are always there.

use std::path::PathBuf;

pub fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CASTWRIGHT_THEMES_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    Some(castwright_core::paths::config_dir()?.join("themes"))
}
