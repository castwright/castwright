// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pausing a recording (#71). The stretch between pause and resume is cut out of the file and
//! everything after it moves back by exactly that much, so the file plays straight through:
//! no gap, no frozen frame.
//!
//! Rules:
//! - **One cut list for audio and video.** A cut is a stretch of the recording's own
//!   timestamps; every buffer, audio or video, is dropped inside a cut and moved back by the
//!   cuts before it. Both streams go through the same list, so they stay in sync.
//! - **Its own encode: cut the raw program, before the encoders.** The cut runs from the
//!   pipeline's running time at the pause to its running time at the resume. The encoders
//!   never see the stretch at all, so the encoded stream needs no new keyframe and stays
//!   continuous.
//! - **A recording of the stream: cut the encoded stream.** The stream encoder isn't touched
//!   (forcing a keyframe there would cost the stream), so the cut starts at the next video
//!   frame after the pause and ends at the first keyframe after the resume. Resuming takes up
//!   to one keyframe interval (2 s). Audio that arrives ahead of the video waits until the
//!   video has decided which side of a cut it falls on.
//! - **The sidecar lists the pauses** in wall time, so clips around markers still find their
//!   moment in the file ([`castwright_core::clips::Pause`]).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gstreamer as gst;
use gstreamer::prelude::*;

/// The stretches cut out of a recording, in its own timestamps (ns): closed ones in order, and
/// the one still open while paused.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Cuts {
    closed: Vec<(u64, u64)>,
    open: Option<u64>,
}

impl Cuts {
    fn open_at(&mut self, t: u64) {
        self.open.get_or_insert(t);
    }

    /// Ends the open cut at `t`, and says how long it was.
    fn close_at(&mut self, t: u64) -> Option<u64> {
        let from = self.open.take()?;
        let to = t.max(from);
        self.closed.push((from, to));
        Some(to - from)
    }

    /// How far back a buffer at `t` moves, or `None` when it falls in a cut.
    pub(crate) fn shift(&self, t: u64) -> Option<u64> {
        if self.open.is_some_and(|from| t >= from) {
            return None;
        }
        let mut by = 0;
        for &(from, to) in &self.closed {
            if t < from {
                break;
            }
            if t < to {
                return None;
            }
            by += to - from;
        }
        Some(by)
    }
}

/// Where the running recording's sidecar is, and what it says.
struct SidecarAt {
    path: PathBuf,
    body: castwright_core::clips::Sidecar,
}

#[derive(Default)]
struct State {
    /// What was asked for.
    paused: bool,
    cuts: Cuts,
    /// The running recording's pipeline, when it has its own encode: a pause cuts at its
    /// running time right away. `None` for a recording of the stream, whose feeder cuts.
    clock: Option<gst::Pipeline>,
    /// The newest video timestamp a recording of the stream has seen.
    horizon: u64,
    /// When the open cut started, ms since the Unix epoch.
    open_wall: Option<u64>,
    sidecar: Option<SidecarAt>,
}

impl State {
    fn open_at(&mut self, t: u64) {
        if self.cuts.open.is_none() {
            self.cuts.open_at(t);
            self.open_wall = Some(wall_ms());
        }
    }

    fn close_at(&mut self, t: u64) {
        let (Some(len), Some(at_ms)) = (self.cuts.close_at(t), self.open_wall.take()) else {
            return;
        };
        let Some(s) = &mut self.sidecar else { return };
        s.body.pauses.push(castwright_core::clips::Pause {
            at_ms,
            for_ms: len / 1_000_000,
        });
        write_sidecar(s);
    }
}

/// What happens to an audio buffer of a recording of the stream.
#[derive(Debug, PartialEq)]
pub(crate) enum Fate {
    /// Into the file, moved back this much.
    Keep(u64),
    Drop,
    /// Not decided until the video gets that far.
    Hold,
}

/// A recording's pause control, shared by the engine, the recording unit and its feeder.
#[derive(Clone, Default)]
pub struct RecordPause(Arc<Mutex<State>>);

impl RecordPause {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pause. `false` when it was paused already.
    pub fn pause(&self) -> bool {
        let mut s = self.lock();
        if s.paused {
            return false;
        }
        s.paused = true;
        if let Some(now) = s.clock.as_ref().and_then(|p| p.current_running_time()) {
            s.open_at(now.nseconds());
        }
        true
    }

    /// Resume. `false` when it wasn't paused.
    pub fn resume(&self) -> bool {
        let mut s = self.lock();
        if !s.paused {
            return false;
        }
        s.paused = false;
        if let Some(now) = s.clock.as_ref().and_then(|p| p.current_running_time()) {
            s.close_at(now.nseconds());
        }
        true
    }

    pub fn paused(&self) -> bool {
        self.lock().paused
    }

    /// A new recording started: a fresh cut list, and its sidecar. `clock` is its pipeline when
    /// it has its own encode. Paused already (a restart while paused), it stays paused.
    pub(crate) fn begin(
        &self,
        clock: Option<gst::Pipeline>,
        sidecar: PathBuf,
        body: castwright_core::clips::Sidecar,
    ) {
        let mut s = self.lock();
        s.cuts = Cuts::default();
        s.open_wall = None;
        s.horizon = 0;
        s.sidecar = Some(SidecarAt {
            path: sidecar,
            body,
        });
        if s.paused && clock.is_some() {
            s.open_at(0);
        }
        s.clock = clock;
    }

    /// The recording stopped.
    pub(crate) fn end(&self) {
        let mut s = self.lock();
        s.clock = None;
        s.sidecar = None;
    }

    /// Where a buffer at running time `t` goes: moved back this much, or dropped.
    fn shift(&self, t: u64) -> Option<u64> {
        self.lock().cuts.shift(t)
    }

    /// A recording of the stream's video at `t` (`key`: a keyframe): opens the cut at the
    /// first frame after a pause, closes it at the first keyframe after a resume.
    pub(crate) fn video(&self, t: u64, key: bool) -> Option<u64> {
        let mut s = self.lock();
        s.horizon = s.horizon.max(t);
        match (s.paused, s.cuts.open.is_some()) {
            (true, false) => s.open_at(t),
            (false, true) if key => s.close_at(t),
            _ => {}
        }
        s.cuts.shift(t)
    }

    /// A recording of the stream's audio at `t`. While a cut is open, or about to be, audio
    /// past what the video has decided waits.
    pub(crate) fn audio(&self, t: u64) -> Fate {
        let s = self.lock();
        match s.cuts.open {
            // In the open cut: dropped once the video is past it (so it's before the resume).
            Some(from) if t >= from => {
                if t < s.horizon {
                    Fate::Drop
                } else {
                    Fate::Hold
                }
            }
            None if s.paused && t >= s.horizon => Fate::Hold,
            _ => s.cuts.shift(t).map_or(Fate::Drop, Fate::Keep),
        }
    }
}

/// Audio of a recording of the stream that waits for the video, oldest first.
#[derive(Default)]
pub(crate) struct Held {
    queue: VecDeque<gst::Buffer>,
}

/// More held than this (a few seconds of AAC) means the video stopped: the oldest go.
const MAX_HELD: usize = 400;

impl Held {
    /// Take `buf` (at `t`), and hand back, in order, what can go into the file now with how
    /// far each moves back.
    pub(crate) fn offer(
        &mut self,
        pause: &RecordPause,
        buf: Option<gst::Buffer>,
    ) -> Vec<(gst::Buffer, u64)> {
        if let Some(b) = buf {
            self.queue.push_back(b);
        }
        while self.queue.len() > MAX_HELD {
            self.queue.pop_front();
        }
        let mut out = Vec::new();
        while let Some(front) = self.queue.front() {
            let t = front.pts().map_or(0, gst::ClockTime::nseconds);
            match pause.audio(t) {
                Fate::Hold => break,
                Fate::Drop => {
                    self.queue.pop_front();
                }
                Fate::Keep(by) => {
                    let b = self.queue.pop_front().expect("front exists");
                    out.push((b, by));
                }
            }
        }
        out
    }
}

/// Drop what falls in a cut and move the rest back, on `pad` of a recording with its own
/// encode. Timestamps are read as running time. A buffer that would land before the last
/// one let through (`by_start`: start before start; else it would start more than
/// [`OVERLAP_NS`] before the last one ended) is dropped too: at a cut's edges, a buffer half
/// in it can't be half kept.
pub(crate) fn gate(pad: &gst::Pad, pause: RecordPause, by_start: bool) {
    // The last buffer let through: its start, and its end.
    let last = Arc::new((AtomicU64::new(u64::MAX), AtomicU64::new(0)));
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(pts) = buf.pts() else {
            return gst::PadProbeReturn::Ok;
        };
        let run = pad
            .sticky_event::<gst::event::Segment>(0)
            .and_then(|e| {
                e.segment()
                    .downcast_ref::<gst::ClockTime>()
                    .and_then(|s| s.to_running_time(pts))
            })
            .unwrap_or(pts);
        let Some(by) = pause.shift(run.nseconds()) else {
            return gst::PadProbeReturn::Drop;
        };
        let out = run.nseconds().saturating_sub(by);
        let (start, end) = (&last.0, &last.1);
        let prev = start.load(Ordering::Relaxed);
        let early = if by_start {
            prev != u64::MAX && out <= prev
        } else {
            prev != u64::MAX && out + OVERLAP_NS < end.load(Ordering::Relaxed)
        };
        if early {
            return gst::PadProbeReturn::Drop;
        }
        start.store(out, Ordering::Relaxed);
        end.store(
            out + buf.duration().map_or(0, gst::ClockTime::nseconds),
            Ordering::Relaxed,
        );
        if by > 0 {
            let b = buf.make_mut();
            let by = gst::ClockTime::from_nseconds(by);
            b.set_pts(pts.checked_sub(by));
            if let Some(dts) = b.dts() {
                b.set_dts(dts.checked_sub(by));
            }
        }
        gst::PadProbeReturn::Ok
    });
}

/// How far an audio buffer may start before the last one ended and still go in: about one
/// buffer from `interaudiosrc`.
const OVERLAP_NS: u64 = 30_000_000;

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The sidecar as it stands. One that can't be written costs clips their place, not the
/// recording.
pub(crate) fn write_sidecar_at(path: &std::path::Path, body: &castwright_core::clips::Sidecar) {
    let body = serde_json::to_vec(body).expect("a sidecar always serializes");
    if let Err(e) = std::fs::write(path, body) {
        tracing::warn!("recording: couldn't write {}: {e}", path.display());
    }
}

fn write_sidecar(s: &SidecarAt) {
    write_sidecar_at(&s.path, &s.body);
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn cuts_drop_their_stretch_and_move_the_rest_back() {
        let mut c = Cuts::default();
        assert_eq!(c.shift(5 * S), Some(0));
        c.open_at(2 * S);
        c.open_at(3 * S); // a second pause while paused changes nothing
        assert_eq!(c.shift(S), Some(0));
        assert_eq!(c.shift(2 * S), None);
        assert_eq!(c.shift(100 * S), None);
        assert_eq!(c.close_at(5 * S), Some(3 * S));
        assert_eq!(c.close_at(6 * S), None);
        assert_eq!(c.shift(4 * S), None);
        assert_eq!(c.shift(5 * S), Some(3 * S));
        c.open_at(8 * S);
        c.close_at(9 * S);
        assert_eq!(c.shift(7 * S), Some(3 * S));
        assert_eq!(c.shift(8 * S + 1), None);
        assert_eq!(c.shift(10 * S), Some(4 * S));
    }

    fn at(t: u64) -> gst::Buffer {
        let mut b = gst::Buffer::new();
        b.get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_nseconds(t));
        b
    }

    fn times(v: &[(gst::Buffer, u64)]) -> Vec<(u64, u64)> {
        v.iter()
            .map(|(b, by)| (b.pts().unwrap().nseconds(), *by))
            .collect()
    }

    #[test]
    fn a_recording_of_the_stream_cuts_on_video_and_holds_audio_ahead_of_it() {
        gst::init().unwrap();
        let p = RecordPause::default();
        let mut held = Held::default();
        assert_eq!(p.video(0, true), Some(0));
        assert_eq!(times(&held.offer(&p, Some(at(S / 10)))), [(S / 10, 0)]);
        // Paused: audio ahead of the video waits for it, and the next frame opens the cut.
        assert!(p.pause());
        assert!(!p.pause());
        assert!(held.offer(&p, Some(at(S / 2 + S / 10))).is_empty());
        assert_eq!(p.video(S / 2, false), None);
        assert!(
            held.offer(&p, None).is_empty(),
            "past the cut's start: waits"
        );
        assert_eq!(p.video(S, false), None);
        assert!(held.offer(&p, Some(at(S + S / 2))).is_empty());
        // Resumed: nothing changes until a keyframe, which closes the cut.
        assert!(p.resume());
        assert!(!p.resume());
        assert_eq!(p.video(2 * S, false), None);
        assert!(held.offer(&p, Some(at(3 * S))).is_empty());
        assert_eq!(p.video(S / 2 + 2 * S, true), Some(2 * S));
        // Audio from inside the cut is gone; from after its end, moved back with the video.
        assert_eq!(times(&held.offer(&p, None)), [(3 * S, 2 * S)]);
        assert_eq!(times(&held.offer(&p, Some(at(4 * S)))), [(4 * S, 2 * S)]);
        assert_eq!(p.video(4 * S, false), Some(2 * S));
    }
}
