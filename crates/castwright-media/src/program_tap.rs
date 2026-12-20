// SPDX-License-Identifier: AGPL-3.0-or-later
//! Program's audio, one inter-pipeline channel per reader (#619).
//!
//! Two `interaudiosrc` reading one channel split it between them: each takes the next period
//! from the same buffer, so each gets about half the audio with silence in the gaps. A stream
//! and a recording with its own encoder both read Program, so recording while streaming would
//! chop the sound on both.
//!
//! So nothing reads a shared Program channel. Every reader takes a [`ProgramTap`]: a channel
//! of its own, `cw-program-audio-<n>`, that the mixer writes Program to from a branch of its
//! `program` tee. The branch comes and goes with the tap, while the mixer plays on: its sink is
//! `async=false`, so adding it never takes the pipeline out of PLAYING, and one being taken out
//! is locked before it goes to NULL, so no state change of the pipeline's can restart it
//! (#596). Each channel keeps its own bounded delay ([`crate::inter_audio`]).
//!
//! A tap taken while no mixer runs gets its branch when the mixer starts; its reader plays
//! silence until then, as it would for a mixer that's down.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::PROGRAM_AUDIO_CHANNEL;

/// A reader's own copy of Program. Read [`Self::channel`] with `interaudiosrc`; dropping the tap
/// takes its branch out of the mixer.
#[derive(Debug)]
pub struct ProgramTap {
    id: u64,
    channel: String,
}

impl ProgramTap {
    /// A new channel carrying Program, written from now on (or from when the mixer starts).
    pub fn open() -> Self {
        let mut reg = registry();
        reg.next += 1;
        let id = reg.next;
        let channel = format!("{PROGRAM_AUDIO_CHANNEL}-{id}");
        let branch = reg.tee.clone().and_then(|tee| attach(&tee, &channel));
        reg.taps.insert(
            id,
            Tap {
                channel: channel.clone(),
                branch,
            },
        );
        Self { id, channel }
    }

    /// The inter audio channel to read.
    pub fn channel(&self) -> &str {
        &self.channel
    }
}

impl Drop for ProgramTap {
    fn drop(&mut self) {
        let mut reg = registry();
        if let Some(Tap {
            branch: Some(b), ..
        }) = reg.taps.remove(&self.id)
        {
            detach(b);
        }
    }
}

/// The channels of every open tap, for the mixer's readings.
pub fn channels() -> Vec<String> {
    registry()
        .taps
        .values()
        .map(|t| t.channel.clone())
        .collect()
}

/// The mixer's Program tee: every open tap gets a branch on it. Branches on the tee of a mixer
/// that's being replaced move over, so a channel never has two writers.
pub(crate) fn mixer_started(tee: &gst::Element) {
    let mut reg = registry();
    reg.tee = Some(tee.clone());
    for tap in reg.taps.values_mut() {
        if let Some(b) = tap.branch.take() {
            detach(b);
        }
        tap.branch = attach(tee, &tap.channel);
    }
}

/// The mixer with this tee is stopping: its branches go with its pipeline. A mixer that has
/// been replaced already leaves the new one's alone.
pub(crate) fn mixer_stopping(tee: &gst::Element) {
    let mut reg = registry();
    if reg.tee.as_ref() != Some(tee) {
        return;
    }
    reg.tee = None;
    for tap in reg.taps.values_mut() {
        tap.branch = None;
    }
}

#[derive(Default)]
struct Registry {
    /// The running mixer's Program tee.
    tee: Option<gst::Element>,
    taps: BTreeMap<u64, Tap>,
    next: u64,
}

struct Tap {
    channel: String,
    branch: Option<Branch>,
}

/// One tap's branch: a tee pad into its own `interaudiosink`.
struct Branch {
    tee_pad: gst::Pad,
    sink: gst::Element,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write Program to `channel` from a new branch of the running `tee`.
fn attach(tee: &gst::Element, channel: &str) -> Option<Branch> {
    let attached = (|| {
        let pipeline = tee
            .parent()
            .and_downcast::<gst::Bin>()
            .ok_or("the Program tee isn't in a pipeline")?;
        let sink = gst::ElementFactory::make("interaudiosink")
            .property("sync", false)
            // Never waits to preroll: added to the running mixer, it never takes the
            // pipeline out of PLAYING (#596).
            .property("async", false)
            .property("channel", channel)
            .build()
            .map_err(|e| e.to_string())?;
        pipeline.add(&sink).map_err(|e| e.to_string())?;
        let undo = |sink: &gst::Element| {
            sink.set_locked_state(true);
            let _ = sink.set_state(gst::State::Null);
            let _ = pipeline.remove(sink);
        };
        // The tee pad is linked last, once the sink runs: a running tee that pushes into a
        // sink not yet playing gets FLUSHING back and stops Program.
        if let Err(e) = sink.sync_state_with_parent() {
            undo(&sink);
            return Err(e.to_string());
        }
        let Some(tee_pad) = tee.request_pad_simple("src_%u") else {
            undo(&sink);
            return Err("the Program tee has no free output".into());
        };
        let linked = sink
            .static_pad("sink")
            .ok_or_else(|| "interaudiosink has no pads".to_string())
            .and_then(|p| tee_pad.link(&p).map(|_| ()).map_err(|e| e.to_string()));
        if let Err(e) = linked {
            tee.release_request_pad(&tee_pad);
            undo(&sink);
            return Err(e);
        }
        Ok::<_, String>(Branch { tee_pad, sink })
    })();
    attached
        .inspect_err(|e| tracing::warn!(channel, "Program audio tap: {e}"))
        .ok()
}

/// Take a branch out of the running mixer: cut it at the tee once no buffer is passing, then
/// stop its sink. Program and the other branches play on.
fn detach(b: Branch) {
    let (tx, rx) = std::sync::mpsc::channel();
    b.tee_pad.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
        if let Some(peer) = pad.peer() {
            let _ = pad.unlink(&peer);
        }
        let _ = tx.send(());
        gst::PadProbeReturn::Remove
    });
    if rx.recv_timeout(Duration::from_secs(1)).is_err()
        && let Some(peer) = b.tee_pad.peer()
    {
        // Never idle in time (a stopped mixer): cut it here. A push into an unlinked tee pad
        // is NOT_LINKED, which the tee shrugs off.
        let _ = b.tee_pad.unlink(&peer);
    }
    // Locked, so no state change of the pipeline's can start it again before it's out.
    b.sink.set_locked_state(true);
    let _ = b.sink.set_state(gst::State::Null);
    if let Some(pipeline) = b.sink.parent().and_downcast::<gst::Bin>() {
        let _ = pipeline.remove(&b.sink);
    }
    if let Some(tee) = b.tee_pad.parent_element() {
        tee.release_request_pad(&b.tee_pad);
    }
}
