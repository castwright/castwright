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
//!   continuous. Frames can be stamped a little ahead of the running time, so what already
//!   went by a gate when a press comes stays on the side it went: the cut starts after what
//!   went in, and ends after what was cut.
//! - **A recording of the stream: cut the encoded stream, by its timestamps.** The stream
//!   encoder isn't touched (forcing a keyframe there would cost the stream). A press is read
//!   off the stream encoder's running time, the base its buffers are stamped in, so a frame's
//!   side of the cut is decided by when it was drawn, not by when a busy encoder got it out
//!   (#803). The cut starts at the pause press and ends at the first keyframe stamped at or
//!   after the resume press: resuming takes up to one keyframe interval (2 s), and the sidecar
//!   counts that too. Audio that arrives ahead of the video waits until the video has decided
//!   which side of a cut it falls on. Its two ends go by the same clock: it starts at the
//!   stream's last keyframe before the start press (replayed by the hub, so it doesn't wait up
//!   to an interval for the next one), and a stop takes in what was drawn before the press.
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

/// A clock in a recording's running-time base, ns: `None` while it isn't running.
pub(crate) type RunningTime = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// How a recording reads the time of a press.
pub(crate) enum Cutter {
    /// Its own encode: its pipeline's running time, and a cut ends right at the resume.
    Own(RunningTime),
    /// A recording of the stream: the stream encoder's running time, and a cut ends at the
    /// first keyframe stamped at or after the resume.
    Stream(RunningTime),
}

#[derive(Default)]
struct State {
    /// What was asked for.
    paused: bool,
    cuts: Cuts,
    /// The running recording's clock. `None` while none runs.
    cutter: Option<Cutter>,
    /// The newest video timestamp a recording of the stream has seen.
    horizon: u64,
    /// A recording of the stream, resumed: the resume press, where the open cut waits for a
    /// keyframe stamped at or after it.
    resume_at: Option<u64>,
    /// When the open cut started, ms since the Unix epoch.
    open_wall: Option<u64>,
    sidecar: Option<SidecarAt>,
    /// A recording of the stream: its start press, in the stream's running time and in wall
    /// time, so the sidecar can say when its first keyframe was.
    begun: Option<(u64, u64)>,
    /// Its own encode: the newest timestamp its gates let through, and the newest they cut.
    /// Frames can be stamped a little ahead of the running time (a feeder that started late
    /// keeps that lead), so one stamped after a press can pass its gate before the press.
    passed: u64,
    cut: u64,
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

    /// A press, in the recording's running time: its own pipeline's, or the stream's. A
    /// recording of the stream whose encoder isn't running reads the newest frame it saw.
    fn now(&self) -> Option<u64> {
        match self.cutter.as_ref()? {
            Cutter::Own(clock) => clock(),
            Cutter::Stream(clock) => Some(clock().unwrap_or(self.horizon)),
        }
    }

    fn own(&self) -> bool {
        matches!(self.cutter, Some(Cutter::Own(_)))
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
        s.resume_at = None;
        if let Some(now) = s.now() {
            // What already went in stays in: the cut starts after it.
            let at = if s.own() { now.max(s.passed + 1) } else { now };
            s.open_at(at);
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
        match s.now() {
            // What was already cut stays cut, audio and video alike: the cut ends after it, so
            // the next frame lands right after the last one before the pause (#803).
            Some(now) if s.own() => {
                let at = now.max(s.cut + 1);
                s.close_at(at);
            }
            now => s.resume_at = now,
        }
        true
    }

    pub fn paused(&self) -> bool {
        self.lock().paused
    }

    /// A new recording started: a fresh cut list, and its sidecar. Paused already (a restart
    /// while paused), it stays paused, cut from its start.
    pub(crate) fn begin(
        &self,
        cutter: Cutter,
        sidecar: PathBuf,
        body: castwright_core::clips::Sidecar,
    ) {
        let mut s = self.lock();
        s.cuts = Cuts::default();
        s.open_wall = None;
        s.horizon = 0;
        s.resume_at = None;
        (s.passed, s.cut) = (0, 0);
        s.sidecar = Some(SidecarAt {
            path: sidecar,
            body,
        });
        s.begun = match &cutter {
            Cutter::Stream(clock) => clock().map(|t| (t, wall_ms())),
            Cutter::Own(_) => None,
        };
        s.cutter = Some(cutter);
        if s.paused {
            s.open_at(0);
        }
    }

    /// The recording stopped.
    pub(crate) fn end(&self) {
        let mut s = self.lock();
        s.cutter = None;
        s.sidecar = None;
        s.begun = None;
    }

    /// The press of a stop, for a recording of the stream: in the stream's running time, so its
    /// feeder can take in what was drawn before it. `None` when the stream isn't running.
    pub(crate) fn stream_now(&self) -> Option<u64> {
        match self.lock().cutter.as_ref()? {
            Cutter::Stream(clock) => clock(),
            Cutter::Own(_) => None,
        }
    }

    /// A recording of the stream starts at the keyframe stamped `t`: the sidecar's start moves
    /// to it, so clips find their moment in the file. It can be before the start press (the
    /// stream's last keyframe, replayed) or after it.
    pub(crate) fn started_at(&self, t: u64) {
        let mut s = self.lock();
        let Some((rt, wall)) = s.begun else { return };
        let Some(side) = &mut s.sidecar else { return };
        let ms = i128::from(wall) - (i128::from(rt) - i128::from(t)) / 1_000_000;
        side.body.started_ms = ms.max(0) as u64;
        write_sidecar(side);
    }

    /// Where a buffer of its own encode at running time `t` goes: moved back this much, or
    /// dropped. Each is noted, for where a press's cut starts and ends.
    fn gated(&self, t: u64) -> Option<u64> {
        let mut s = self.lock();
        let by = s.cuts.shift(t);
        if by.is_some() {
            s.passed = s.passed.max(t);
        } else {
            s.cut = s.cut.max(t);
        }
        by
    }

    /// A recording of the stream's video at `t` (`key`: a keyframe). The cut opened at the
    /// pause press; it closes at the first keyframe stamped at or after the resume press.
    pub(crate) fn video(&self, t: u64, key: bool) -> Option<u64> {
        let mut s = self.lock();
        s.horizon = s.horizon.max(t);
        if key && s.cuts.open.is_some() && s.resume_at.is_some_and(|r| t >= r) {
            s.resume_at = None;
            s.close_at(t);
        }
        s.cuts.shift(t)
    }

    /// A recording of the stream's audio at `t`. In the open cut it's dropped once it's sure to
    /// be before the cut's end: while still paused (the resume is still to come, and audio is
    /// never stamped ahead of now), before the resume press, or before what the video has
    /// passed without a keyframe closing the cut. Otherwise it waits for the video.
    pub(crate) fn audio(&self, t: u64) -> Fate {
        let s = self.lock();
        match s.cuts.open {
            Some(from) if t >= from => {
                if s.paused || s.resume_at.is_some_and(|r| t < r) || t < s.horizon {
                    Fate::Drop
                } else {
                    Fate::Hold
                }
            }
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
        let Some(by) = pause.gated(run.nseconds()) else {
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

    /// A recording of the stream, its encoder's running time set by hand, and its sidecar.
    fn stream(name: &str) -> (RecordPause, Arc<AtomicU64>, PathBuf) {
        recording(name, false)
    }

    /// A recording, of the stream or with its own encode, its running time set by hand.
    fn recording(name: &str, own: bool) -> (RecordPause, Arc<AtomicU64>, PathBuf) {
        gst::init().unwrap();
        let clock = Arc::new(AtomicU64::new(0));
        let c = clock.clone();
        let p = RecordPause::default();
        let path = std::env::temp_dir().join(format!(
            "cw-record-pause-{}-{name}.json",
            std::process::id()
        ));
        let clock_: RunningTime = Arc::new(move || Some(c.load(Ordering::Relaxed)));
        let cutter = if own {
            Cutter::Own(clock_)
        } else {
            Cutter::Stream(clock_)
        };
        p.begin(
            cutter,
            path.clone(),
            castwright_core::clips::Sidecar::default(),
        );
        (p, clock, path)
    }

    /// Its own encode, frames stamped ahead of the running time: a feeder that started late
    /// keeps that lead, and under load it varies. Here the frames come on time at the pause,
    /// and 0.25 s ahead at the resume: the two after the resume press were cut before it. Cut
    /// at the press, the splice lost them, a step of three frames (#803, on CI's macOS runner).
    #[test]
    fn its_own_encode_cuts_what_went_by_before_a_press_on_the_same_side() {
        let (p, clock, path) = recording("own", true);
        let at = |ms: u64| ms * MS;
        clock.store(at(2400), Ordering::Relaxed);
        assert_eq!(p.gated(at(2400)), Some(0));
        clock.store(at(2450), Ordering::Relaxed);
        assert!(p.pause());
        for t in (2500..=4200).step_by(100) {
            assert_eq!(p.gated(at(t)), None, "{t}");
        }
        clock.store(at(4050), Ordering::Relaxed);
        assert!(p.resume());
        // The next frame lands right after the last one before the pause.
        let by = p.gated(at(4300)).unwrap();
        let step = at(4300) - by - at(2400);
        assert!(step < at(200), "a {} ms step at the splice", step / MS);
        // Audio from what was cut is cut too, wherever it arrives.
        assert_eq!(p.gated(at(4150)), None);
        assert_eq!(sidecar(&path).pauses[0].for_ms, 4200 - 2450);

        // And what went in ahead of a pause press stays in: the cut starts after it.
        clock.store(at(5000), Ordering::Relaxed);
        assert!(p.gated(at(5200)).is_some());
        assert!(p.pause());
        assert_eq!(p.gated(at(5100)), Some(by), "stamped before what went in");
        assert_eq!(p.gated(at(5300)), None);
        let _ = std::fs::remove_file(path);
    }

    fn sidecar(path: &std::path::Path) -> castwright_core::clips::Sidecar {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    const MS: u64 = 1_000_000;

    #[test]
    fn a_recording_of_the_stream_cuts_on_video_and_holds_audio_ahead_of_it() {
        let (p, clock, path) = stream("basic");
        let mut held = Held::default();
        assert_eq!(p.video(0, true), Some(0));
        assert_eq!(times(&held.offer(&p, Some(at(S / 10)))), [(S / 10, 0)]);
        // Paused at 0.5 s: the cut opens there.
        clock.store(S / 2, Ordering::Relaxed);
        assert!(p.pause());
        assert!(!p.pause());
        assert!(held.offer(&p, Some(at(S / 2 + S / 10))).is_empty());
        assert_eq!(p.video(S / 2, false), None);
        assert_eq!(p.video(S, false), None);
        assert!(held.offer(&p, Some(at(S + S / 2))).is_empty());
        // Resumed at 2 s: nothing changes until a keyframe stamped from then on, which closes it.
        clock.store(2 * S, Ordering::Relaxed);
        assert!(p.resume());
        assert!(!p.resume());
        assert_eq!(p.video(2 * S, false), None);
        assert!(
            held.offer(&p, Some(at(3 * S))).is_empty(),
            "waits for the video"
        );
        assert_eq!(p.video(S / 2 + 2 * S, true), Some(2 * S));
        // Audio from inside the cut is gone; from after its end, moved back with the video.
        assert_eq!(times(&held.offer(&p, None)), [(3 * S, 2 * S)]);
        assert_eq!(times(&held.offer(&p, Some(at(4 * S)))), [(4 * S, 2 * S)]);
        assert_eq!(p.video(4 * S, false), Some(2 * S));
        assert_eq!(sidecar(&path).pauses[0].for_ms, 2000);
        let _ = std::fs::remove_file(path);
    }

    /// #803: an encoder running behind. Frames come out 0.8 s after they were drawn, keyframes
    /// every 2 s. What decides a frame's side of a cut is its timestamp against the press, in
    /// the stream's running time: not whichever frame happens to come out next.
    #[test]
    fn a_recording_of_the_stream_cuts_by_timestamp_not_by_arrival() {
        const LAG: u64 = 800 * MS;
        let (p, clock, path) = stream("lag");
        let mut held = Held::default();
        let (mut video, mut audio) = (Vec::new(), Vec::new());
        // Pause pressed at 2.5 s, while frames from 1.7 s come out. Resume pressed at 4.3 s,
        // while 3.5 s comes out: the keyframe at 4 s comes out after it, but was drawn before
        // it, during the pause. The resume waits for the keyframe drawn at 6 s.
        for t in (0..8 * S).step_by(100 * MS as usize) {
            let now = t + LAG;
            clock.store(now, Ordering::Relaxed);
            if now == 2500 * MS {
                assert!(p.pause());
            }
            if now == 4300 * MS {
                assert!(p.resume());
            }
            if let Some(by) = p.video(t, t.is_multiple_of(2 * S)) {
                video.push((t, by));
            }
            // An audio buffer drawn with the frame comes out a little ahead of it.
            for (b, by) in held.offer(&p, Some(at(t + 10 * MS))) {
                audio.push((b.pts().unwrap().nseconds(), by));
            }
        }
        // Every frame drawn before the pause press is kept, none after it until the keyframe at
        // 6 s, which lands right where the pause was pressed.
        assert_eq!(video.iter().filter(|k| k.0 < 2500 * MS).count(), 25);
        assert!(
            video.iter().all(|k| k.0 < 2500 * MS || k.0 >= 6 * S),
            "{video:?}"
        );
        assert_eq!(
            video.iter().find(|k| k.0 >= 6 * S),
            Some(&(6 * S, 3500 * MS))
        );
        assert_eq!(video.last(), Some(&(7900 * MS, 3500 * MS)));
        // The audio follows the same rule, with the same shift.
        assert!(
            audio
                .iter()
                .all(|k| k.0 < 2500 * MS && k.1 == 0 || k.0 >= 6 * S && k.1 == 3500 * MS),
            "{audio:?}"
        );
        assert_eq!(audio.iter().filter(|k| k.0 < 2500 * MS).count(), 25);
        assert_eq!(audio.iter().filter(|k| k.0 >= 6 * S).count(), 20);
        // The sidecar's pause is what was cut: from the press to the keyframe.
        let s = sidecar(&path);
        assert_eq!(s.pauses.len(), 1);
        assert_eq!(s.pauses[0].for_ms, 3500);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_recording_of_the_stream_paused_twice_before_its_keyframe_cuts_once() {
        let (p, clock, path) = stream("twice");
        assert_eq!(p.video(0, true), Some(0));
        clock.store(S, Ordering::Relaxed);
        p.pause();
        clock.store(2 * S + S / 2, Ordering::Relaxed);
        p.resume();
        assert_eq!(p.video(2 * S, true), None, "drawn before the resume");
        clock.store(3 * S, Ordering::Relaxed);
        p.pause();
        assert_eq!(p.video(4 * S, true), None, "paused again");
        clock.store(5 * S, Ordering::Relaxed);
        p.resume();
        assert_eq!(p.video(5 * S + S / 2, false), None);
        assert_eq!(p.video(6 * S, true), Some(5 * S));
        let s = sidecar(&path);
        assert_eq!(s.pauses.len(), 1);
        assert_eq!(s.pauses[0].for_ms, 5000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_recording_of_the_stream_dates_its_sidecar_from_its_first_keyframe() {
        let (p, clock, path) = stream("start-late");
        clock.store(5 * S, Ordering::Relaxed);
        p.begin(
            Cutter::Stream({
                let c = clock.clone();
                Arc::new(move || Some(c.load(Ordering::Relaxed)))
            }),
            path.clone(),
            castwright_core::clips::Sidecar {
                started_ms: 10_000_000,
                pauses: vec![],
            },
        );
        let wall = wall_ms();
        // Its first keyframe, replayed, was drawn 1.5 s before the start press.
        p.started_at(3 * S + S / 2);
        let s = sidecar(&path).started_ms;
        assert!(
            s + 1500 >= wall.saturating_sub(50) && s + 1500 <= wall + 50,
            "{s} vs {wall}"
        );
        let _ = std::fs::remove_file(path);
    }
}
