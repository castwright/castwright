// SPDX-License-Identifier: AGPL-3.0-or-later
//! The obs-websocket listener's password. Tools built for OBS (benchhud among them) read the
//! password from OBS's own `plugin_config/obs-websocket/config.json`, so by default Castwright
//! uses the same one: nothing to copy or configure. `CASTWRIGHT_OBS_PASSWORD_REF`
//! (`keyring:…` or `env:…`) sets a different one.

use std::path::{Path, PathBuf};

/// Where OBS keeps its WebSocket server's settings on this machine.
pub fn obs_config_path() -> Option<PathBuf> {
    let tail = Path::new("obs-studio/plugin_config/obs-websocket/config.json");
    if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME")?;
        return Some(
            Path::new(&home)
                .join("Library/Application Support")
                .join(tail),
        );
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))?;
    Some(config.join(tail))
}

/// OBS's password from its settings file's text: `None` when it doesn't require one.
pub fn from_obs_config(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if !v["auth_required"].as_bool().unwrap_or(true) {
        return None;
    }
    v["server_password"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(String::from)
}

/// The password, and where it came from (for the log; never the password itself).
pub fn resolve() -> Result<(Option<String>, String), String> {
    if let Ok(reference) = std::env::var("CASTWRIGHT_OBS_PASSWORD_REF") {
        let p = crate::secrets::resolve(&reference)?;
        return Ok((Some(p), reference));
    }
    match obs_config_path() {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => Ok((from_obs_config(&text), path.display().to_string())),
            Err(_) => Ok((None, "no OBS settings found".into())),
        },
        None => Ok((None, "no OBS settings found".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::from_obs_config;

    #[test]
    fn obs_settings_give_the_password_only_when_auth_is_on() {
        assert_eq!(
            from_obs_config(
                r#"{"auth_required": true, "server_password": "hunter2", "server_port": 4455}"#
            ),
            Some("hunter2".into())
        );
        assert_eq!(
            from_obs_config(r#"{"auth_required": false, "server_password": "hunter2"}"#),
            None
        );
        assert_eq!(
            from_obs_config(r#"{"auth_required": true, "server_password": ""}"#),
            None
        );
        assert_eq!(from_obs_config("not json"), None);
    }
}
