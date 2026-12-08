// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where plugins live (#234, `docs/plugin-api.md` §2): `CASTWRIGHT_PLUGINS_DIR` when set,
//! otherwise `castwright/plugins` in the OS's config folder (`$XDG_CONFIG_HOME` or
//! `~/.config` on Linux, `~/Library/Application Support` on macOS, `%APPDATA%` on Windows).
//! Each plugin is a folder there holding a `castwright-plugin.toml`. The folder needn't
//! exist: then there are no plugins.

use std::path::PathBuf;

pub fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CASTWRIGHT_PLUGINS_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    Some(dirs::config_dir()?.join("castwright").join("plugins"))
}
