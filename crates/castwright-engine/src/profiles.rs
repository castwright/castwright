// SPDX-License-Identifier: AGPL-3.0-or-later
//! Rig profiles on the running engine: when a switch is allowed, which sources a change of
//! running config starts and stops, and the per-profile dock layouts the desk keeps.
//!
//! The switch itself is the `switch-profile` edit ([`castwright_core::profiles`]); the engine
//! runs [`Config::running`], so a switch is just another change of running config, and the
//! same plan that starts and stops sources for an edit swaps one profile's devices for
//! another's.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use castwright_core::Config;
use castwright_core::model::Id;

/// What's going out right now, for [`check_switch`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OnAir {
    pub live: bool,
    pub recording: bool,
}

/// The profile a running config is for, if any.
fn profile_of(running: &Config) -> Option<&Id> {
    running.active_profile.as_ref()
}

/// Whether the engine may go from running `old` to running `next`. Profiles only change off
/// air: a switch swaps destinations and keys, and a stream must never jump rigs mid-show.
pub fn check_switch(old: &Config, next: &Config, on_air: OnAir) -> Result<(), String> {
    if profile_of(old) == profile_of(next) {
        return Ok(());
    }
    let to = next
        .active()
        .map(|p| p.name.as_str())
        .unwrap_or("another profile");
    if on_air.live {
        return Err(format!(
            "Can't switch to {to} while on air. Go off air first, then switch."
        ));
    }
    if on_air.recording {
        return Err(format!(
            "Can't switch to {to} while recording. Stop the recording first, then switch."
        ));
    }
    Ok(())
}

/// Which sources to start, restart and stop to go from running `old` to running `next`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePlan {
    /// New in `next`.
    pub start: Vec<Id>,
    /// In both, with different settings.
    pub restart: Vec<Id>,
    /// In both, with only camera controls changed: applied to the running camera, no
    /// restart (castwright/castwright#439).
    pub retune: Vec<Id>,
    /// Gone from `next`: another profile's, or removed.
    pub stop: Vec<Id>,
}

pub fn source_plan(old: &Config, next: &Config) -> SourcePlan {
    let mut plan = SourcePlan::default();
    for s in &next.sources {
        match old.source(&s.id) {
            None => plan.start.push(s.id.clone()),
            Some(before) if before.controls_only_change(s) => plan.retune.push(s.id.clone()),
            Some(before) if before != s => plan.restart.push(s.id.clone()),
            Some(_) => {}
        }
    }
    plan.stop = old
        .sources
        .iter()
        .filter(|s| next.source(&s.id).is_none())
        .map(|s| s.id.clone())
        .collect();
    plan
}

/// The largest dock layout kept, as JSON.
pub const MAX_LAYOUT_BYTES: usize = 256 * 1024;

/// The profile name layouts are kept under when the config has no profiles.
pub const DEFAULT_PROFILE: &str = "default";

/// Per-profile dock layouts: opaque JSON the desk writes and reads back. Kept as
/// `<dir>/<profile>.json`, written atomically, or only in memory with no folder.
#[derive(Debug, Default)]
pub struct LayoutStore {
    dir: Option<PathBuf>,
    memory: Mutex<BTreeMap<String, serde_json::Value>>,
}

impl LayoutStore {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            memory: Mutex::default(),
        }
    }

    /// `$CASTWRIGHT_LAYOUTS_DIR`, else `layouts` next to the API token's default place
    /// (`$XDG_STATE_HOME/castwright/layouts`).
    pub fn default_dir() -> Option<PathBuf> {
        std::env::var_os("CASTWRIGHT_LAYOUTS_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                crate::api_token::default_path().and_then(|p| p.parent().map(|d| d.join("layouts")))
            })
    }

    fn file(&self, profile: &str) -> Result<Option<PathBuf>, String> {
        let safe = !profile.is_empty()
            && profile.len() <= 64
            && profile
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !safe {
            return Err(format!(
                "profile id `{profile}` can't name a layout file: use letters, digits, - and _"
            ));
        }
        Ok(self.dir.as_ref().map(|d| d.join(format!("{profile}.json"))))
    }

    /// The layout saved for `profile`, if there is one.
    pub fn get(&self, profile: &str) -> Result<Option<serde_json::Value>, String> {
        if let Some(v) = self.memory.lock().unwrap().get(profile) {
            return Ok(Some(v.clone()));
        }
        let Some(path) = self.file(profile)? else {
            return Ok(None);
        };
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("the saved layout for `{profile}` isn't JSON: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("couldn't read {}: {e}", path.display())),
        }
    }

    /// Keep `layout` for `profile`. `null` deletes it.
    pub fn put(&self, profile: &str, layout: serde_json::Value) -> Result<(), String> {
        let path = self.file(profile)?;
        let text = serde_json::to_vec(&layout).map_err(|e| e.to_string())?;
        if text.len() > MAX_LAYOUT_BYTES {
            return Err(format!(
                "that layout is {} KiB; the most kept is {} KiB",
                text.len() / 1024,
                MAX_LAYOUT_BYTES / 1024
            ));
        }
        if let Some(path) = path {
            if layout.is_null() {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("couldn't delete {}: {e}", path.display())),
                }
            } else {
                write_atomic(&path, &text)
                    .map_err(|e| format!("couldn't save {}: {e}", path.display()))?;
            }
        }
        let mut memory = self.memory.lock().unwrap();
        if layout.is_null() {
            memory.remove(profile);
        } else {
            memory.insert(profile.to_string(), layout);
        }
        Ok(())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::edit::{Document, Op};

    const PROFILES: &str = include_str!("../../castwright-core/tests/fixtures/profiles.toml");

    fn switched(to: &str) -> (Config, Config) {
        let mut doc = Document::unsaved(Config::from_toml(PROFILES).unwrap());
        let old = doc.config().running();
        doc.apply(Op::SwitchProfile {
            profile: Some(Id::new(to)),
        })
        .unwrap();
        (old, doc.config().running())
    }

    fn names(ids: &[Id]) -> Vec<&str> {
        ids.iter().map(Id::as_str).collect()
    }

    #[test]
    fn switching_swaps_one_profiles_devices_for_anothers() {
        let (bench, test) = switched("test");
        let plan = source_plan(&bench, &test);
        assert_eq!(names(&plan.start), ["bars"]);
        assert_eq!(names(&plan.stop), ["pixy", "mic"], "BENCH's devices stop");
        assert!(plan.restart.is_empty(), "the shared logo keeps running");
        // And back: nothing of the test rig is left running.
        let back = source_plan(&test, &bench);
        assert_eq!(names(&back.stop), ["bars"]);
        assert_eq!(names(&back.start), ["pixy", "mic"]);
    }

    #[test]
    fn a_change_of_camera_controls_retunes_instead_of_restarting() {
        let (bench, _) = switched("test");
        let mut next = bench.clone();
        let pixy = next
            .sources
            .iter_mut()
            .find(|s| s.id.as_str() == "pixy")
            .unwrap();
        let castwright_core::model::SourceKind::V4l2 { controls, .. } = &mut pixy.kind else {
            panic!("pixy is v4l2")
        };
        controls.insert("zoom_absolute".into(), 120);
        let plan = source_plan(&bench, &next);
        assert_eq!(names(&plan.retune), ["pixy"]);
        assert!(plan.restart.is_empty());

        // Controls and anything else: a restart, which applies the controls on start.
        let mut both = next.clone();
        let pixy = both
            .sources
            .iter_mut()
            .find(|s| s.id.as_str() == "pixy")
            .unwrap();
        pixy.name = "Desk cam".into();
        let plan = source_plan(&bench, &both);
        assert_eq!(names(&plan.restart), ["pixy"]);
        assert!(plan.retune.is_empty());
    }

    #[test]
    fn no_destination_or_key_survives_a_switch() {
        let (bench, test) = switched("test");
        assert!(bench.outputs.iter().any(|o| o.id.as_str() == "twitch"));
        assert!(
            test.outputs
                .iter()
                .all(|o| bench.outputs.iter().all(|b| b.id != o.id)),
            "the test rig sees none of BENCH's destinations"
        );
        let refs = |c: &Config| -> Vec<String> {
            c.outputs
                .iter()
                .filter_map(|o| match &o.kind {
                    castwright_core::model::OutputKind::Rtmp { stream_key_ref, .. } => {
                        Some(stream_key_ref.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(refs(&bench), ["keyring:castwright/twitch"]);
        assert!(refs(&test).is_empty());
    }

    #[test]
    fn a_switch_is_refused_on_air_in_plain_english() {
        let (bench, test) = switched("test");
        let live = OnAir {
            live: true,
            recording: false,
        };
        assert_eq!(
            check_switch(&bench, &test, live).unwrap_err(),
            "Can't switch to Test rig while on air. Go off air first, then switch."
        );
        let recording = OnAir {
            live: false,
            recording: true,
        };
        assert!(
            check_switch(&bench, &test, recording)
                .unwrap_err()
                .contains("while recording")
        );
        assert_eq!(check_switch(&bench, &test, OnAir::default()), Ok(()));
    }

    #[test]
    fn ordinary_edits_on_air_are_not_switches() {
        let bench = Config::from_toml(PROFILES).unwrap().running();
        let mut edited = bench.clone();
        edited.scenes[0].name = "Bench (renamed)".into();
        let live = OnAir {
            live: true,
            recording: true,
        };
        assert_eq!(check_switch(&bench, &edited, live), Ok(()));
    }

    #[test]
    fn layouts_are_kept_per_profile_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "castwright-layouts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = LayoutStore::new(Some(dir.join("layouts")));
        assert_eq!(store.get("bench").unwrap(), None);
        let layout = serde_json::json!({ "grid": { "root": "scenes" }, "panels": ["program"] });
        store.put("bench", layout.clone()).unwrap();
        assert_eq!(
            store.get("test").unwrap(),
            None,
            "one profile's layout only"
        );
        // A fresh store reads it back from the file.
        let again = LayoutStore::new(Some(dir.join("layouts")));
        assert_eq!(again.get("bench").unwrap(), Some(layout));
        again.put("bench", serde_json::Value::Null).unwrap();
        assert_eq!(
            LayoutStore::new(Some(dir.join("layouts")))
                .get("bench")
                .unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layout_names_and_sizes_are_checked() {
        let store = LayoutStore::new(None);
        assert!(store.get("../etc/passwd").is_err());
        assert!(store.put("a/b", serde_json::json!({})).is_err());
        let big = serde_json::json!("x".repeat(MAX_LAYOUT_BYTES));
        assert!(store.put("bench", big).unwrap_err().contains("KiB"));
        store.put("bench", serde_json::json!([1, 2])).unwrap();
        assert_eq!(store.get("bench").unwrap(), Some(serde_json::json!([1, 2])));
    }
}
