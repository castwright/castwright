// SPDX-License-Identifier: MIT OR Apache-2.0
//! A plugin's `castwright-plugin.toml` (spec §2), as far as the suite needs it.

use std::path::{Path, PathBuf};

use serde_json::Value;

pub const FILE: &str = "castwright-plugin.toml";

#[derive(Debug, Clone)]
pub struct Run {
    pub command: String,
    pub args: Vec<String>,
    pub health: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Action {
    pub id: String,
    /// The params schema, resolved against the plugin's folder.
    pub params: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub dir: PathBuf,
    /// The manifest as JSON, for the schema check.
    pub json: Value,
    pub id: String,
    pub version: String,
    pub permissions: Vec<String>,
    pub run: Option<Run>,
    pub sources: Vec<String>,
    pub docks: Vec<String>,
    pub actions: Vec<Action>,
}

/// Reads and parses the manifest. Shape problems are left to the schema check; this only
/// fails when there's nothing to check.
pub fn load(dir: &Path) -> Result<Manifest, String> {
    let path = dir.join(FILE);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let table: toml::Table = toml::from_str(&text).map_err(|e| format!("{FILE}: {e}"))?;
    let json = serde_json::to_value(&table).map_err(|e| format!("{FILE}: {e}"))?;

    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    };
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["id"].as_str().map(str::to_owned))
            .collect()
    };

    let run = json.get("run").map(|r| Run {
        command: s(&r["command"]),
        args: strings(&r["args"]),
        health: r["health"].as_str().map(str::to_owned),
    });
    let actions = json["provides"]["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some(Action {
                id: a["id"].as_str()?.to_owned(),
                params: a["params"].as_str().map(|p| dir.join(p)),
            })
        })
        .collect();

    Ok(Manifest {
        dir: dir.to_path_buf(),
        id: s(&json["id"]),
        version: s(&json["version"]),
        permissions: strings(&json["permissions"]),
        run,
        sources: ids(&json["provides"]["sources"]),
        docks: ids(&json["provides"]["docks"]),
        actions,
        json,
    })
}

impl Manifest {
    pub fn action(&self, id: &str) -> Option<&Action> {
        self.actions.iter().find(|a| a.id == id)
    }

    /// `[run].command` as the engine finds it (spec §2): an absolute path, a path relative to
    /// the folder, or a bare name looked up in the folder and then on `PATH`.
    pub fn resolve_command(&self, command: &str) -> PathBuf {
        let p = Path::new(command);
        if p.is_absolute() {
            return p.to_path_buf();
        }
        if command.contains('/') || command.contains('\\') {
            return self.dir.join(p);
        }
        let local = self.dir.join(command);
        if local.is_file() {
            return local;
        }
        if cfg!(windows) {
            let exe = self.dir.join(format!("{command}.exe"));
            if exe.is_file() {
                return exe;
            }
        }
        // Left to the OS's own PATH lookup.
        p.to_path_buf()
    }
}
