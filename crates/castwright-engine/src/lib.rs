// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Castwright engine's internals: the supervisor that keeps units running and the stats
//! sampler. The binary in `main.rs` wires them to the config, the media layer and the API.

pub mod accounts;
pub mod api_token;
pub mod auto_switch;
pub mod camera_controls;
pub mod data_feed;
pub mod dropouts;
pub mod eventsub;
pub mod malloc;
pub mod missing_audio;
pub mod obs_import;
pub mod obs_password;
pub mod plugin_supervisor;
pub mod plugins;
pub mod polls;
pub mod preflight;
pub mod profiles;
pub mod relay;
pub mod secrets;
pub mod shutdown;
pub(crate) mod socketio;
pub mod stats;
pub mod stream_info;
pub mod streamelements;
pub mod streamlabs;
pub mod stuck_camera;
pub mod supervisor;
pub mod themes;
pub mod tokens;
pub mod twitch;
pub mod twitch_counts;
pub mod youtube;
pub mod youtube_chat;
pub mod youtube_counts;
pub mod youtube_session;
