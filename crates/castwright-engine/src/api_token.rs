// SPDX-License-Identifier: AGPL-3.0-or-later
//! The API token every control client presents. `CASTWRIGHT_API_TOKEN` wins; otherwise it's
//! kept in `$XDG_STATE_HOME/castwright/api-token` (default `~/.local/state/…`, mode 0600),
//! created on first start. On Windows it's `%LOCALAPPDATA%\castwright\api-token`, whose
//! default ACL is already owner-only. Never logged; `castwright-engine control-url` prints a
//! link with it.
//!
//! The overlay token (read-only: stream events and on-air data, #215) works the same way:
//! `CASTWRIGHT_OVERLAY_TOKEN` or `overlay-token` beside the API token, printed by
//! `castwright-engine overlay-token`. `POST /overlay-token/rotate` replaces it with
//! [`rotate_overlay`], unless it comes from the environment.
//!
//! Extra tokens with their own scopes (#233) are kept in `tokens.json` beside them
//! (`CASTWRIGHT_TOKENS_FILE` to move it): ids, scopes and SHA-256 hashes, never a secret.
//! They're made and revoked over the API (`POST /tokens`, `DELETE /tokens/{id}`).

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

/// A new overlay token, written over the file at `path` (mode 0600). Refused when
/// `CASTWRIGHT_OVERLAY_TOKEN` is set: the next start would bring the old one back.
pub fn rotate_overlay(path: &Path) -> Result<String, String> {
    rotate_from("CASTWRIGHT_OVERLAY_TOKEN", path)
}

fn rotate_from(env: &str, path: &Path) -> Result<String, String> {
    if std::env::var(env).is_ok_and(|t| !t.trim().is_empty()) {
        return Err(format!(
            "the overlay token comes from {env}; change it there and restart the engine"
        ));
    }
    let token = generate().map_err(|e| format!("couldn't make a new overlay token: {e}"))?;
    write_private(path, &token).map_err(|e| {
        format!(
            "couldn't save the new overlay token to {}: {e}",
            path.display()
        )
    })?;
    Ok(token)
}

/// Writes `token` to `path` (mode 0600 on Unix) through a temporary file beside it, so a
/// crash never leaves half a token.
fn write_private(path: &Path, token: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("new");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp)?;
    f.write_all(token.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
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
    write_private(path, &token)?;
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

    #[test]
    fn rotating_replaces_the_file_privately() {
        let dir = std::env::temp_dir().join(format!("cw-overlay-rotate-{}", std::process::id()));
        let path = dir.join("castwright/overlay-token");
        let env = "CASTWRIGHT_TEST_UNSET_OVERLAY_TOKEN";
        let old = load_or_create_from(env, &path).unwrap();
        let new = rotate_from(env, &path).unwrap();
        assert_ne!(new, old);
        assert_eq!(new.len(), 64);
        assert_eq!(
            load_or_create_from(env, &path).unwrap(),
            new,
            "kept for the next start"
        );
        assert!(!path.with_extension("new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotating_a_token_from_the_environment_is_refused() {
        let dir = std::env::temp_dir().join(format!("cw-overlay-env-{}", std::process::id()));
        let path = dir.join("overlay-token");
        // PATH is always set: it stands in for CASTWRIGHT_OVERLAY_TOKEN.
        let why = rotate_from("PATH", &path).unwrap_err();
        assert!(why.contains("PATH"), "{why}");
        assert!(!path.exists(), "nothing written");
    }
}
