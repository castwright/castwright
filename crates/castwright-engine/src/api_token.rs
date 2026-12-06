// SPDX-License-Identifier: AGPL-3.0-or-later
//! The API token every control client presents. `CASTWRIGHT_API_TOKEN` wins; otherwise it's
//! kept in `$XDG_STATE_HOME/castwright/api-token` (default `~/.local/state/…`, mode 0600),
//! created on first start. On Windows it's `%LOCALAPPDATA%\castwright\api-token`, whose
//! default ACL is already owner-only. Never logged; `castwright-engine control-url` prints a
//! link with it.
//!
//! The overlay token (read-only: stream events and on-air data, #215) works the same way:
//! `CASTWRIGHT_OVERLAY_TOKEN` or `overlay-token` beside the API token, printed by
//! `castwright-engine overlay-token`.

use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub fn default_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    Some(local.join("castwright").join("api-token"))
}

#[cfg(not(windows))]
pub fn default_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))?;
    Some(state.join("castwright").join("api-token"))
}

/// Where the overlay token lives when `CASTWRIGHT_OVERLAY_TOKEN_FILE` doesn't say.
pub fn default_overlay_path() -> Option<PathBuf> {
    default_path().and_then(|p| p.parent().map(|d| d.join("overlay-token")))
}

/// The token, from the environment or the file, creating the file if it's missing.
pub fn load_or_create(path: &Path) -> std::io::Result<String> {
    load_or_create_from("CASTWRIGHT_API_TOKEN", path)
}

/// The overlay token, from `CASTWRIGHT_OVERLAY_TOKEN` or the file, created if missing.
pub fn load_or_create_overlay(path: &Path) -> std::io::Result<String> {
    load_or_create_from("CASTWRIGHT_OVERLAY_TOKEN", path)
}

fn load_or_create_from(env: &str, path: &Path) -> std::io::Result<String> {
    if let Ok(t) = std::env::var(env)
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    if let Ok(t) = std::fs::read_to_string(path)
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    let token = generate()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(token.as_bytes())?;
    Ok(token)
}

/// 32 random bytes as hex.
fn generate() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_created_once_and_kept_private() {
        let dir = std::env::temp_dir().join(format!("cw-api-token-{}", std::process::id()));
        let path = dir.join("castwright/api-token");
        let a = load_or_create(&path).unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(load_or_create(&path).unwrap(), a, "kept across starts");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
