// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mix buses (#479): Program plus named buses, each its own mix of the same strips.
//!
//! Program is built in: every strip feeds it, post-fader, and it's the only bus the encoders
//! hear. A `[[bus]]` adds another mix — headphones, a guest send — fed by per-strip sends and
//! played to an output device, or to nothing.
//!
//! ```toml
//! [[bus]]
//! id = "phones"
//! name = "Headphones"
//! device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
//! sends = { music = "post", alerts = "pre" }
//! ```
//!
//! `device` is the output to play to: a PipeWire node name on Linux, a CoreAudio device's
//! unique ID on macOS. Without one the bus mixes and meters but plays nowhere.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::Id;

/// The built-in bus every strip feeds and the encoders hear. No `[[bus]]` may take its id.
pub const PROGRAM_BUS: &str = "program";

/// A named mix beside Program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bus {
    pub id: Id,
    pub name: String,
    /// The output device it plays to. None: it plays nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Which strips feed it, by source id, and where on the strip they're taken.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sends: BTreeMap<Id, SendPoint>,
    /// The rig profiles this belongs to. Empty: every profile (shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Id>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Bus {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: Id::new(id),
            name: name.into(),
            device: None,
            sends: BTreeMap::new(),
            profiles: Vec::new(),
            extra: toml::Table::new(),
        }
    }
}

/// Where a send leaves its strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendPoint {
    /// Before the strip's volume and mute: the fader doesn't move it.
    Pre,
    /// After volume, mute and sync offset: what Program gets from the strip.
    Post,
}

/// What's wrong with the `[[bus]]` tables, in plain words.
pub fn problems(buses: &[Bus]) -> Vec<String> {
    let mut out = Vec::new();
    for b in buses {
        if b.id.as_str() == PROGRAM_BUS {
            out.push(format!(
                "bus `{PROGRAM_BUS}` is built in; give the `[[bus]]` another id"
            ));
        }
        if b.device.as_deref().is_some_and(|d| d.trim().is_empty()) {
            out.push(format!(
                "bus `{}` has an empty device; leave `device` out to play nowhere",
                b.id
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bus_reads_and_writes_back() {
        let toml = r#"
id = "phones"
name = "Headphones"
device = "alsa_output.usb-EarPods"
sends = { music = "post", alerts = "pre" }
"#;
        let b: Bus = toml::from_str(toml).unwrap();
        assert_eq!(b.sends[&Id::new("music")], SendPoint::Post);
        assert_eq!(b.sends[&Id::new("alerts")], SendPoint::Pre);
        assert_eq!(b.device.as_deref(), Some("alsa_output.usb-EarPods"));
        assert!(b.extra.is_empty(), "{:?}", b.extra);
        let back: Bus = toml::from_str(&toml::to_string(&b).unwrap()).unwrap();
        assert_eq!(back, b);
    }

    #[test]
    fn program_is_taken_and_devices_cant_be_blank() {
        let mut b = Bus::new("program", "Program");
        b.device = Some(" ".into());
        let p = problems(&[b]);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(problems(&[Bus::new("phones", "Headphones")]).is_empty());
    }
}
