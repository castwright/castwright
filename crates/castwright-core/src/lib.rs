// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's core model: scenes, sources, outputs and the config that describes them.
//!
//! Nothing here touches media or the network. The engine, the API and the media layer all
//! depend on this crate; it depends on none of them.

pub mod ads;
pub mod alerts;
pub mod audio;
pub mod auto_switch;
pub mod bench;
#[cfg(unix)]
pub mod browser_gpu;
pub mod chat;
pub mod chatters;
pub mod clips;
pub mod config;
pub mod credits;
pub mod data;
pub mod device_controls;
pub mod dj;
pub mod edit;
pub mod end_stream;
pub mod event_actions;
pub mod frame_shm;
pub mod goals;
pub mod import_obs;
pub mod import_plan;
pub mod keep_layout;
pub mod markers;
pub mod mixer_patch;
pub mod model;
pub mod muted_talking;
pub mod paths;
pub mod plugin_url;
pub mod plugins;
pub mod points;
pub mod polls;
pub mod predictions;
pub mod preflight;
pub mod presets;
pub mod profiles;
pub mod program_shm;
pub mod radio;
pub mod recap;
pub mod stream_events;
pub mod stream_types;
pub mod switch_rules;
pub mod theme;
pub mod theme_pack;
pub mod treat_queue;
pub mod unit;
pub mod uploads;

pub use config::{Config, ConfigError, Layer, Problem, SCHEMA_VERSION};

use serde::Serialize;

/// The engine's version, as built.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What `/health` reports. Grows as the supervisor lands (sources, outputs, VRAM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Health {
    pub status: Status,
    pub version: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
}

impl Health {
    /// Health of an engine that's up with nothing supervised yet.
    pub fn ok() -> Self {
        Self {
            status: Status::Ok,
            version: VERSION,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_reports_the_build_version() {
        let h = Health::ok();
        assert_eq!(h.status, Status::Ok);
        assert_eq!(h.version, env!("CARGO_PKG_VERSION"));
    }
}
