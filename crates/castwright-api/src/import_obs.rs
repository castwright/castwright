// SPDX-License-Identifier: AGPL-3.0-or-later
//! OBS scene collection import over the API (#282): what `castwright-engine import-obs` does
//! from the command line, applied to the running engine through the live scene model.
//!
//! ```text
//! import.obs.collections            GET /import/obs/collections
//! ← {"dirs": ["/home/a/.config/obs-studio/basic/scenes"],
//!    "collections": [{"name": "BENCH", "path": "/home/a/…/BENCH.json", "scenes": 10,
//!                     "modified_ms": 1765051200000}]}
//!
//! import.obs.preview {collection: {…OBS JSON…}} or {path: "/…/BENCH.json"}, plugin_urls?: bool
//!                                    POST /import/obs/preview
//! ← {"name": "BENCH", "canvas": {"width": 1920, "height": 1080, "fps": 60},
//!    "resolution": [1920, 1080], "program_scene": "scope-camera",
//!    "scenes": [{"id": "scope-camera", "name": "Scope Camera", "items": 4}, …],
//!    "sources": [{"id": "pixy", "name": "PIXY", "kind": "v4l2"}, …],
//!    "notes": ["…"],
//!    "replace": PLAN, "merge": PLAN}
//!
//! import.obs.apply {collection | path, mode: "replace" | "merge", plugin_urls?: bool}
//!                                    POST /import/obs/apply
//! ← {"name", "mode", "unchanged", "scenes", "sources", "renamed", "problems": [], "notes",
//!    "change": {seq, op, kind, save_error?} | null, "state": {seq, can_undo, can_redo}}
//!
//! PLAN = {"mode": "replace", "unchanged": false,
//!         "scenes":  {"add": [ids], "replace": [ids], "same": [ids], "remove": [ids],
//!                     "keep": [{"id", "why"}]},
//!         "sources": {same shape},
//!         "renamed": [{"kind": "scene" | "source", "from", "to", "name"}],
//!         "problems": ["why it wouldn't apply", …]}
//!
//! event import.obs.applied: {"name", "mode", "seq", "scenes", "sources", "renamed"}
//! ```
//!
//! Applying is one edit ([`castwright_core::import_plan`]): it goes out as `scene.edited` like
//! any other, saves once, and `edit.undo` takes it back. Only scenes and sources change; the
//! canvas, encoders, outputs, profiles and keyring entries are never touched. Applying the same
//! collection again changes nothing (`unchanged: true`, `change: null`, no events).
//!
//! The full token only: the overlay token gets a 403 on all of it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use castwright_core::Config;
use castwright_core::import_obs::{self, FileProbe, Probe};
use castwright_core::import_plan::{self, Mode, Plan};
use castwright_core::model::Id;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Edit, Reply};

/// Sizes the collection leaves out. The engine passes one that asks the devices.
pub type ObsProbe = Arc<dyn Probe + Send + Sync>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImportParams {
    /// The collection's JSON, uploaded.
    #[serde(default)]
    collection: Option<Value>,
    /// Or a collection file on the engine's machine.
    #[serde(default)]
    path: Option<String>,
    /// Apply only.
    #[serde(default)]
    mode: Option<Mode>,
    /// Point browser sources at installed plugins' ports (duplexchat's
    /// `http://127.0.0.1:3131/…`) as `plugin://` URLs instead (#239). Off by default.
    #[serde(default)]
    plugin_urls: bool,
}

/// OBS's scene collection folders on this machine, the usual install first.
pub fn default_obs_dirs() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut dirs = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = env("HOME") {
            dirs.push(home.join("Library/Application Support/obs-studio/basic/scenes"));
        }
    } else if cfg!(windows) {
        if let Some(appdata) = env("APPDATA") {
            dirs.push(appdata.join("obs-studio").join("basic").join("scenes"));
        }
    } else {
        let home = env("HOME");
        if let Some(config) =
            env("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")))
        {
            dirs.push(config.join("obs-studio/basic/scenes"));
        }
        if let Some(home) = home {
            // The Flatpak build keeps its own.
            dirs.push(home.join(".var/app/com.obsproject.Studio/config/obs-studio/basic/scenes"));
        }
    }
    dirs
}

/// The collections in `dirs`: `*.json`, newest first.
fn list_collections(dirs: &[PathBuf]) -> Value {
    let mut found: Vec<(u64, Value)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            if path.extension().and_then(|e| e.to_str()) != Some("json") || !path.is_file() {
                continue;
            }
            let modified_ms = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            let json: Option<Value> = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
            // OBS keeps other JSON beside the collections now and then; skip what isn't one.
            let Some(json) = json.filter(is_collection) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            found.push((
                modified_ms,
                json!({
                    "name": json["name"].as_str().unwrap_or(stem),
                    "path": path.display().to_string(),
                    "scenes": scene_count(&json),
                    "modified_ms": modified_ms,
                }),
            ));
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    json!({
        "dirs": dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
        "collections": found.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    })
}

fn is_collection(v: &Value) -> bool {
    v["sources"].is_array()
}

fn scene_count(v: &Value) -> usize {
    v["sources"]
        .as_array()
        .map_or(0, |s| s.iter().filter(|s| s["id"] == "scene").count())
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

/// The collection the params name, and its name.
fn read_collection(p: &ImportParams) -> Result<Value, ApiError> {
    let json = match (&p.collection, &p.path) {
        (Some(c), None) => c.clone(),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(Path::new(path)).map_err(|e| {
                let code = if e.kind() == std::io::ErrorKind::NotFound {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                };
                ApiError::new(code, format!("can't read `{path}`: {e}"))
            })?;
            serde_json::from_str(&text).map_err(|e| bad(format!("`{path}` isn't JSON: {e}")))?
        }
        _ => return Err(bad("give exactly one of `collection` or `path`")),
    };
    if !is_collection(&json) {
        return Err(bad(
            "that isn't an OBS scene collection (it has no `sources` list)",
        ));
    }
    Ok(json)
}

/// The import on `current`'s canvas, with a note when OBS drew on another size.
fn import(json: &Value, current: &Config, probe: &dyn Probe) -> (Config, Vec<String>) {
    let out = import_obs::import(json, current.canvas.clone(), probe);
    let mut notes = out.notes;
    if let (Some(w), Some(h)) = (
        json["resolution"]["x"].as_u64(),
        json["resolution"]["y"].as_u64(),
    ) && (w, h)
        != (
            u64::from(current.canvas.width),
            u64::from(current.canvas.height),
        )
    {
        notes.push(format!(
            "OBS's canvas was {w}×{h} and this engine's is {}×{}: items keep OBS's pixel positions, so check the layout",
            current.canvas.width, current.canvas.height
        ));
    }
    (out.config, notes)
}

/// A plan as the API shows it, with why it wouldn't apply, if it wouldn't.
fn plan_json(plan: &Plan, current: &Config) -> Value {
    let mut v = json!(plan);
    let problems: Vec<String> = match &plan.op {
        Some(op) => match op.clone().apply(&mut current.clone()) {
            Ok(_) => vec![],
            Err(castwright_core::edit::EditError::Invalid(ps)) => {
                ps.iter().map(|p| p.to_string()).collect()
            }
            Err(e) => vec![e.to_string()],
        },
        None => vec![],
    };
    v["problems"] = json!(problems);
    v
}

impl AppState {
    /// Installed plugins' origins to map to `plugin://` URLs: their defaults, and where
    /// each running one serves now.
    fn plugin_origins(&self) -> Vec<(String, String)> {
        let Some(plugins) = &self.plugins else {
            return Vec::new();
        };
        let installed: Vec<(String, Option<String>)> = {
            let r = plugins.lock().unwrap_or_else(|e| e.into_inner());
            r.plugins()
                .iter()
                .filter(|p| p.manifest.is_some())
                .map(|p| {
                    let base = self.links.connected(&p.id).and_then(|c| c.base_url);
                    (p.id.clone(), base)
                })
                .collect()
        };
        import_obs::plugin_origins(installed.iter().map(|(id, b)| (id.as_str(), b.as_deref())))
    }

    fn obs_probe(&self) -> ObsProbe {
        self.obs_probe
            .clone()
            .unwrap_or_else(|| Arc::new(FileProbe))
    }

    fn on_program(&self) -> Option<Id> {
        self.program.as_ref().map(|p| Id::new(p.current()))
    }

    /// `import.obs.collections` / `GET /import/obs/collections`.
    pub(crate) async fn import_obs_collections(&self) -> Reply {
        let dirs = self.obs_dirs.clone();
        tokio::task::spawn_blocking(move || list_collections(&dirs))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    }

    /// The collection, imported onto the running config. Reading and probing block.
    async fn import_collection(
        &self,
        p: ImportParams,
    ) -> Result<(Value, Config, Config, Vec<String>), ApiError> {
        let current = self.editor()?.config();
        let probe = self.obs_probe();
        let origins = if p.plugin_urls {
            self.plugin_origins()
        } else {
            Vec::new()
        };
        tokio::task::spawn_blocking(move || {
            let json = read_collection(&p)?;
            let (mut imported, mut notes) = import(&json, &current, probe.as_ref());
            notes.extend(import_obs::map_plugin_urls(&mut imported, &origins));
            Ok((json, current, imported, notes))
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    }

    /// `import.obs.preview` / `POST /import/obs/preview`.
    pub(crate) async fn import_obs_preview(&self, p: ImportParams) -> Reply {
        if p.mode.is_some() {
            return Err(bad("preview shows both modes: leave out `mode`"));
        }
        let (json, current, imported, notes) = self.import_collection(p).await?;
        let on_program = self.on_program();
        let plans = [Mode::Replace, Mode::Merge].map(|m| {
            let plan = import_plan::plan(&current, &imported, m, on_program.as_ref());
            plan_json(&plan, &current)
        });
        let [replace, merge] = plans;
        Ok(json!({
            "name": json["name"].as_str().unwrap_or("OBS"),
            "canvas": current.canvas,
            "resolution": match (json["resolution"]["x"].as_u64(), json["resolution"]["y"].as_u64()) {
                (Some(w), Some(h)) => json!([w, h]),
                _ => Value::Null,
            },
            "program_scene": imported.program_scene,
            "scenes": imported.scenes.iter().map(|s| json!({
                "id": s.id, "name": s.name, "items": s.items.len(),
            })).collect::<Vec<_>>(),
            "sources": imported.sources.iter().map(|s| json!({
                "id": s.id, "name": s.name,
                "kind": serde_json::to_value(&s.kind).ok().and_then(|k| k["kind"].as_str().map(String::from)),
            })).collect::<Vec<_>>(),
            "notes": notes,
            "replace": replace,
            "merge": merge,
        }))
    }

    /// `import.obs.apply` / `POST /import/obs/apply`.
    pub(crate) async fn import_obs_apply(&self, p: ImportParams) -> Reply {
        let mode = p
            .mode
            .ok_or_else(|| bad("say `mode`: \"replace\" or \"merge\""))?;
        let (json, current, imported, notes) = self.import_collection(p).await?;
        let plan = import_plan::plan(&current, &imported, mode, self.on_program().as_ref());
        let name = json["name"].as_str().unwrap_or("OBS").to_string();
        let mut out = plan_json(&plan, &current);
        if let Some(problems) = out["problems"].as_array()
            && !problems.is_empty()
        {
            let list: Vec<_> = problems.iter().filter_map(Value::as_str).collect();
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("the import wouldn't apply: {}", list.join("; ")),
            ));
        }
        out["name"] = json!(name);
        out["notes"] = json!(notes);
        let Some(op) = plan.op else {
            out["change"] = Value::Null;
            out["state"] = json!(self.editor()?.state());
            return Ok(out);
        };
        let done = self.edit(Edit::Apply(Box::new(op))).await?;
        out["change"] = done["change"].clone();
        out["state"] = done["state"].clone();
        self.emit(
            "import.obs.applied",
            json!({
                "name": name,
                "mode": mode,
                "seq": done["change"]["seq"],
                "scenes": out["scenes"],
                "sources": out["sources"],
                "renamed": out["renamed"],
            }),
        );
        Ok(out)
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{DefaultBodyLimit, State};
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/import/obs/collections",
            get(|State(s): State<AppState>| async move { s.import_obs_collections().await.map(Json) }),
        )
        .route(
            "/import/obs/preview",
            post(
                |State(s): State<AppState>, Json(p): Json<ImportParams>| async move {
                    s.import_obs_preview(p).await.map(Json)
                },
            ),
        )
        .route(
            "/import/obs/apply",
            post(
                |State(s): State<AppState>, Json(p): Json<ImportParams>| async move {
                    s.import_obs_apply(p).await.map(Json)
                },
            ),
        )
        // Collections run to a few MB with big filter chains; the default 2 MB is too tight.
        .layer(DefaultBodyLimit::max(64 << 20))
}
