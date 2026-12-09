// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where Castwright keeps its files on each OS (#351). Every default config and state path
//! comes from here, built on the `dirs` crate, so macOS and Windows get their own folders and
//! Linux keeps the XDG ones it has always used:
//!
//! | | state (tokens, layouts, stream events, plugin logs) | config (themes, plugins) |
//! |---|---|---|
//! | Linux | `$XDG_STATE_HOME/castwright`, else `~/.local/state/castwright` | `$XDG_CONFIG_HOME/castwright`, else `~/.config/castwright` |
//! | macOS | `~/Library/Application Support/castwright` | `~/Library/Application Support/castwright` |
//! | Windows | `%LOCALAPPDATA%\castwright` | `%APPDATA%\castwright` |
//!
//! macOS engines before #351 kept their state in `~/.local/state/castwright`. While that folder
//! exists and the new one doesn't, it's still used, so an existing API token, overlay token
//! and layouts carry on working. `$XDG_STATE_HOME` set on macOS still wins, as before.
//!
//! Each caller's own `CASTWRIGHT_*` override (for one file or folder) stays with the caller.

use std::path::{Path, PathBuf};

/// The folder name under each OS folder.
const APP: &str = "castwright";

/// Which OS's rules to apply. Every Unix that isn't macOS follows the XDG rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    MacOs,
    Windows,
}

impl Os {
    pub const CURRENT: Os = if cfg!(target_os = "macos") {
        Os::MacOs
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    };
}

/// The OS folders the paths are built from, as `dirs` (or a test) reports them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bases {
    /// The folder Castwright's state goes in (before `castwright/`).
    pub state: Option<PathBuf>,
    /// The OS's per-user config folder (before `castwright/`).
    pub config: Option<PathBuf>,
    /// An older state folder still used while it exists and `state`'s doesn't (macOS).
    pub legacy_state: Option<PathBuf>,
}

impl Bases {
    /// This machine's folders.
    pub fn current() -> Self {
        Self::for_os(
            Os::CURRENT,
            |k| std::env::var_os(k).map(PathBuf::from),
            Dirs {
                home: dirs::home_dir(),
                state: dirs::state_dir(),
                data_local: dirs::data_local_dir(),
                config: dirs::config_dir(),
            },
        )
    }

    /// `os`'s rules applied to what `dirs` found and the environment `env` reads.
    pub fn for_os(os: Os, env: impl Fn(&str) -> Option<PathBuf>, d: Dirs) -> Self {
        match os {
            // `dirs::state_dir` is `$XDG_STATE_HOME` (when absolute) or `~/.local/state`.
            Os::Linux => Self {
                state: d.state,
                config: d.config,
                legacy_state: None,
            },
            Os::MacOs => Self {
                state: env("XDG_STATE_HOME")
                    .filter(|p| p.is_absolute())
                    .or(d.data_local),
                config: d.config,
                legacy_state: d.home.map(|h| h.join(".local").join("state")),
            },
            Os::Windows => Self {
                state: d.data_local,
                config: d.config,
                legacy_state: None,
            },
        }
    }

    /// The `castwright` state folder, honouring a legacy one that exists (see the module doc).
    pub fn state_dir_with(&self, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        let new = self.state.as_ref().map(|s| s.join(APP));
        if let Some(old) = self.legacy_state.as_ref().map(|s| s.join(APP))
            && exists(&old)
            && !new.as_deref().is_some_and(&exists)
        {
            return Some(old);
        }
        new
    }

    /// The `castwright` config folder.
    pub fn config_dir(&self) -> Option<PathBuf> {
        self.config.as_ref().map(|c| c.join(APP))
    }
}

/// What `dirs` reports, kept apart so tests can give any OS's answers.
#[derive(Debug, Clone, Default)]
pub struct Dirs {
    pub home: Option<PathBuf>,
    pub state: Option<PathBuf>,
    pub data_local: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

/// Castwright's state folder on this machine: tokens, layouts, stream events, plugin logs.
pub fn state_dir() -> Option<PathBuf> {
    Bases::current().state_dir_with(Path::is_dir)
}

/// Castwright's config folder on this machine: themes, plugins.
pub fn config_dir() -> Option<PathBuf> {
    Bases::current().config_dir()
}

/// The OS's own per-user config folder (`~/.config`, `~/Library/Application Support`,
/// `%APPDATA%`), for finding another app's settings, such as OBS's.
pub fn os_config_dir() -> Option<PathBuf> {
    dirs::config_dir()
}

/// The user's home folder.
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn linux_dirs(state: &str, config: &str) -> Dirs {
        Dirs {
            home: Some(p("/home/a")),
            state: Some(p(state)),
            data_local: Some(p("/home/a/.local/share")),
            config: Some(p(config)),
        }
    }

    fn mac_dirs() -> Dirs {
        Dirs {
            home: Some(p("/Users/a")),
            state: None,
            data_local: Some(p("/Users/a/Library/Application Support")),
            config: Some(p("/Users/a/Library/Application Support")),
        }
    }

    #[test]
    fn linux_is_the_xdg_folders_dirs_reports() {
        // `dirs` already applied $XDG_STATE_HOME / $XDG_CONFIG_HOME or the ~/.local/state,
        // ~/.config defaults; the paths are exactly what the engine used before #351.
        let b = Bases::for_os(
            Os::Linux,
            |_| None,
            linux_dirs("/home/a/.local/state", "/home/a/.config"),
        );
        assert_eq!(
            b.state_dir_with(|_| false),
            Some(p("/home/a/.local/state/castwright"))
        );
        assert_eq!(b.config_dir(), Some(p("/home/a/.config/castwright")));
        let b = Bases::for_os(Os::Linux, |_| None, linux_dirs("/x/state", "/x/config"));
        assert_eq!(b.state_dir_with(|_| true), Some(p("/x/state/castwright")));
        assert_eq!(b.config_dir(), Some(p("/x/config/castwright")));
    }

    #[test]
    fn macos_uses_application_support() {
        let b = Bases::for_os(Os::MacOs, |_| None, mac_dirs());
        assert_eq!(
            b.state_dir_with(|_| false),
            Some(p("/Users/a/Library/Application Support/castwright"))
        );
        assert_eq!(
            b.config_dir(),
            Some(p("/Users/a/Library/Application Support/castwright"))
        );
    }

    #[test]
    fn macos_keeps_an_existing_legacy_state_folder() {
        let b = Bases::for_os(Os::MacOs, |_| None, mac_dirs());
        let legacy = p("/Users/a/.local/state/castwright");
        let new = p("/Users/a/Library/Application Support/castwright");
        // Only the old one exists: keep using it.
        assert_eq!(
            b.state_dir_with(|d| d == legacy.as_path()),
            Some(legacy.clone())
        );
        // Both exist: the new one.
        assert_eq!(b.state_dir_with(|_| true), Some(new.clone()));
        // Neither: the new one.
        assert_eq!(b.state_dir_with(|_| false), Some(new));
    }

    #[test]
    fn macos_honours_an_absolute_xdg_state_home() {
        // Absolute on the host running the test: `/tmp` isn't, on Windows.
        let root = if cfg!(windows) {
            p(r"C:\tmp")
        } else {
            p("/tmp")
        };
        let state = root.join("state");
        let env = |k: &str| (k == "XDG_STATE_HOME").then(|| state.clone());
        let b = Bases::for_os(Os::MacOs, env, mac_dirs());
        assert_eq!(b.state_dir_with(|_| false), Some(state.join("castwright")));
        let env = |k: &str| (k == "XDG_STATE_HOME").then(|| p("relative"));
        let b = Bases::for_os(Os::MacOs, env, mac_dirs());
        assert_eq!(
            b.state_dir_with(|_| false),
            Some(p("/Users/a/Library/Application Support/castwright"))
        );
    }

    #[test]
    fn windows_is_local_appdata_and_appdata() {
        let d = Dirs {
            home: Some(p(r"C:\Users\a")),
            state: None,
            data_local: Some(p(r"C:\Users\a\AppData\Local")),
            config: Some(p(r"C:\Users\a\AppData\Roaming")),
        };
        let b = Bases::for_os(Os::Windows, |_| None, d);
        assert_eq!(
            b.state_dir_with(|_| true),
            Some(p(r"C:\Users\a\AppData\Local").join("castwright"))
        );
        assert_eq!(
            b.config_dir(),
            Some(p(r"C:\Users\a\AppData\Roaming").join("castwright"))
        );
    }

    #[test]
    fn no_home_means_no_folder() {
        let b = Bases::for_os(Os::Linux, |_| None, Dirs::default());
        assert_eq!(b.state_dir_with(|_| true), None);
        assert_eq!(b.config_dir(), None);
    }
}
