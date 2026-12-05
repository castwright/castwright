// SPDX-License-Identifier: AGPL-3.0-or-later
//! URL docks (§2.14, B.2): a chat, an alerts page or the benchhud controls, each in a native
//! child webview the page lays over its dockview panel. An iframe would reload whenever it moved
//! to another document; a child webview is moved between windows with `reparent` instead, so
//! popping a dock out and docking it back keeps the page running (R9).
//!
//! The page owns the layout: it opens a dock when its panel is made, tells the shell where the
//! panel is as it moves, and names the docks that still exist after a layout change. The shell
//! owns the webviews and the pop-out windows, and tells the page when a dock goes in or out.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Url, Webview, WebviewBuilder,
    WebviewUrl, WindowEvent, window::WindowBuilder,
};

/// The desk's own window; docked docks are children of it.
pub const MAIN: &str = "main";
/// Sent to the page when a dock pops out or comes back.
const EVENT: &str = "dock-state";

/// The URL each open dock was asked for, by dock id. A page that redirects changes the
/// webview's URL, so this, not the webview, says whether a new URL means a reload.
#[derive(Default)]
pub struct Docks(Mutex<HashMap<String, String>>);

#[derive(Clone, Serialize)]
struct DockState<'a> {
    id: &'a str,
    popped: bool,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A dock's URL: http or https only. A bare host gets `https://`.
pub fn dock_url(input: &str) -> Result<Url, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("a dock needs a URL".into());
    }
    let url = match Url::parse(s) {
        Ok(u) => u,
        Err(e) if s.contains("://") => return Err(format!("{s}: {e}")),
        Err(_) => Url::parse(&format!("https://{s}")).map_err(|e| format!("{s}: {e}"))?,
    };
    match url.scheme() {
        "http" | "https" if url.host().is_some() => Ok(url),
        "http" | "https" => Err(format!("{s}: no host")),
        other => Err(format!("{s}: a dock shows web pages, not {other}: links")),
    }
}

/// The page's dock ids become webview and window labels, which allow only a few characters.
pub fn check_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!("{id:?} isn't a dock id"))
    }
}

fn webview_label(id: &str) -> String {
    format!("dock-{id}")
}

fn window_label(id: &str) -> String {
    format!("dockwin-{id}")
}

fn webview(app: &AppHandle, id: &str) -> Result<Webview, String> {
    check_id(id)?;
    app.get_webview(&webview_label(id))
        .ok_or_else(|| format!("no dock {id}"))
}

fn popped(wv: &Webview) -> bool {
    wv.window().label() != MAIN
}

/// Opens the dock, hidden until the page places it. An open dock keeps running: a new URL
/// sends it there, the same one leaves it alone.
#[tauri::command]
pub fn dock_open(app: AppHandle, id: String, url: String) -> Result<(), String> {
    check_id(&id)?;
    let url = dock_url(&url)?;
    let docks = app.state::<Docks>();
    let mut asked = docks.0.lock().map_err(err)?;
    if let Some(wv) = app.get_webview(&webview_label(&id)) {
        if asked.get(&id) != Some(&url.to_string()) {
            wv.navigate(url.clone()).map_err(err)?;
            asked.insert(id, url.to_string());
        }
        return Ok(());
    }
    let main = app.get_window(MAIN).ok_or("no desk window")?;
    let builder = WebviewBuilder::new(webview_label(&id), WebviewUrl::External(url.clone()));
    let wv = main
        .add_child(
            builder,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(1.0, 1.0),
        )
        .map_err(err)?;
    wv.hide().map_err(err)?;
    asked.insert(id, url.to_string());
    Ok(())
}

/// Puts a docked dock over its panel, or hides it. A popped-out dock ignores this.
#[tauri::command]
pub fn dock_place(
    app: AppHandle,
    id: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    show: bool,
) -> Result<(), String> {
    let wv = webview(&app, &id)?;
    if popped(&wv) {
        return Ok(());
    }
    if !show || w < 1.0 || h < 1.0 {
        return wv.hide().map_err(err);
    }
    wv.set_position(LogicalPosition::new(x, y)).map_err(err)?;
    wv.set_size(LogicalSize::new(w, h)).map_err(err)?;
    wv.show().map_err(err)
}

/// Moves the dock into a window of its own, the size it was in the desk. Closing that window
/// docks it back.
#[tauri::command]
pub fn dock_popout(app: AppHandle, id: String, title: String) -> Result<(), String> {
    let wv = webview(&app, &id)?;
    if popped(&wv) {
        if let Some(w) = app.get_window(&window_label(&id)) {
            w.set_focus().map_err(err)?;
        }
        return Ok(());
    }
    let main = app.get_window(MAIN).ok_or("no desk window")?;
    let scale = main.scale_factor().map_err(err)?;
    let size = wv.size().map_err(err)?.to_logical::<f64>(scale);
    let (w, h) = (size.width.max(320.0), size.height.max(240.0));
    let win = WindowBuilder::new(&app, window_label(&id))
        .title(if title.trim().is_empty() {
            "Castwright dock"
        } else {
            title.trim()
        })
        .inner_size(w, h)
        .build()
        .map_err(err)?;
    wv.reparent(&win).map_err(err)?;
    wv.set_position(LogicalPosition::new(0.0, 0.0))
        .map_err(err)?;
    wv.set_size(LogicalSize::new(w, h)).map_err(err)?;
    wv.set_auto_resize(true).map_err(err)?;
    wv.show().map_err(err)?;
    let handle = app.clone();
    let dock = id.clone();
    win.on_window_event(move |e| {
        if let WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
            if let Err(e) = redock(&handle, &dock) {
                eprintln!("castwright-desk: couldn't dock {dock} back: {e}");
            }
        }
    });
    app.emit(
        EVENT,
        DockState {
            id: &id,
            popped: true,
        },
    )
    .map_err(err)
}

/// Brings a popped-out dock back into the desk and closes its window. It stays hidden until
/// the page places it again.
#[tauri::command]
pub fn dock_redock(app: AppHandle, id: String) -> Result<(), String> {
    redock(&app, &id)
}

fn redock(app: &AppHandle, id: &str) -> Result<(), String> {
    let wv = webview(app, id)?;
    if popped(&wv) {
        let main = app.get_window(MAIN).ok_or("no desk window")?;
        wv.set_auto_resize(false).map_err(err)?;
        wv.hide().map_err(err)?;
        wv.reparent(&main).map_err(err)?;
    }
    if let Some(w) = app.get_window(&window_label(id)) {
        w.destroy().map_err(err)?;
    }
    app.emit(EVENT, DockState { id, popped: false })
        .map_err(err)
}

/// Whether the dock is in a window of its own.
#[tauri::command]
pub fn dock_popped(app: AppHandle, id: String) -> Result<bool, String> {
    Ok(popped(&webview(&app, &id)?))
}

fn close(app: &AppHandle, id: &str) -> Result<(), String> {
    if let Some(wv) = app.get_webview(&webview_label(id)) {
        wv.close().map_err(err)?;
    }
    if let Some(w) = app.get_window(&window_label(id)) {
        w.destroy().map_err(err)?;
    }
    app.state::<Docks>().0.lock().map_err(err)?.remove(id);
    Ok(())
}

/// Closes every dock not in `keep`: the ones the layout no longer has, after a dock is removed,
/// another desk changes the layout or the profile switches.
#[tauri::command]
pub fn dock_keep(app: AppHandle, keep: Vec<String>) -> Result<(), String> {
    let open: Vec<String> = app
        .state::<Docks>()
        .0
        .lock()
        .map_err(err)?
        .keys()
        .cloned()
        .collect();
    for id in gone(&open, &keep) {
        close(&app, &id)?;
    }
    Ok(())
}

/// The ids in `open` that aren't in `keep`.
pub fn gone(open: &[String], keep: &[String]) -> Vec<String> {
    let mut v: Vec<String> = open.iter().filter(|o| !keep.contains(o)).cloned().collect();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_urls_are_web_pages() {
        assert_eq!(
            dock_url("https://chat.example/room?x=1").unwrap().as_str(),
            "https://chat.example/room?x=1"
        );
        assert_eq!(
            dock_url(" http://127.0.0.1:8090 ").unwrap().as_str(),
            "http://127.0.0.1:8090/"
        );
        assert_eq!(
            dock_url("streamelements.com/overlay").unwrap().as_str(),
            "https://streamelements.com/overlay"
        );
        for bad in [
            "",
            "  ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tauri://localhost",
            "https://",
        ] {
            assert!(dock_url(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn dock_ids_make_labels() {
        assert!(check_id("url-k3x9a2").is_ok());
        assert!(check_id("chat_2").is_ok());
        for bad in ["", "a b", "../x", "dock:1", &"x".repeat(65)] {
            assert!(check_id(bad).is_err(), "{bad} should be refused");
        }
        assert_eq!(webview_label("url-1"), "dock-url-1");
        assert_eq!(window_label("url-1"), "dockwin-url-1");
    }

    #[test]
    fn docks_the_layout_lost_are_closed() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(gone(&s(&["b", "a", "c"]), &s(&["a"])), s(&["b", "c"]));
        assert!(gone(&s(&["a"]), &s(&["a", "z"])).is_empty());
        assert!(gone(&[], &s(&["a"])).is_empty());
    }
}
