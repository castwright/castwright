// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where user themes (`*.cwtheme.toml`, castwright/castwright#167) live:
//! `CASTWRIGHT_THEMES_DIR` when set, otherwise `castwright/themes` in the platform's config
//! folder (`$XDG_CONFIG_HOME` or `~/.config` on Linux, `~/Library/Application Support` on
//! macOS). The folder needn't exist; the built-in dark and light themes are always there.

use std::path::{Path, PathBuf};

pub fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CASTWRIGHT_THEMES_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let home = std::env::var_os("HOME");
    let config = if cfg!(target_os = "macos") {
        Path::new(&home?).join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|h| Path::new(&h).join(".config")))?
    };
    Some(config.join("castwright").join("themes"))
}
