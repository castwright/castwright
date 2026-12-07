// SPDX-License-Identifier: AGPL-3.0-or-later
//! The contract between the supervisor and anything it runs. Lives in core so the media layer
//! can implement it without depending on the engine.

/// What a unit reports when polled.
#[derive(Debug, Clone, PartialEq)]
pub enum UnitHealth {
    /// Still coming up.
    Starting,
    /// Producing output. `fps` is what it measured since the previous poll, if it measures one.
    Live { fps: Option<f32> },
    /// Running but producing nothing within its stall timeout.
    Stalled,
    /// Dead. Needs a restart.
    Failed(String),
}

/// Something the supervisor can run: a GStreamer pipeline, a helper process, a fake in tests.
pub trait Unit: Send {
    fn start(&mut self) -> Result<(), String>;
    fn stop(&mut self);
    fn health(&mut self) -> UnitHealth;
    /// Numbers worth showing beside the state, like a destination's `kbps`. Read right after
    /// each `health` poll; nothing by default.
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        Vec::new()
    }
    /// Words worth showing beside the state, like an encoder's element (`encoder`). Read with
    /// `metrics`; nothing by default.
    fn labels(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }
}
