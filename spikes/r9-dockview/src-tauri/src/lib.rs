//! R9 spike shell. Windows are built in Rust (not tauri.conf.json) so each one answers the page's
//! `window.open` with a related, scriptable webview — what dockview's pop-out needs. Pattern from
//! dockview's MIT-licensed `dockview-tauri-demo`.
//!
//! `CW_CHILD=1` runs the B.2 variant: the chat panel is a native child webview placed over an
//! empty slot in the page, and pop-out/re-dock reparent that webview instead of moving an iframe.
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::{
    webview::{NewWindowFeatures, NewWindowResponse},
    window::WindowBuilder,
    AppHandle, LogicalPosition, LogicalSize, Manager, Url, WebviewBuilder, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

static POPOUTS: AtomicUsize = AtomicUsize::new(0);

#[tauri::command]
fn report(msg: String) { println!("[selftest] {msg}"); }

#[tauri::command]
fn windows(app: AppHandle) -> Vec<String> {
    let mut v: Vec<String> = app.windows().keys().cloned().collect();
    v.sort();
    v
}

#[tauri::command]
fn finish(app: AppHandle) { app.exit(0); }

fn err(e: impl std::fmt::Display) -> String { e.to_string() }

/// Put the chat webview over the page's slot. Ignored while the chat is popped out.
#[tauri::command]
fn chat_place(app: AppHandle, x: f64, y: f64, w: f64, h: f64, show: bool) -> Result<String, String> {
    let wv = app.get_webview("chat").ok_or("no chat webview")?;
    if wv.window().label() != "main" { return Ok("popped".into()); }
    if !show || w < 1.0 || h < 1.0 { wv.hide().map_err(err)?; return Ok("hidden".into()); }
    wv.set_position(LogicalPosition::new(x, y)).map_err(err)?;
    wv.set_size(LogicalSize::new(w, h)).map_err(err)?;
    wv.show().map_err(err)?;
    Ok("placed".into())
}

#[tauri::command]
fn chat_popout(app: AppHandle) -> Result<(), String> {
    let wv = app.get_webview("chat").ok_or("no chat webview")?;
    if app.get_window("chatwin").is_some() { return Ok(()); }
    let win = WindowBuilder::new(&app, "chatwin").title("Chat (child webview, popped out)")
        .inner_size(480.0, 640.0).build().map_err(err)?;
    wv.reparent(&win).map_err(err)?;
    wv.set_position(LogicalPosition::new(0.0, 0.0)).map_err(err)?;
    wv.set_size(LogicalSize::new(480.0, 640.0)).map_err(err)?;
    wv.set_auto_resize(true).map_err(err)?;
    wv.show().map_err(err)?;
    let handle = app.clone();
    win.on_window_event(move |e| {
        if let WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
            if let Err(e) = chat_dock(&handle) { eprintln!("dock failed: {e}"); }
        }
    });
    println!("[child] popped out");
    Ok(())
}

fn chat_dock(app: &AppHandle) -> Result<(), String> {
    let wv = app.get_webview("chat").ok_or("no chat webview")?;
    let main = app.get_window("main").ok_or("no main window")?;
    wv.set_auto_resize(false).map_err(err)?;
    wv.reparent(&main).map_err(err)?;
    if let Some(w) = app.get_window("chatwin") { w.destroy().map_err(err)?; }
    println!("[child] docked; windows now {:?}", windows(app.clone()));
    Ok(()) // the page's next chat_place puts it back over the slot
}

fn open_related(app: &AppHandle, url: Url, features: NewWindowFeatures) -> NewWindowResponse<tauri::Wry> {
    let label = format!("popout-{}", POPOUTS.fetch_add(1, Ordering::Relaxed));
    match WebviewWindowBuilder::new(app, label, WebviewUrl::External("about:blank".parse().unwrap()))
        .window_features(features)
        .title(url.as_str())
        .disable_drag_drop_handler()
        .build()
    {
        Ok(window) => NewWindowResponse::Create { window },
        Err(e) => { eprintln!("popout refused: {e}"); NewWindowResponse::Deny }
    }
}

fn main_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let page = if std::env::var("CW_SELFTEST").is_ok() { "index.html?selftest=1" } else { "index.html" };
    let handle = app.clone();
    WebviewWindowBuilder::new(app, "main", WebviewUrl::App(page.into()))
        .title("Castwright R9 spike")
        .inner_size(1200.0, 800.0)
        .disable_drag_drop_handler() // without it Tauri eats HTML5 drag-and-drop (dockview #1005)
        .on_new_window(move |url, features| open_related(&handle, url, features))
        .build()
}

/// The B.2 variant: a bare window holding the page as one child webview and the chat as another.
fn child_window(app: &AppHandle) -> tauri::Result<()> {
    let win = WindowBuilder::new(app, "main").title("Castwright R9 spike (child webviews)")
        .inner_size(1200.0, 800.0).build()?;
    let size = win.inner_size()?.to_logical::<f64>(win.scale_factor()?);
    let handle = app.clone();
    let page = WebviewBuilder::new("page", WebviewUrl::App("index.html?child=1".into()))
        .disable_drag_drop_handler()
        .on_new_window(move |url, features| open_related(&handle, url, features))
        .auto_resize();
    win.add_child(page, LogicalPosition::new(0.0, 0.0), size)?;
    let chat = WebviewBuilder::new("chat", WebviewUrl::App("child.html".into()));
    let chat = win.add_child(chat, LogicalPosition::new(0.0, 0.0), LogicalSize::new(1.0, 1.0))?;
    chat.hide()?;
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![report, windows, finish, chat_place, chat_popout])
        .setup(|app| {
            if std::env::var("CW_CHILD").is_ok() { child_window(app.handle())?; } else { main_window(app.handle())?; }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("tauri app");
}
