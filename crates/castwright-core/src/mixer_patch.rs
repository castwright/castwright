// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mixer changes saved back to the show file (#606): a level pulled down in the booth is
//! still down after a restart.
//!
//! Each [`Patch`] is one setting the mixer changed. [`patch_text`] writes only those keys into
//! the file as it stands, with `toml_edit`, so comments, key order and everything else in it
//! survive — including a hand edit made while the engine ran. [`apply`] makes the same change
//! to a [`Config`] in memory, so the engine's copy agrees with the file.
//!
//! Where each setting lives:
//!
//! - strip volume, mute and sync offset: `volume`, `mute` and `offset_ms` on its `[[source]]`
//! - a `[[bus]]`'s master level and mute: `volume` and `mute` on it
//! - sends: `sends` on the `[[bus]]` (the monitor's are its modes, the guest send's are in
//!   `[audio.guest]`)
//! - monitor mode: `[audio.monitor] modes`
//! - ducking: `[audio.ducking.<source>]`, or just its `enabled`
//! - filters: `[audio.filters]` and `[audio.filters_off]`
//! - the monitor bus: `device`, `volume` and `mute` in `[audio.monitor]`
//! - Program's master section (#609): `[audio.program]`
//! - the guest send (#484): `volume` and `mute` in `[audio.guest]`, only where it's written
//!
//! A setting at its default isn't added to a file that doesn't have it; one already written
//! is set in place, comment and all.

use std::path::Path;

use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::Config;
use crate::audio::{
    AudioFilter, Ducking, GUEST_BUS, MONITOR_BUS, MonitorMode, ProgramAudio, SendPoint,
};
use crate::model::Id;

/// One mixer setting changed at runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum Patch {
    Volume {
        source: String,
        volume: f64,
    },
    Mute {
        source: String,
        mute: bool,
    },
    OffsetMs {
        source: String,
        offset_ms: u32,
    },
    /// A strip's send to a `[[bus]]`; `None` turns it off.
    Send {
        bus: String,
        source: String,
        point: Option<SendPoint>,
    },
    MonitorMode {
        source: String,
        mode: MonitorMode,
    },
    /// A strip's whole ducking; `None` clears it.
    Ducking {
        source: String,
        ducking: Option<Ducking>,
    },
    /// Ducking switched on or off, its settings kept.
    DuckingEnabled {
        source: String,
        enabled: bool,
    },
    Filters {
        source: String,
        filters: Vec<AudioFilter>,
    },
    FiltersOff {
        source: String,
        filters: Vec<AudioFilter>,
    },
    /// The monitor bus's output device; `None` plays nowhere.
    MonitorDevice(Option<String>),
    MonitorVolume(f64),
    MonitorMute(bool),
    /// A `[[bus]]`'s master level and mute.
    BusVolume {
        bus: String,
        volume: f64,
    },
    BusMute {
        bus: String,
        mute: bool,
    },
    /// The guest send's master level and mute.
    GuestVolume(f64),
    GuestMute(bool),
    /// Program's master section, whole: gain, loudness and the limiter.
    Program(ProgramAudio),
}

impl Patch {
    /// Which setting it changes: a later patch of the same setting replaces it.
    fn slot(&self) -> (std::mem::Discriminant<Patch>, &str, &str) {
        let d = std::mem::discriminant(self);
        match self {
            Patch::Send { bus, source, .. } => (d, source, bus),
            Patch::BusVolume { bus, .. } | Patch::BusMute { bus, .. } => (d, "", bus),
            Patch::Volume { source, .. }
            | Patch::Mute { source, .. }
            | Patch::OffsetMs { source, .. }
            | Patch::MonitorMode { source, .. }
            | Patch::Ducking { source, .. }
            | Patch::DuckingEnabled { source, .. }
            | Patch::Filters { source, .. }
            | Patch::FiltersOff { source, .. } => (d, source, ""),
            Patch::MonitorDevice(_)
            | Patch::MonitorVolume(_)
            | Patch::MonitorMute(_)
            | Patch::GuestVolume(_)
            | Patch::GuestMute(_)
            | Patch::Program(_) => (d, "", ""),
        }
    }

    /// What it touches, for the log.
    pub fn describe(&self) -> String {
        match self {
            Patch::Send { bus, source, .. } => format!("`{source}`'s send to bus `{bus}`"),
            Patch::BusVolume { bus, .. } | Patch::BusMute { bus, .. } => format!("bus `{bus}`"),
            Patch::Volume { source, .. }
            | Patch::Mute { source, .. }
            | Patch::OffsetMs { source, .. }
            | Patch::MonitorMode { source, .. }
            | Patch::Ducking { source, .. }
            | Patch::DuckingEnabled { source, .. }
            | Patch::Filters { source, .. }
            | Patch::FiltersOff { source, .. } => format!("strip `{source}`"),
            Patch::MonitorDevice(_) | Patch::MonitorVolume(_) | Patch::MonitorMute(_) => {
                "the monitor".into()
            }
            Patch::GuestVolume(_) | Patch::GuestMute(_) => "the guest send".into(),
            Patch::Program(_) => "Program's master section".into(),
        }
    }
}

/// Add `p` to the patches waiting to be saved, replacing an earlier change to the same setting.
/// Each setting keeps the place of its latest change, so they apply in the order they last
/// happened.
pub fn coalesce(pending: &mut Vec<Patch>, p: Patch) {
    pending.retain(|q| q.slot() != p.slot());
    pending.push(p);
}

/// Make the same changes to a config in memory. A source or bus it doesn't have is left alone.
pub fn apply(config: &mut Config, patches: &[Patch]) {
    let audio = &mut config.audio;
    for p in patches {
        match p {
            Patch::Volume { source: id, volume } => {
                if let Some(s) = source_mut(&mut config.sources, id) {
                    s.volume = *volume;
                }
            }
            Patch::Mute { source: id, mute } => {
                if let Some(s) = source_mut(&mut config.sources, id) {
                    s.mute = *mute;
                }
            }
            Patch::OffsetMs {
                source: id,
                offset_ms,
            } => {
                if let Some(s) = source_mut(&mut config.sources, id) {
                    s.offset_ms = *offset_ms;
                }
            }
            Patch::Send { bus, source, point } => {
                let sends = if bus == GUEST_BUS {
                    audio.guest.as_mut().map(|g| &mut g.sends)
                } else {
                    config
                        .buses
                        .iter_mut()
                        .find(|b| b.id.as_str() == bus)
                        .map(|b| &mut b.sends)
                };
                if let Some(sends) = sends {
                    match point {
                        Some(p) => {
                            sends.insert(Id::new(source.as_str()), *p);
                        }
                        None => {
                            sends.remove(&Id::new(source.as_str()));
                        }
                    }
                }
            }
            Patch::BusVolume { bus, volume } => {
                if let Some(b) = config.buses.iter_mut().find(|b| b.id.as_str() == bus) {
                    b.volume = *volume;
                }
            }
            Patch::BusMute { bus, mute } => {
                if let Some(b) = config.buses.iter_mut().find(|b| b.id.as_str() == bus) {
                    b.mute = *mute;
                }
            }
            Patch::MonitorMode { source, mode } => {
                if *mode == MonitorMode::Off {
                    audio.monitor.modes.remove(&Id::new(source.as_str()));
                } else {
                    audio.monitor.modes.insert(Id::new(source.as_str()), *mode);
                }
            }
            Patch::Ducking { source, ducking } => match ducking {
                Some(d) => {
                    audio.ducking.insert(Id::new(source.as_str()), d.clone());
                }
                None => {
                    audio.ducking.remove(&Id::new(source.as_str()));
                }
            },
            Patch::DuckingEnabled { source, enabled } => {
                if let Some(d) = audio.ducking.get_mut(&Id::new(source.as_str())) {
                    d.enabled = *enabled;
                }
            }
            Patch::Filters { source, filters } => {
                set_list(&mut audio.filters, source, filters);
            }
            Patch::FiltersOff { source, filters } => {
                set_list(&mut audio.filters_off, source, filters);
            }
            Patch::MonitorDevice(d) => audio.monitor.device = d.clone(),
            Patch::MonitorVolume(v) => audio.monitor.volume = *v,
            Patch::MonitorMute(m) => audio.monitor.mute = *m,
            Patch::GuestVolume(v) => {
                if let Some(g) = &mut audio.guest {
                    g.volume = *v;
                }
            }
            Patch::GuestMute(m) => {
                if let Some(g) = &mut audio.guest {
                    g.mute = *m;
                }
            }
            Patch::Program(p) => audio.program = p.clone(),
        }
    }
}

fn source_mut<'a>(
    sources: &'a mut [crate::model::Source],
    id: &str,
) -> Option<&'a mut crate::model::Source> {
    sources.iter_mut().find(|s| s.id.as_str() == id)
}

fn set_list(
    map: &mut std::collections::BTreeMap<Id, Vec<AudioFilter>>,
    source: &str,
    filters: &[AudioFilter],
) {
    if filters.is_empty() {
        map.remove(&Id::new(source));
    } else {
        map.insert(Id::new(source), filters.to_vec());
    }
}

/// [`patch_text`]'s result.
#[derive(Debug, Clone, PartialEq)]
pub struct Patched {
    pub text: String,
    /// Patches with nothing in the file to change: a source or bus it doesn't have.
    pub missed: Vec<Patch>,
}

#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("the show file isn't valid TOML: {0}")]
    Toml(#[from] toml_edit::TomlError),
    #[error("couldn't write a setting: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// `text` (a show file) with `patches` written in, and nothing else changed.
pub fn patch_text(text: &str, patches: &[Patch]) -> Result<Patched, PatchError> {
    let mut doc: DocumentMut = text.parse()?;
    let mut missed = Vec::new();
    for p in patches {
        if !patch_doc(&mut doc, p)? {
            missed.push(p.clone());
        }
    }
    Ok(Patched {
        text: doc.to_string(),
        missed,
    })
}

/// Write one patch into `doc`. `false` when there was nothing there to change.
fn patch_doc(doc: &mut DocumentMut, p: &Patch) -> Result<bool, PatchError> {
    let root = doc.as_table_mut() as &mut dyn TableLike;
    match p {
        Patch::Volume { source, volume } => Ok(entry(root, "source", source)
            .map(|t| set_scalar(t, "volume", (*volume).into(), (volume - 1.0).abs() < 1e-9))
            .is_some()),
        Patch::Mute { source, mute } => Ok(entry(root, "source", source)
            .map(|t| set_scalar(t, "mute", (*mute).into(), !mute))
            .is_some()),
        Patch::OffsetMs { source, offset_ms } => Ok(entry(root, "source", source)
            .map(|t| {
                set_scalar(
                    t,
                    "offset_ms",
                    i64::from(*offset_ms).into(),
                    *offset_ms == 0,
                )
            })
            .is_some()),
        Patch::Send { bus, source, point } => {
            // The monitor's sends are its strips' monitor modes, saved as those.
            if bus == MONITOR_BUS {
                return Ok(true);
            }
            let t = if bus == GUEST_BUS {
                at(root, &["audio", "guest"], Create::No)
            } else {
                entry(root, "bus", bus).map(|t| t as &mut dyn TableLike)
            };
            let Some(t) = t else {
                return Ok(false);
            };
            match point {
                Some(point) => {
                    let sends = child(t, "sends", Create::Inline).expect("just made");
                    set_value(sends, source, send_point(*point).into());
                }
                None => {
                    if let Some(sends) = child(t, "sends", Create::No) {
                        sends.remove(source);
                    }
                }
            }
            Ok(true)
        }
        Patch::BusVolume { bus, volume } => Ok(entry(root, "bus", bus)
            .map(|t| set_scalar(t, "volume", (*volume).into(), (volume - 1.0).abs() < 1e-9))
            .is_some()),
        Patch::BusMute { bus, mute } => Ok(entry(root, "bus", bus)
            .map(|t| set_scalar(t, "mute", (*mute).into(), !mute))
            .is_some()),
        Patch::MonitorMode { source, mode } => {
            if *mode == MonitorMode::Off {
                if let Some(modes) = at(root, &["audio", "monitor", "modes"], Create::No) {
                    modes.remove(source);
                }
            } else {
                let monitor = at(root, &["audio", "monitor"], Create::Table).expect("just made");
                let modes = child(monitor, "modes", Create::Inline).expect("just made");
                set_value(modes, source, edit_value(toml::Value::try_from(mode)?));
            }
            Ok(true)
        }
        Patch::Ducking { source, ducking } => {
            match ducking {
                Some(d) => {
                    let t =
                        at(root, &["audio", "ducking", source], Create::Table).expect("just made");
                    if let toml::Value::Table(fields) = toml::Value::try_from(d)? {
                        for (k, v) in fields {
                            set_value(t, &k, edit_value(v));
                        }
                    }
                }
                None => {
                    if let Some(t) = at(root, &["audio", "ducking"], Create::No) {
                        t.remove(source);
                    }
                }
            }
            Ok(true)
        }
        Patch::DuckingEnabled { source, enabled } => {
            Ok(at(root, &["audio", "ducking", source], Create::No)
                .map(|t| set_scalar(t, "enabled", (*enabled).into(), *enabled))
                .is_some())
        }
        Patch::Filters { source, filters } => filter_list(root, "filters", source, filters),
        Patch::FiltersOff { source, filters } => filter_list(root, "filters_off", source, filters),
        Patch::MonitorDevice(device) => {
            match device {
                Some(d) => {
                    let m = at(root, &["audio", "monitor"], Create::Table).expect("just made");
                    set_value(m, "device", d.as_str().into());
                }
                None => {
                    if let Some(m) = at(root, &["audio", "monitor"], Create::No) {
                        m.remove("device");
                    }
                }
            }
            Ok(true)
        }
        Patch::MonitorVolume(v) => {
            monitor_scalar(root, "volume", (*v).into(), (v - 1.0).abs() < 1e-9);
            Ok(true)
        }
        Patch::MonitorMute(m) => {
            monitor_scalar(root, "mute", (*m).into(), !m);
            Ok(true)
        }
        Patch::GuestVolume(v) => Ok(at(root, &["audio", "guest"], Create::No)
            .map(|t| set_scalar(t, "volume", (*v).into(), (v - 1.0).abs() < 1e-9))
            .is_some()),
        Patch::GuestMute(m) => Ok(at(root, &["audio", "guest"], Create::No)
            .map(|t| set_scalar(t, "mute", (*m).into(), !m))
            .is_some()),
        Patch::Program(p) => {
            program(root, p);
            Ok(true)
        }
    }
}

/// `[audio.program]`, key by key: each one set in place, and one at its default added only
/// where it's written already. `limiter` back on automatic is taken out.
fn program(root: &mut dyn TableLike, p: &ProgramAudio) {
    let d = ProgramAudio::default();
    let floats = [
        ("gain_db", p.gain_db, d.gain_db),
        ("target_lufs", p.target_lufs, d.target_lufs),
        ("max_boost_db", p.max_boost_db, d.max_boost_db),
        ("gate_lufs", p.gate_lufs, d.gate_lufs),
        ("speed_s", p.speed_s, d.speed_s),
        ("ceiling_dbtp", p.ceiling_dbtp, d.ceiling_dbtp),
    ];
    let mut keys: Vec<(&str, Value, bool)> = floats
        .into_iter()
        .map(|(k, v, def)| (k, v.into(), (v - def).abs() < 1e-9))
        .collect();
    keys.insert(1, ("loudness", p.loudness.into(), !p.loudness));
    if let Some(l) = p.limiter {
        keys.push(("limiter", l.into(), false));
    }
    let all_default = keys.iter().all(|(_, _, def)| *def);
    let create = if all_default {
        Create::No
    } else {
        Create::Table
    };
    if let Some(t) = at(root, &["audio", "program"], create) {
        for (k, v, def) in keys {
            set_scalar(t, k, v, def);
        }
        if p.limiter.is_none() {
            t.remove("limiter");
        }
    }
}

fn filter_list(
    root: &mut dyn TableLike,
    key: &str,
    source: &str,
    filters: &[AudioFilter],
) -> Result<bool, PatchError> {
    if filters.is_empty() {
        if let Some(t) = at(root, &["audio", key], Create::No) {
            t.remove(source);
        }
    } else {
        let t = at(root, &["audio", key], Create::Table).expect("just made");
        set_value(t, source, edit_value(toml::Value::try_from(filters)?));
    }
    Ok(true)
}

fn monitor_scalar(root: &mut dyn TableLike, key: &str, v: Value, is_default: bool) {
    let create = if is_default {
        Create::No
    } else {
        Create::Table
    };
    if let Some(m) = at(root, &["audio", "monitor"], create) {
        set_scalar(m, key, v, is_default);
    }
}

fn send_point(p: SendPoint) -> &'static str {
    match p {
        SendPoint::Pre => "pre",
        SendPoint::Post => "post",
    }
}

/// The entry of array of tables `array` (`[[source]]`, `[[bus]]`) with this `id`.
fn entry<'a>(root: &'a mut dyn TableLike, array: &str, id: &str) -> Option<&'a mut Table> {
    root.get_mut(array)?
        .as_array_of_tables_mut()?
        .iter_mut()
        .find(|t| t.get("id").and_then(Item::as_str) == Some(id))
}

/// Whether a missing table is made, and how it's written.
#[derive(Clone, Copy)]
enum Create {
    No,
    /// A `[header]` table (just a part of the path when it has no keys of its own).
    Table,
    /// `key = { … }`.
    Inline,
}

fn child<'a>(t: &'a mut dyn TableLike, key: &str, create: Create) -> Option<&'a mut dyn TableLike> {
    if !t.contains_key(key) {
        match create {
            Create::No => return None,
            Create::Table => {
                let mut n = Table::new();
                n.set_implicit(true);
                t.insert(key, Item::Table(n));
            }
            Create::Inline => {
                t.insert(key, Item::Value(Value::InlineTable(InlineTable::new())));
            }
        }
    }
    t.get_mut(key)?.as_table_like_mut()
}

fn at<'a>(
    mut t: &'a mut dyn TableLike,
    path: &[&str],
    create: Create,
) -> Option<&'a mut dyn TableLike> {
    for key in path {
        t = child(t, key, create)?;
    }
    Some(t)
}

/// Set a key, keeping the old value's comments and spacing. A default isn't added where the
/// key isn't written already.
fn set_scalar(t: &mut dyn TableLike, key: &str, v: Value, is_default: bool) {
    if is_default && !t.contains_key(key) {
        return;
    }
    set_value(t, key, v);
}

fn set_value(t: &mut dyn TableLike, key: &str, mut v: Value) {
    match t.get_mut(key) {
        Some(Item::Value(old)) => {
            *v.decor_mut() = old.decor().clone();
            *old = v;
        }
        Some(item) => *item = Item::Value(v),
        None => {
            t.insert(key, Item::Value(v));
        }
    }
}

/// A `toml` value as a `toml_edit` one, tables written inline.
fn edit_value(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => s.into(),
        toml::Value::Integer(i) => i.into(),
        toml::Value::Float(f) => f.into(),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(edit_value).collect()),
        toml::Value::Table(t) => Value::InlineTable(
            t.into_iter()
                .map(|(k, v)| (k, edit_value(v)))
                .collect::<InlineTable>(),
        ),
    }
}

/// What [`save`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    /// The file changed. `false` when it already had every setting.
    pub written: bool,
    pub missed: Vec<Patch>,
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("{0} doesn't exist")]
    Missing(String),
    #[error("{0} is read-only")]
    ReadOnly(String),
    #[error(transparent)]
    Io(#[from] crate::ConfigError),
    #[error(transparent)]
    Patch(#[from] PatchError),
    #[error("the patched show file wouldn't load ({0}); left as it is")]
    Invalid(crate::ConfigError),
}

/// Write `patches` into the show file at `path` as it is on disk now, atomically, keeping the
/// file it replaces as `<path>.bak`. Whatever else changed in the file since it was loaded
/// stays. A missing or read-only file is left alone.
pub fn save(path: &Path, patches: &[Patch]) -> Result<Saved, SaveError> {
    let shown = || path.display().to_string();
    let io = |source| crate::ConfigError::Io {
        path: shown(),
        source,
    };
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SaveError::Missing(shown()));
        }
        Err(e) => return Err(io(e).into()),
    };
    if meta.permissions().readonly() {
        return Err(SaveError::ReadOnly(shown()));
    }
    let text = std::fs::read_to_string(path).map_err(io)?;
    let patched = patch_text(&text, patches)?;
    if patched.text == text {
        return Ok(Saved {
            written: false,
            missed: patched.missed,
        });
    }
    Config::from_toml(&patched.text).map_err(SaveError::Invalid)?;
    crate::edit::write_atomic(path, &patched.text)?;
    Ok(Saved {
        written: true,
        missed: patched.missed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const SHOW: &str = r#"# The bench show.
schema_version = 1

# Mics first.
[[source]]
id = "mic"
name = "Mic"
kind = "pipewire-audio"
node = "alsa_input.usb"
volume = 0.8 # set at sound check

[[source]]
id = "system"
name = "System Audio"
kind = "pipewire-audio"
node = "system"

[[bus]]
id = "phones"
name = "Headphones"
sends = { mic = "pre" } # the mic, before its fader

[audio.monitor]
# The EarPods.
device = "earpods"
modes = { system = "monitor-and-output" }

[audio.ducking.system]
triggers = ["mic"]
amount_db = 12 # how far it drops
"#;

    fn patch(patches: &[Patch]) -> String {
        let p = patch_text(SHOW, patches).unwrap();
        assert!(p.missed.is_empty(), "{:?}", p.missed);
        p.text
    }

    #[test]
    fn a_patch_changes_only_its_keys_and_keeps_comments() {
        let text = patch(&[
            Patch::Volume {
                source: "mic".into(),
                volume: 0.5,
            },
            Patch::Volume {
                source: "system".into(),
                volume: 0.12,
            },
        ]);
        assert_eq!(
            text,
            SHOW.replace("volume = 0.8 # set", "volume = 0.5 # set")
                .replace("node = \"system\"\n", "node = \"system\"\nvolume = 0.12\n")
        );
    }

    #[test]
    fn every_mixer_setting_lands_where_the_config_reads_it() {
        let patches = [
            Patch::Mute {
                source: "mic".into(),
                mute: true,
            },
            Patch::OffsetMs {
                source: "system".into(),
                offset_ms: 120,
            },
            Patch::Send {
                bus: "phones".into(),
                source: "system".into(),
                point: Some(SendPoint::Post),
            },
            Patch::Send {
                bus: "phones".into(),
                source: "mic".into(),
                point: None,
            },
            Patch::MonitorMode {
                source: "mic".into(),
                mode: MonitorMode::MonitorOnly,
            },
            Patch::MonitorMode {
                source: "system".into(),
                mode: MonitorMode::Off,
            },
            Patch::DuckingEnabled {
                source: "system".into(),
                enabled: false,
            },
            Patch::Filters {
                source: "mic".into(),
                filters: vec![AudioFilter::NoiseSuppression {
                    voice_threshold: 0.5,
                }],
            },
            Patch::MonitorDevice(Some("headset".into())),
            Patch::MonitorVolume(0.7),
            Patch::MonitorMute(true),
        ];
        let text = patch(&patches);
        let mut want = Config::from_toml(SHOW).unwrap();
        apply(&mut want, &patches);
        assert_eq!(Config::from_toml(&text).unwrap(), want);
        // Comments next to what changed stay too.
        assert!(
            text.contains("# The EarPods.\ndevice = \"headset\""),
            "{text}"
        );
        assert!(text.contains("# how far it drops"), "{text}");
        assert!(text.contains("# the mic, before its fader"), "{text}");
        let c = Config::from_toml(&text).unwrap();
        let mic = c.source(&Id::new("mic")).unwrap();
        assert!(mic.mute);
        assert!(
            mic.extra.is_empty(),
            "mute is the source's own key: {:?}",
            mic.extra
        );
        assert_eq!(c.source(&Id::new("system")).unwrap().offset_ms, 120);
        assert_eq!(c.audio.monitor.volume, 0.7);
        assert!(!c.audio.ducking[&Id::new("system")].enabled);
    }

    #[test]
    fn defaults_arent_added_but_written_values_are_set() {
        // Volume back to 1.0 on a source without one: nothing to write.
        let text = patch(&[
            Patch::Volume {
                source: "system".into(),
                volume: 1.0,
            },
            Patch::Mute {
                source: "system".into(),
                mute: false,
            },
            Patch::MonitorVolume(1.0),
        ]);
        assert_eq!(text, SHOW);
        // A written one is set in place, comment and all.
        let text = patch(&[Patch::Volume {
            source: "mic".into(),
            volume: 1.0,
        }]);
        assert!(text.contains("volume = 1.0 # set at sound check"), "{text}");
    }

    #[test]
    fn whole_ducking_is_written_into_its_table() {
        let mut d = Ducking::new(&["mic"]);
        d.amount_db = 18.0;
        let patches = [Patch::Ducking {
            source: "system".into(),
            ducking: Some(d.clone()),
        }];
        let text = patch(&patches);
        assert!(
            text.contains("amount_db = 18.0 # how far it drops"),
            "{text}"
        );
        let c = Config::from_toml(&text).unwrap();
        assert_eq!(c.audio.ducking[&Id::new("system")], d);
        // And cleared.
        let text = patch(&[Patch::Ducking {
            source: "system".into(),
            ducking: None,
        }]);
        assert!(Config::from_toml(&text).unwrap().audio.ducking.is_empty());
    }

    #[test]
    fn a_new_monitor_section_is_made_when_the_file_has_none() {
        let show = "schema_version = 1\n";
        let p = patch_text(
            show,
            &[
                Patch::MonitorVolume(0.5),
                Patch::MonitorMode {
                    source: "music".into(),
                    mode: MonitorMode::MonitorAndOutput,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            p.text,
            "schema_version = 1\n\n[audio.monitor]\nvolume = 0.5\nmodes = { music = \"monitor-and-output\" }\n"
        );
    }

    #[test]
    fn program_settings_land_in_their_table_and_keep_comments() {
        let show = "schema_version = 1\n\n[audio.program]\n# Bench mix is quiet.\ngain_db = 12.0 # sound check\nlimiter = true\n";
        let p = ProgramAudio {
            gain_db: 18.0,
            loudness: true,
            target_lufs: -16.0,
            ..Default::default()
        };
        let patches = [Patch::Program(p.clone())];
        let text = patch_text(show, &patches).unwrap().text;
        assert!(
            text.contains("# Bench mix is quiet.\ngain_db = 18.0 # sound check"),
            "{text}"
        );
        assert!(!text.contains("limiter"), "back on automatic: {text}");
        assert!(
            !text.contains("max_boost_db"),
            "defaults aren't added: {text}"
        );
        let c = Config::from_toml(&text).unwrap();
        assert_eq!(c.audio.program, p);
        let mut want = Config::from_toml(show).unwrap();
        apply(&mut want, &patches);
        assert_eq!(c, want);
    }

    #[test]
    fn a_new_program_table_is_made_and_defaults_write_nothing() {
        let show = "schema_version = 1\n";
        let p = patch_text(
            show,
            &[Patch::Program(ProgramAudio {
                gain_db: 20.0,
                limiter: Some(false),
                ..Default::default()
            })],
        )
        .unwrap();
        assert_eq!(
            p.text,
            "schema_version = 1\n\n[audio.program]\ngain_db = 20.0\nlimiter = false\n"
        );
        let p = patch_text(show, &[Patch::Program(ProgramAudio::default())]).unwrap();
        assert_eq!(p.text, show);
        // Back to defaults where a table is written: it's set in place.
        let p = patch_text(
            "[audio.program]\ngain_db = 6.0\n",
            &[Patch::Program(ProgramAudio::default())],
        )
        .unwrap();
        assert_eq!(p.text, "[audio.program]\ngain_db = 0.0\n");
    }

    #[test]
    fn a_source_the_file_doesnt_have_is_reported_missed() {
        let p = patch_text(
            SHOW,
            &[Patch::Volume {
                source: "gone".into(),
                volume: 0.3,
            }],
        )
        .unwrap();
        assert_eq!(p.text, SHOW);
        assert_eq!(p.missed.len(), 1);
    }

    #[test]
    fn a_later_change_to_the_same_setting_replaces_the_earlier() {
        let mut pending = Vec::new();
        let vol = |v| Patch::Volume {
            source: "mic".into(),
            volume: v,
        };
        coalesce(&mut pending, vol(0.5));
        coalesce(&mut pending, Patch::MonitorMute(true));
        coalesce(&mut pending, vol(0.4));
        assert_eq!(pending, vec![Patch::MonitorMute(true), vol(0.4)]);
    }

    #[test]
    fn the_guest_sends_level_and_mute_land_in_its_table() {
        let show =
            format!("{SHOW}\n[audio.guest]\n# Discord hears this.\nsends = {{ mic = \"post\" }}\n");
        let patches = [
            Patch::Send {
                bus: GUEST_BUS.into(),
                source: "system".into(),
                point: Some(SendPoint::Post),
            },
            Patch::Send {
                bus: GUEST_BUS.into(),
                source: "mic".into(),
                point: None,
            },
            Patch::GuestVolume(0.6),
            Patch::GuestMute(true),
        ];
        let p = patch_text(&show, &patches).unwrap();
        assert!(p.missed.is_empty(), "{:?}", p.missed);
        let mut want = Config::from_toml(&show).unwrap();
        apply(&mut want, &patches);
        let got = Config::from_toml(&p.text).unwrap();
        assert_eq!(got, want);
        let g = got.audio.guest.unwrap();
        assert_eq!((g.volume, g.mute), (0.6, true));
        assert_eq!(
            g.sends.keys().map(Id::as_str).collect::<Vec<_>>(),
            ["system"]
        );
        assert!(p.text.contains("# Discord hears this."), "{}", p.text);
        // Nothing for a show file without a guest send: it isn't made up.
        let p = patch_text(SHOW, &[Patch::GuestVolume(0.5)]).unwrap();
        assert_eq!((p.text.as_str(), p.missed.len()), (SHOW, 1));
    }

    #[test]
    fn a_bus_level_and_mute_land_on_its_entry() {
        let patches = [
            Patch::BusVolume {
                bus: "phones".into(),
                volume: 0.4,
            },
            Patch::BusMute {
                bus: "phones".into(),
                mute: true,
            },
        ];
        let p = patch_text(SHOW, &patches).unwrap();
        assert!(p.missed.is_empty(), "{:?}", p.missed);
        let mut want = Config::from_toml(SHOW).unwrap();
        apply(&mut want, &patches);
        let got = Config::from_toml(&p.text).unwrap();
        assert_eq!(got, want);
        let b = &got.buses[0];
        assert_eq!((b.volume, b.mute), (0.4, true));
        assert!(
            p.text
                .contains("# the mic, before its fader\nvolume = 0.4\nmute = true\n"),
            "{}",
            p.text
        );
        // Back to the defaults: the written keys stay, set in place.
        let back = [
            Patch::BusVolume {
                bus: "phones".into(),
                volume: 1.0,
            },
            Patch::BusMute {
                bus: "phones".into(),
                mute: false,
            },
        ];
        let again = patch_text(&p.text, &back).unwrap().text;
        let b = &Config::from_toml(&again).unwrap().buses[0];
        assert_eq!((b.volume, b.mute), (1.0, false));
        // Defaults aren't added to a bus that doesn't have them.
        assert_eq!(patch_text(SHOW, &back).unwrap().text, SHOW);
        // A bus the file doesn't have is missed, not made up.
        let p = patch_text(
            SHOW,
            &[Patch::BusMute {
                bus: "nope".into(),
                mute: true,
            }],
        )
        .unwrap();
        assert_eq!((p.text.as_str(), p.missed.len()), (SHOW, 1));
    }

    #[test]
    fn a_later_bus_change_replaces_only_the_same_bus() {
        let mut pending = Vec::new();
        let vol = |bus: &str, v| Patch::BusVolume {
            bus: bus.into(),
            volume: v,
        };
        coalesce(&mut pending, vol("phones", 0.5));
        coalesce(&mut pending, vol("stage", 0.3));
        coalesce(&mut pending, vol("phones", 0.2));
        assert_eq!(pending, vec![vol("stage", 0.3), vol("phones", 0.2)]);
    }
}
