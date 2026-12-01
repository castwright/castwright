//! R9 spike shell. Windows are built in Rust (not tauri.conf.json) so each one answers the page's
//! `window.open` with a related, scriptable webview — what dockview's pop-out needs. Pattern from
//! dockview's MIT-licensed `dockview-tauri-demo`.
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::{
    webview::{NewWindowFeatures, NewWindowResponse},
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

static POPOUTS: AtomicUsize = AtomicUsize::new(0);

#[tauri::command]
fn report(msg: String) { println!("[selftest] {msg}"); }

#[tauri::command]
fn windows(app: AppHandle) -> Vec<String> {
    let mut v: Vec<String> = app.webview_windows().keys().cloned().collect();
    v.sort();
    v
}

#[tauri::command]
fn finish(app: AppHandle) { app.exit(0); }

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

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![report, windows, finish])
        .setup(|app| { main_window(app.handle())?; Ok(()) })
        .run(tauri::generate_context!())
        .expect("tauri app");
}
