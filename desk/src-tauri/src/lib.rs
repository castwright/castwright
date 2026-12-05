// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright desk shell (§2.14). The page does the work over the engine's API; the shell builds
//! the window, keeps which engine to talk to (the address in the app's config folder, the token
//! in the OS keychain), and remembers where the window was, so a desk put on the small display
//! opens there next time.
//!
//! A desk started by a script (the bench's, say) can skip the keychain: `CASTWRIGHT_DESK_URL`
//! and `CASTWRIGHT_DESK_TOKEN_FILE` name the engine and a file holding its token, the way the
//! engine itself reads `CASTWRIGHT_API_TOKEN_FILE`.
//!
//! URL docks live in [`docks`].

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, LogicalPosition, Manager, WebviewBuilder, WebviewUrl, window::WindowBuilder,
};

mod docks;

const KEYRING_SERVICE: &str = "castwright-desk";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub url: String,
    pub token: String,
}

/// What goes in the config file: everything but the token.
#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    url: String,
}

fn config_file(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("connection.json"))
}

fn token_entry(url: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, url).map_err(|e| e.to_string())
}

/// The connection the environment names, if it names one.
fn connection_from_env(
    url: Option<String>,
    token_file: Option<PathBuf>,
) -> Result<Option<Connection>, String> {
    let Some(url) = url.filter(|u| !u.trim().is_empty()) else {
        return Ok(None);
    };
    let token = match token_file {
        Some(path) => std::fs::read_to_string(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .trim()
            .to_string(),
        None => String::new(),
    };
    Ok(Some(Connection {
        url: url.trim().trim_end_matches('/').to_string(),
        token,
    }))
}

#[tauri::command]
fn connection_load(app: AppHandle) -> Result<Option<Connection>, String> {
    if let Some(c) = connection_from_env(
        std::env::var("CASTWRIGHT_DESK_URL").ok(),
        std::env::var_os("CASTWRIGHT_DESK_TOKEN_FILE").map(PathBuf::from),
    )? {
        return Ok(Some(c));
    }
    let path = config_file(&app)?;
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let saved: Saved =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let token = match token_entry(&saved.url)?.get_password() {
        Ok(t) => t,
        Err(keyring::Error::NoEntry) => String::new(),
        Err(e) => {
            return Err(format!(
                "couldn't read the engine token from the keychain: {e}"
            ));
        }
    };
    Ok(Some(Connection {
        url: saved.url,
        token,
    }))
}

#[tauri::command]
fn connection_save(app: AppHandle, connection: Connection) -> Result<(), String> {
    let path = config_file(&app)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let entry = token_entry(&connection.url)?;
    if connection.token.is_empty() {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.to_string()),
        }
    } else {
        entry
            .set_password(&connection.token)
            .map_err(|e| format!("couldn't save the engine token to the keychain: {e}"))?;
    }
    let saved = Saved {
        url: connection.url,
    };
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// The most an exported theme can be (`castwright_core::theme::MAX_FILE`).
const MAX_THEME: usize = 64 * 1024;

/// Where an exported theme goes in `dir`: `<id>.cwtheme.toml`, or `<id>-2.cwtheme.toml` and so
/// on when that's taken, so an export never overwrites a file. The name must be a theme's.
fn export_path(dir: &std::path::Path, file_name: &str) -> Result<PathBuf, String> {
    let id = file_name
        .strip_suffix(".cwtheme.toml")
        .filter(|id| {
            (1..=40).contains(&id.len())
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .ok_or_else(|| format!("`{file_name}` isn't a theme file name"))?;
    (1..1000)
        .map(|n| match n {
            1 => dir.join(file_name),
            n => dir.join(format!("{id}-{n}.cwtheme.toml")),
        })
        .find(|p| !p.exists())
        .ok_or_else(|| "too many exports of that theme already".into())
}

/// Saves an exported theme in the Downloads folder and says where.
#[tauri::command]
fn theme_export(app: AppHandle, file_name: String, text: String) -> Result<String, String> {
    if text.len() > MAX_THEME {
        return Err("that theme is too big to export".into());
    }
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir())
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = export_path(&dir, &file_name)?;
    std::fs::write(&path, text).map_err(|e| format!("couldn't save {}: {e}", path.display()))?;
    Ok(path.display().to_string())
}

/// The desk window is a bare window holding the page as one child webview, so URL docks can be
/// more child webviews laid over it (B.2).
fn main_window(app: &AppHandle) -> tauri::Result<()> {
    let win = WindowBuilder::new(app, docks::MAIN)
        .title("Castwright")
        .inner_size(1280.0, 800.0)
        .min_inner_size(800.0, 500.0)
        .build()?;
    let size = win.inner_size()?.to_logical::<f64>(win.scale_factor()?);
    let page = WebviewBuilder::new(PAGE, WebviewUrl::App("index.html".into()))
        // Tauri's own file-drop handling swallows HTML5 drag-and-drop, which dockview uses to
        // move panels with a mouse (dockview #1005).
        .disable_drag_drop_handler()
        .auto_resize();
    win.add_child(page, LogicalPosition::new(0.0, 0.0), size)?;
    Ok(())
}

/// The desk page's webview; the capability file grants the shell's commands to it alone, not
/// to the web pages in URL docks.
const PAGE: &str = "page";

/// WebKitGTK's GPU compositing costs the desk 250–345 MiB of VRAM on the G11 and buys
/// nothing it draws (R9); without it the desk takes about 12 MiB. `CASTWRIGHT_DESK_GPU=1`
/// turns it back on.
#[cfg(target_os = "linux")]
fn webkit_compositing_default() {
    let wants_gpu = std::env::var_os("CASTWRIGHT_DESK_GPU").is_some_and(|v| v == "1");
    if !wants_gpu && std::env::var_os("WEBKIT_DISABLE_COMPOSITING_MODE").is_none() {
        // Safety: set before Tauri, GTK or any other thread starts.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1")
        };
    }
}

pub fn run() {
    #[cfg(target_os = "linux")]
    webkit_compositing_default();
    tauri::Builder::default()
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .manage(docks::Docks::default())
        .invoke_handler(tauri::generate_handler![
            connection_load,
            connection_save,
            docks::dock_open,
            docks::dock_place,
            docks::dock_popout,
            docks::dock_redock,
            docks::dock_popped,
            docks::dock_keep,
            theme_export,
        ])
        .setup(|app| {
            main_window(app.handle())?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("the desk couldn't start");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_names_an_engine_and_a_token_file() {
        let dir = std::env::temp_dir().join(format!("cw-desk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "s3cret\n").unwrap();
        let c = connection_from_env(Some("http://bench:4466/".into()), Some(file.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            Connection {
                url: "http://bench:4466".into(),
                token: "s3cret".into()
            }
        );
        assert_eq!(connection_from_env(None, Some(file)).unwrap(), None);
        assert_eq!(connection_from_env(Some(" ".into()), None).unwrap(), None);
        assert!(
            connection_from_env(Some("http://bench:4466".into()), Some(dir.join("missing")))
                .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exports_never_overwrite_and_take_only_theme_names() {
        let dir = std::env::temp_dir().join(format!("cw-desk-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = export_path(&dir, "midnight.cwtheme.toml").unwrap();
        assert_eq!(first, dir.join("midnight.cwtheme.toml"));
        std::fs::write(&first, "x").unwrap();
        assert_eq!(
            export_path(&dir, "midnight.cwtheme.toml").unwrap(),
            dir.join("midnight-2.cwtheme.toml")
        );
        for bad in [
            "../x.cwtheme.toml",
            "x.toml",
            "Mid.cwtheme.toml",
            ".cwtheme.toml",
            "a/b.cwtheme.toml",
        ] {
            assert!(export_path(&dir, bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
