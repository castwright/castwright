// SPDX-License-Identifier: AGPL-3.0-or-later
//! Window-capture restore tokens on disk, so a picked window survives engine restarts.
//! `$XDG_STATE_HOME/castwright/restore-tokens.toml` (default `~/.local/state/…`), one key per
//! source id. Written atomically after every token change (tokens are single-use).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct FileTokenStore {
    path: PathBuf,
    tokens: Mutex<BTreeMap<String, String>>,
}

impl FileTokenStore {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let tokens = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| toml::from_str::<BTreeMap<String, String>>(&t).ok())
            .unwrap_or_default();
        Self {
            path,
            tokens: Mutex::new(tokens),
        }
    }

    /// The default location: `$XDG_STATE_HOME/castwright/restore-tokens.toml`.
    pub fn default_path() -> Option<PathBuf> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))?;
        Some(state.join("castwright").join("restore-tokens.toml"))
    }

    pub fn load(&self, key: &str) -> Option<String> {
        self.tokens.lock().unwrap().get(key).cloned()
    }

    pub fn save(&self, key: &str, token: &str) -> std::io::Result<()> {
        let mut tokens = self.tokens.lock().unwrap();
        tokens.insert(key.into(), token.into());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(&*tokens).map_err(std::io::Error::other)?;
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_persist_across_opens() {
        let dir = std::env::temp_dir().join(format!("cw-tokens-test-{}", std::process::id()));
        let path = dir.join("state/castwright/restore-tokens.toml");
        let a = FileTokenStore::open(&path);
        assert_eq!(a.load("pulseview"), None);
        a.save("pulseview", "t1").unwrap();
        a.save("pulseview", "t2").unwrap();
        a.save("terminal", "t3").unwrap();
        let b = FileTokenStore::open(&path);
        assert_eq!(b.load("pulseview").as_deref(), Some("t2"));
        assert_eq!(b.load("terminal").as_deref(), Some("t3"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
