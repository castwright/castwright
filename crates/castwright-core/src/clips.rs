// SPDX-License-Identifier: AGPL-3.0-or-later
//! Clips around stream markers (#687): after the stream, a cut of the local recording around
//! each marker, and optionally a vertical (1080×1920) version built from regions of the frame
//! stacked top to bottom.
//!
//! No GStreamer here. This module decides *what* to cut — which recording file, from where to
//! where, which scene was on program, how the vertical regions fit — and keeps the clips'
//! index and review decisions. The rendering is a [`Renderer`]: the engine's is GStreamer
//! (`castwright_media::clips`), the tests' a fake.
//!
//! Rules:
//! - **A clip is a window of wall time**: `[at_ms - before, at_ms + after]` around the
//!   marker. The recording's own clock is mapped onto wall time through the sidecar a
//!   recording writes when it starts (`castwright-<started>.json`, `started_ms`); a recording
//!   without one (older engines) starts at its first file's modification time minus its
//!   length. A recording's hour-long files lie end to end from there, except where it was
//!   paused (#71): the sidecar lists each pause, and the recording's clock skips that much
//!   wall time there.
//! - **A clip runs on across a recording's files.** A recording is split into hour-long files
//!   that lie end to end, so a window past the end of one file goes on into the next, and the
//!   clip is cut from both and joined. Only footage that's really there is joined: a window
//!   that runs into a gap — a pause, or a recording that stopped and a new one that started
//!   (stopped by hand, or restarted after a failure) — is cut short at it, and the clip says
//!   `clamped`. Bridging a gap would make the clip's own clock disagree with `covers`, which
//!   is one span of wall time that trims are mapped back onto.
//! - **The vertical crop never stretches.** Each region gets a slot of the output's height in
//!   proportion to its own height at the output's width; a region whose shape doesn't match
//!   its slot is cropped around its centre to fit.
//! - **Nothing uploads.** A clip's review decision (keep, trim with new in/out points, drop)
//!   is saved in the stream's `clips.json`, next to the clip files, and that's all.
//! - **A kept trim gets its own file**, landscape and vertical when the clip has both, cut
//!   again from the recording so it's encoded once, not twice. Only when the recording can't
//!   hold the trim any more (moved, deleted) is the cut clip re-encoded instead. A trim's
//!   render goes queued → rendering → ready or failed ([`TrimRender`]); a new trim replaces
//!   the old files only once its own are whole (`.part` then rename), and keep or drop
//!   removes them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::markers::Marker;
use crate::model::Id;
use crate::recap::Mark;

/// Seconds of recording before a marker, unless `[clips] before_s` says otherwise: a marker
/// is dropped after the moment, so most of the clip comes before it.
pub const DEFAULT_BEFORE_S: u32 = 30;

/// Seconds after a marker, unless `[clips] after_s` says otherwise.
pub const DEFAULT_AFTER_S: u32 = 15;

/// The most either side may be, in seconds.
pub const MAX_SIDE_S: u32 = 300;

/// Seconds between a stream's end and its clips being cut, unless `[clips] auto_delay_s`
/// says otherwise.
pub const DEFAULT_AUTO_DELAY_S: u32 = 120;

/// The longest `auto_delay_s`, in seconds.
pub const MAX_AUTO_DELAY_S: u32 = 3600;

/// The vertical clip's size: 9:16 at 1080 wide, what Shorts, Reels and TikTok take.
pub const VERTICAL: (u32, u32) = (1080, 1920);

/// The most regions a vertical layout stacks.
pub const MAX_REGIONS: usize = 4;

/// A clip shorter than this (after clamping to the recording) isn't cut.
pub const MIN_CLIP_MS: u64 = 1000;

/// The clips' index in each stream's folder.
pub const INDEX: &str = "clips.json";

/// `[clips]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipsConfig {
    /// Seconds before each marker (default [`DEFAULT_BEFORE_S`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_s: Option<u32>,
    /// Seconds after each marker (default [`DEFAULT_AFTER_S`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_s: Option<u32>,
    /// Whether clips are cut by themselves when a stream ends. Default on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    /// Seconds to wait after a stream ends before cutting by itself (default
    /// [`DEFAULT_AUTO_DELAY_S`]): a restart or a dropped stream that comes back inside it
    /// skips the cut, and the next stream end cuts what's still missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_delay_s: Option<u32>,
    /// Where clips go: one folder per stream inside. Default: `clips` in the first recording
    /// output's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Vertical layouts, one per scene, plus at most one without a scene for every other
    /// scene. None: no vertical clips.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vertical: Vec<VerticalLayout>,
}

/// `[[clips.vertical]]`: regions of the frame stacked top to bottom into a 1080×1920 clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerticalLayout {
    /// The scene this layout is for. Absent: every scene without a layout of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    /// Top first. In canvas pixels (`[canvas]`'s width and height), whatever size the
    /// recording was encoded at.
    pub regions: Vec<Region>,
}

/// A rectangle of the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl ClipsConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn before_ms(&self) -> u64 {
        u64::from(self.before_s.unwrap_or(DEFAULT_BEFORE_S)) * 1000
    }

    pub fn after_ms(&self) -> u64 {
        u64::from(self.after_s.unwrap_or(DEFAULT_AFTER_S)) * 1000
    }

    pub fn auto_enabled(&self) -> bool {
        self.auto.unwrap_or(true)
    }

    pub fn auto_delay(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.auto_delay_s.unwrap_or(DEFAULT_AUTO_DELAY_S)))
    }

    /// The layout for `scene`: its own, else the one without a scene.
    pub fn layout_for(&self, scene: Option<&str>) -> Option<&VerticalLayout> {
        scene
            .and_then(|s| {
                self.vertical
                    .iter()
                    .find(|l| l.scene.as_ref().is_some_and(|id| id.as_str() == s))
            })
            .or_else(|| self.vertical.iter().find(|l| l.scene.is_none()))
    }

    /// Everything wrong with `[clips]`, each said in full, against the canvas size and the
    /// config's scene ids.
    pub fn problems(&self, canvas: (u32, u32), scenes: &[&Id]) -> Vec<String> {
        let mut out = Vec::new();
        for (key, v) in [("before_s", self.before_s), ("after_s", self.after_s)] {
            if v.is_some_and(|v| v > MAX_SIDE_S) {
                out.push(format!("[clips] {key} is at most {MAX_SIDE_S} seconds"));
            }
        }
        if self.auto_delay_s.is_some_and(|d| d > MAX_AUTO_DELAY_S) {
            out.push(format!(
                "[clips] auto_delay_s is at most {MAX_AUTO_DELAY_S} seconds"
            ));
        }
        if self.before_ms() + self.after_ms() < MIN_CLIP_MS {
            out.push("[clips] before_s and after_s can't both be 0".into());
        }
        if self.dir.as_ref().is_some_and(|d| d.as_os_str().is_empty()) {
            out.push("[clips] dir is empty; leave it out for the default".into());
        }
        let mut seen: Vec<Option<&str>> = Vec::new();
        for (i, l) in self.vertical.iter().enumerate() {
            let name = match &l.scene {
                Some(s) => format!("[[clips.vertical]] for scene `{s}`"),
                None => "[[clips.vertical]] without a scene".to_string(),
            };
            let key = l.scene.as_ref().map(Id::as_str);
            if seen.contains(&key) {
                out.push(match key {
                    Some(s) => format!("scene `{s}` has more than one [[clips.vertical]]"),
                    None => "only one [[clips.vertical]] may leave out `scene`".into(),
                });
            }
            seen.push(key);
            if let Some(s) = &l.scene
                && !scenes.contains(&s)
            {
                out.push(format!("{name} names unknown scene `{s}`"));
            }
            if l.regions.is_empty() || l.regions.len() > MAX_REGIONS {
                out.push(format!("{name} needs 1 to {MAX_REGIONS} regions"));
            }
            for (j, r) in l.regions.iter().enumerate() {
                let what = format!("{name} region {} (layout {})", j + 1, i + 1);
                if r.w == 0 || r.h == 0 {
                    out.push(format!("{what} has a zero width or height"));
                } else if r.w < 16 || r.h < 16 {
                    out.push(format!("{what} is smaller than 16×16"));
                }
                if u64::from(r.x) + u64::from(r.w) > u64::from(canvas.0)
                    || u64::from(r.y) + u64::from(r.h) > u64::from(canvas.1)
                {
                    out.push(format!(
                        "{what} runs off the {}×{} canvas",
                        canvas.0, canvas.1
                    ));
                }
            }
        }
        out
    }
}

/// A span of wall time, ms since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub from_ms: u64,
    pub to_ms: u64,
}

impl Window {
    /// `before_ms` before `at_ms` to `after_ms` after it.
    pub fn around(at_ms: u64, before_ms: u64, after_ms: u64) -> Self {
        Self {
            from_ms: at_ms.saturating_sub(before_ms),
            to_ms: at_ms.saturating_add(after_ms),
        }
    }

    pub fn len_ms(&self) -> u64 {
        self.to_ms.saturating_sub(self.from_ms)
    }
}

// ---------- recordings ----------

/// One recording file laid on wall time, or the part of one between two pauses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub path: PathBuf,
    pub start_ms: u64,
    pub duration_ms: u64,
    /// Where in the file it starts: 0, except for the part of a file after a pause.
    pub offset_ms: u64,
}

impl Segment {
    pub fn end_ms(&self) -> u64 {
        self.start_ms + self.duration_ms
    }
}

/// What a recording writes beside its files when it starts: `<prefix>.json`. Rewritten as
/// each pause ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sidecar {
    /// When the recording started, ms since the Unix epoch.
    pub started_ms: u64,
    /// The pauses that ended, in order (#71). A pause still running when the recording
    /// stopped isn't listed: nothing was recorded after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pauses: Vec<Pause>,
}

/// A stretch of wall time a recording was paused for, so its files don't hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// When the pause started, ms since the Unix epoch.
    pub at_ms: u64,
    /// How long it lasted.
    pub for_ms: u64,
}

/// The sidecar's file name for a recording whose files start with `prefix`
/// (`castwright-20261220-193000`).
pub fn sidecar_name(prefix: &str) -> String {
    format!("{prefix}.json")
}

/// A recording file's name, `castwright-<YYYYmmdd-HHMMSS>-<NNN>.mkv`, as its recording's prefix
/// and the file's number in it. `None` for anything else.
pub fn parse_recording_name(name: &str) -> Option<(&str, u32)> {
    let stem = name.strip_suffix(".mkv")?;
    let (prefix, n) = stem.rsplit_once('-')?;
    if !prefix.starts_with("castwright-") || n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((prefix, n.parse().ok()?))
}

/// A recording's files end to end from `start_ms`, in the order given.
pub fn lay_out(start_ms: u64, files: &[(PathBuf, u64)]) -> Vec<Segment> {
    lay_out_paused(start_ms, files, &[])
}

/// [`lay_out`] for a recording that was paused: the recording's clock stops for each pause,
/// so a file a pause falls in is split in two around it, and everything after moves later.
pub fn lay_out_paused(start_ms: u64, files: &[(PathBuf, u64)], pauses: &[Pause]) -> Vec<Segment> {
    // Each pause as (recording time it falls at, length), in order.
    let mut skips = Vec::new();
    let mut paused = 0u64;
    for p in pauses {
        let at = p.at_ms.saturating_sub(start_ms).saturating_sub(paused);
        skips.push((at, p.for_ms));
        paused += p.for_ms;
    }
    let mut out = Vec::new();
    // Recording time where the file starts.
    let mut rec = 0u64;
    for (path, duration_ms) in files {
        let end = rec + duration_ms;
        let mut from = rec;
        while from < end {
            // Wall time already skipped before `from`, and the next pause inside this file.
            let before: u64 = skips
                .iter()
                .filter(|(at, _)| *at <= from)
                .map(|(_, l)| l)
                .sum();
            let next = skips
                .iter()
                .map(|(at, _)| *at)
                .find(|at| *at > from && *at < end);
            let to = next.unwrap_or(end);
            out.push(Segment {
                path: path.clone(),
                start_ms: start_ms + from + before,
                duration_ms: to - from,
                offset_ms: from - rec,
            });
            from = to;
        }
        rec = end;
    }
    out
}

/// A stretch of one recording file, from its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub source: PathBuf,
    pub in_ms: u64,
    pub out_ms: u64,
}

impl Piece {
    pub fn len_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }
}

/// Where to cut one clip: stretches of a recording's files, played end to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// In order; more than one when the window crosses from one file into the next.
    pub pieces: Vec<Piece>,
    /// The wall time it covers: as long as the pieces together, with nothing left out.
    pub covers: Window,
    /// Shorter than asked: the recording started late, ended early, or had a gap (a pause,
    /// a stop and start) inside the window.
    pub clamped: bool,
}

impl Cut {
    pub fn len_ms(&self) -> u64 {
        self.pieces.iter().map(Piece::len_ms).sum()
    }
}

/// The folder and recording a file belongs to: its name up to the last `-`
/// (`castwright-20261220-193000` for `castwright-20261220-193000-001.mkv`).
fn recording_of(path: &Path) -> (Option<&Path>, Option<&str>) {
    let stem = path.file_stem().and_then(|s| s.to_str());
    (
        path.parent(),
        stem.map(|s| s.rsplit_once('-').map_or(s, |(p, _)| p)),
    )
}

/// Whether `next` carries on straight from `prev`: the same recording, with no wall time
/// between them. One recording's files are laid end to end, so that's the next file; a
/// pause or a different recording leaves a gap, or comes from somewhere else.
fn carries_on(prev: &Segment, next: &Segment) -> bool {
    next.start_ms == prev.end_ms() && recording_of(&prev.path) == recording_of(&next.path)
}

/// Where in `segments` to cut `window` around a marker at `at_ms`: the run of files holding
/// the marker, else the run that overlaps the window most. A run is files that carry on
/// one from the next with nothing missing between ([`carries_on`]); the cut takes as much
/// of the window as its run holds. `None` when no run holds at least [`MIN_CLIP_MS`] of it.
pub fn locate(segments: &[Segment], window: Window, at_ms: u64) -> Option<Cut> {
    let mut runs: Vec<Vec<&Segment>> = Vec::new();
    let mut sorted: Vec<&Segment> = segments.iter().collect();
    sorted.sort_by_key(|s| s.start_ms);
    for s in sorted {
        match runs
            .iter_mut()
            .find(|r| r.last().is_some_and(|p| carries_on(p, s)))
        {
            Some(r) => r.push(s),
            None => runs.push(vec![s]),
        }
    }
    let span = |r: &[&Segment]| (r[0].start_ms, r[r.len() - 1].end_ms());
    let overlap = |r: &[&Segment]| {
        let (start, end) = span(r);
        window
            .to_ms
            .min(end)
            .saturating_sub(window.from_ms.max(start))
    };
    let run = runs
        .iter()
        .find(|r| {
            let (start, end) = span(r);
            (start..end).contains(&at_ms) && overlap(r) >= MIN_CLIP_MS
        })
        .or_else(|| {
            runs.iter()
                .filter(|r| overlap(r) >= MIN_CLIP_MS)
                .max_by_key(|r| overlap(r))
        })?;
    let (start, end) = span(run);
    let from = window.from_ms.max(start);
    let to = window.to_ms.min(end);
    let mut pieces: Vec<Piece> = Vec::new();
    for s in run {
        let (a, b) = (from.max(s.start_ms), to.min(s.end_ms()));
        if a >= b {
            continue;
        }
        let piece = Piece {
            source: s.path.clone(),
            in_ms: a - s.start_ms + s.offset_ms,
            out_ms: b - s.start_ms + s.offset_ms,
        };
        // Two parts of one file back to back (a pause that lasted no time) are one piece.
        match pieces.last_mut() {
            Some(p) if p.source == piece.source && p.out_ms == piece.in_ms => {
                p.out_ms = piece.out_ms
            }
            _ => pieces.push(piece),
        }
    }
    Some(Cut {
        pieces,
        covers: Window {
            from_ms: from,
            to_ms: to,
        },
        clamped: from != window.from_ms || to != window.to_ms,
    })
}

/// The scene on program at `at_ms`, from a stream's timeline.
pub fn scene_at(marks: &[Mark], at_ms: u64) -> Option<String> {
    let mut scene = None;
    for m in marks {
        match m {
            Mark::Live { at_ms: t, scene: s } if *t <= at_ms => {
                if s.is_some() {
                    scene = s.clone();
                }
            }
            Mark::Scene {
                at_ms: t, scene: s, ..
            } if *t <= at_ms => scene = Some(s.clone()),
            _ => {}
        }
    }
    scene
}

// ---------- the vertical crop ----------

/// A rectangle in source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// One region's part of the vertical clip: what to crop from the source and where it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    /// In the recording's own pixels.
    pub crop: Rect,
    /// Its slot in the output, full width.
    pub out_y: u32,
    pub out_h: u32,
}

fn even(v: f64) -> u32 {
    ((v / 2.0).round() as u32 * 2).max(2)
}

/// How `regions` (canvas pixels) of a `source`-sized recording fill an `out`-sized frame,
/// stacked top to bottom. Each slot's height is in proportion to the region's height at the
/// output's width; slots fill the output exactly (the last takes the rounding). A region
/// whose shape doesn't match its slot is cropped around its centre. Sizes stay even, which
/// every encoder wants.
pub fn place(
    regions: &[Region],
    canvas: (u32, u32),
    source: (u32, u32),
    out: (u32, u32),
) -> Vec<Placement> {
    if regions.is_empty() || canvas.0 == 0 || canvas.1 == 0 {
        return Vec::new();
    }
    let sx = f64::from(source.0) / f64::from(canvas.0);
    let sy = f64::from(source.1) / f64::from(canvas.1);
    // Each region in source pixels, kept inside the frame.
    let scaled: Vec<(f64, f64, f64, f64)> = regions
        .iter()
        .map(|r| {
            let x = (f64::from(r.x) * sx)
                .min(f64::from(source.0) - 2.0)
                .max(0.0);
            let y = (f64::from(r.y) * sy)
                .min(f64::from(source.1) - 2.0)
                .max(0.0);
            let w = (f64::from(r.w) * sx).min(f64::from(source.0) - x).max(2.0);
            let h = (f64::from(r.h) * sy).min(f64::from(source.1) - y).max(2.0);
            (x, y, w, h)
        })
        .collect();
    let natural: Vec<f64> = scaled
        .iter()
        .map(|(_, _, w, h)| f64::from(out.0) * h / w)
        .collect();
    let total: f64 = natural.iter().sum();
    let mut y = 0;
    let n = scaled.len();
    scaled
        .iter()
        .zip(&natural)
        .enumerate()
        .map(|(i, (&(x, ry, w, h), nat))| {
            let slot = if i + 1 == n {
                out.1.saturating_sub(y).max(2)
            } else {
                even(f64::from(out.1) * nat / total)
            };
            let aspect = f64::from(out.0) / f64::from(slot);
            // Crop to the slot's shape around the region's centre.
            let (cw, ch) = if w / h > aspect {
                (h * aspect, h)
            } else {
                (w, w / aspect)
            };
            let cw = even(cw).min(source.0);
            let ch = even(ch).min(source.1);
            let cx = (x + (w - f64::from(cw)) / 2.0).max(0.0);
            let cy = (ry + (h - f64::from(ch)) / 2.0).max(0.0);
            let cx = (cx.round() as u32).min(source.0 - cw);
            let cy = (cy.round() as u32).min(source.1 - ch);
            let p = Placement {
                crop: Rect {
                    x: cx,
                    y: cy,
                    w: cw,
                    h: ch,
                },
                out_y: y,
                out_h: slot,
            };
            y += slot;
            p
        })
        .collect()
}

// ---------- rendering ----------

/// What a recording file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
}

/// One file to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderJob {
    /// What to cut, joined end to end in order: one piece, or one per recording file the
    /// window crosses.
    pub pieces: Vec<Piece>,
    /// Where the clip goes (an `.mp4`).
    pub out: PathBuf,
    /// `None`: the frame as recorded. Some: a vertical clip of `size`.
    pub vertical: Option<Vertical>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vertical {
    pub size: (u32, u32),
    pub placements: Vec<Placement>,
}

impl RenderJob {
    /// How long the output is.
    pub fn len_ms(&self) -> u64 {
        self.pieces.iter().map(Piece::len_ms).sum()
    }
}

/// Reads and renders video. Blocks.
pub trait Renderer {
    fn probe(&self, path: &Path) -> Result<Probe, String>;
    /// Renders `job`, checking `stop` as it goes: once it says true, the render gives up
    /// promptly with an error (the stream went live, say).
    fn render(&self, job: &RenderJob, stop: &dyn Fn() -> bool) -> Result<(), String>;
    /// [`Renderer::render`], telling `progress` how many ms of the output are written as it
    /// goes. A renderer that can't tell just renders.
    fn render_with_progress(
        &self,
        job: &RenderJob,
        stop: &dyn Fn() -> bool,
        progress: &dyn Fn(u64),
    ) -> Result<(), String> {
        let _ = progress;
        self.render(job, stop)
    }
}

// ---------- clips and decisions ----------

/// What the review made of a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Keep,
    /// Keep `in_ms..out_ms` of it.
    Trim,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub action: Action,
    /// For a trim: from the clip's start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_ms: Option<u64>,
    /// When it was made, ms since the Unix epoch.
    pub at_ms: u64,
}

/// One marker's clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    /// The marker's id in its stream.
    pub marker: u64,
    /// When the marker was dropped (wall time) and how far into the stream.
    pub at_ms: u64,
    pub offset_ms: u64,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The scene on program when it was dropped, from the stream's timeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<String>,
    /// The wall time the clip covers; absent when there was nothing to cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covers: Option<Window>,
    /// The marker's own position in the clip, from its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_in_ms: Option<u64>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Shorter than `[clips]` asks: the recording didn't hold all of it — it started late,
    /// ended early, or paused or stopped inside the window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clamped: bool,
    /// The clip's file in the stream's folder, as recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The vertical clip's file, when the scene has a layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<String>,
    /// Why there's no clip (or no vertical one), in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The review's decision; absent until there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    /// A trim decision's own files and how their render stands; absent unless trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<TrimRender>,
    /// When it was cut, ms since the Unix epoch.
    pub cut_ms: u64,
}

/// Where a trim's render stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderState {
    /// Waiting its turn: for the stream to end, or for a cut or another render to finish.
    Queued,
    Rendering,
    /// `file` (and `vertical`, when the clip has one) are written.
    Ready,
    /// Nothing usable; `error` says why. Saving the trim again tries again.
    Failed,
}

/// What a trim's files were cut from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderFrom {
    /// The original recording: one encode, like the clip itself.
    Recording,
    /// The cut clip, re-encoded: the recording no longer holds the trim.
    Clip,
}

/// A trim decision rendered into its own files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimRender {
    pub state: RenderState,
    /// The trim this render is of, from the clip's start.
    pub in_ms: u64,
    pub out_ms: u64,
    /// The trimmed clip's file in the stream's folder, once ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The trimmed vertical clip's file, once ready, when the clip has a vertical one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<String>,
    /// Once ready: what the files were cut from. `clip` when either one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<RenderFrom>,
    /// Why it failed, or why a ready render has no vertical file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When `state` last changed, ms since the Unix epoch.
    pub at_ms: u64,
}

impl TrimRender {
    pub fn queued(in_ms: u64, out_ms: u64, now_ms: u64) -> Self {
        Self {
            state: RenderState::Queued,
            in_ms,
            out_ms,
            file: None,
            vertical: None,
            from: None,
            error: None,
            at_ms: now_ms,
        }
    }

    /// Whether this render is of the trim `in_ms..out_ms`.
    pub fn is_of(&self, in_ms: u64, out_ms: u64) -> bool {
        (self.in_ms, self.out_ms) == (in_ms, out_ms)
    }
}

/// Checks a review decision for `clip`: a trim needs `in_ms < out_ms`, at least
/// [`MIN_CLIP_MS`] apart, inside the clip; keep and drop take no points.
pub fn decide(
    clip: &Clip,
    action: Action,
    in_ms: Option<u64>,
    out_ms: Option<u64>,
    now_ms: u64,
) -> Result<Decision, String> {
    match action {
        Action::Keep | Action::Drop => {
            if in_ms.is_some() || out_ms.is_some() {
                return Err("only a trim takes in_ms and out_ms".into());
            }
        }
        Action::Trim => {
            if clip.file.is_none() {
                return Err("there's no clip to trim".into());
            }
            let i = in_ms.unwrap_or(0);
            let o = out_ms.unwrap_or(clip.duration_ms);
            if o > clip.duration_ms {
                return Err(format!(
                    "out_ms is past the clip's end ({} ms)",
                    clip.duration_ms
                ));
            }
            if o < i + MIN_CLIP_MS {
                return Err(format!(
                    "a trim keeps at least {} s: out_ms - in_ms ≥ {MIN_CLIP_MS}",
                    MIN_CLIP_MS / 1000
                ));
            }
            return Ok(Decision {
                action,
                in_ms: Some(i),
                out_ms: Some(o),
                at_ms: now_ms,
            });
        }
    }
    Ok(Decision {
        action,
        in_ms: None,
        out_ms: None,
        at_ms: now_ms,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> ClipError + '_ {
    move |source| ClipError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The clips on disk: `<dir>/<stream>/` holds a stream's clip files and its `clips.json`.
#[derive(Debug, Clone)]
pub struct ClipStore {
    dir: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    stream: u64,
    clips: Vec<Clip>,
}

impl ClipStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A stream's folder.
    pub fn stream_dir(&self, stream: u64) -> PathBuf {
        self.dir.join(stream.to_string())
    }

    /// The streams with clips, oldest first.
    pub fn streams(&self) -> Vec<u64> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<u64> = entries
            .filter_map(|e| {
                let e = e.ok()?;
                e.path().join(INDEX).is_file().then_some(())?;
                e.file_name().to_str()?.parse().ok()
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// A stream's clips, by marker. None yet is empty; an unreadable index is empty too.
    pub fn list(&self, stream: u64) -> Vec<Clip> {
        std::fs::read(self.stream_dir(stream).join(INDEX))
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
            .map(|i| i.clips)
            .unwrap_or_default()
    }

    /// Writes a stream's index whole, through a temporary file, so a crash leaves the old one.
    pub fn save(&self, stream: u64, clips: &[Clip]) -> Result<(), ClipError> {
        let dir = self.stream_dir(stream);
        std::fs::create_dir_all(&dir).map_err(io(&dir))?;
        let path = dir.join(INDEX);
        let tmp = dir.join(format!("{INDEX}.tmp"));
        let body = serde_json::to_vec_pretty(&Index {
            stream,
            clips: clips.to_vec(),
        })
        .expect("an index always serializes");
        std::fs::write(&tmp, body).map_err(io(&tmp))?;
        std::fs::rename(&tmp, &path).map_err(io(&path))
    }

    /// The path of `file` in `stream`'s folder, if it's a clip file the index names (so a
    /// request can't reach anything else).
    pub fn file(&self, stream: u64, file: &str) -> Option<PathBuf> {
        let known = self.list(stream).iter().any(|c| {
            let r = c.render.as_ref();
            c.file.as_deref() == Some(file)
                || c.vertical.as_deref() == Some(file)
                || r.and_then(|r| r.file.as_deref()) == Some(file)
                || r.and_then(|r| r.vertical.as_deref()) == Some(file)
        });
        (known && !file.contains(['/', '\\']) && !file.starts_with('.'))
            .then(|| self.stream_dir(stream).join(file))
    }
}

/// The clip files' names for marker `id`.
pub fn file_names(marker: u64) -> (String, String) {
    (
        format!("marker-{marker}.mp4"),
        format!("marker-{marker}-vertical.mp4"),
    )
}

/// The trimmed files' names for marker `id`.
pub fn trim_names(marker: u64) -> (String, String) {
    (
        format!("marker-{marker}-trim.mp4"),
        format!("marker-{marker}-vertical-trim.mp4"),
    )
}

// ---------- finding recordings ----------

fn mtime_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// The recordings in `dirs` that may hold some of `span`, laid on wall time. Only files that
/// could overlap are probed: a recording that ended (last written) before `span` or started
/// after it is skipped unread.
pub fn recordings(dirs: &[PathBuf], span: Window, r: &dyn Renderer) -> Vec<Segment> {
    let mut groups: BTreeMap<(PathBuf, String), Vec<(u32, PathBuf)>> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some((prefix, n)) = parse_recording_name(name) {
                groups
                    .entry((dir.clone(), prefix.to_string()))
                    .or_default()
                    .push((n, e.path()));
            }
        }
    }
    let mut out = Vec::new();
    for ((dir, prefix), mut files) in groups {
        files.sort();
        let sidecar = std::fs::read(dir.join(sidecar_name(&prefix)))
            .ok()
            .and_then(|b| serde_json::from_slice::<Sidecar>(&b).ok());
        let pauses = sidecar
            .as_ref()
            .map(|s| s.pauses.clone())
            .unwrap_or_default();
        let sidecar = sidecar.map(|s| s.started_ms);
        let last_written = files.last().and_then(|(_, p)| mtime_ms(p));
        if last_written.is_some_and(|t| t < span.from_ms) || sidecar.is_some_and(|t| t > span.to_ms)
        {
            continue;
        }
        let mut probed = Vec::new();
        for (_, path) in &files {
            match r.probe(path) {
                Ok(p) => probed.push((path.clone(), p.duration_ms)),
                // A file that won't open (still being written, cut off) ends the
                // recording there: the files after it can't be placed.
                Err(_) => break,
            }
        }
        let Some((first, first_ms)) = probed.first() else {
            continue;
        };
        let Some(start) = sidecar.or_else(|| mtime_ms(first).map(|t| t.saturating_sub(*first_ms)))
        else {
            continue;
        };
        out.extend(lay_out_paused(start, &probed, &pauses));
    }
    out.sort_by_key(|s| s.start_ms);
    out
}

// ---------- cutting a stream ----------

/// What [`cut_stream`] needs.
pub struct CutInputs<'a> {
    pub stream: u64,
    pub markers: &'a [Marker],
    /// The stream's timeline, for the scene at each marker.
    pub marks: &'a [Mark],
    pub config: &'a ClipsConfig,
    /// The canvas the vertical regions are in.
    pub canvas: (u32, u32),
    pub recording_dirs: &'a [PathBuf],
    pub store: &'a ClipStore,
    pub which: Which,
    pub now_ms: u64,
}

/// Which of a stream's markers to cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// Every one, again if already cut.
    All,
    /// Just this marker.
    One(u64),
    /// The ones without a clip in the index yet: what a stopped or skipped cut left.
    Missing,
}

/// What [`cut_stream`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutOutcome {
    /// The stream's index as it now stands.
    pub clips: Vec<Clip>,
    /// Clips cut (or cut again) this time.
    pub cut: usize,
    /// `stop` said so before every wanted clip was done. The clip it was on is left as it
    /// was (its half-rendered files removed); the ones before it are saved.
    pub stopped: bool,
}

/// Cuts a clip (and a vertical one, when the scene has a layout) around each of the stream's
/// markers that `which` picks, saves the index after each, and returns it. A clip already in
/// the index is cut again and keeps its decision. `progress` hears each clip as it's done.
/// `stop` is checked before each clip and during each render: once it's true the cut ends
/// with `stopped`, and the index holds only whole clips.
pub fn cut_stream(
    i: &CutInputs<'_>,
    r: &dyn Renderer,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&Clip),
) -> Result<CutOutcome, ClipError> {
    let mut clips = i.store.list(i.stream);
    let wanted: Vec<&Marker> = i
        .markers
        .iter()
        .filter(|m| match i.which {
            Which::All => true,
            Which::One(id) => m.id == id,
            Which::Missing => !clips.iter().any(|c| c.marker == m.id),
        })
        .collect();
    let mut outcome = CutOutcome {
        clips: Vec::new(),
        cut: 0,
        stopped: false,
    };
    if wanted.is_empty() {
        outcome.clips = clips;
        return Ok(outcome);
    }
    let (before, after) = (i.config.before_ms(), i.config.after_ms());
    let span = Window {
        from_ms: wanted
            .iter()
            .map(|m| m.at_ms.saturating_sub(before))
            .min()
            .unwrap_or(0),
        to_ms: wanted
            .iter()
            .map(|m| m.at_ms.saturating_add(after))
            .max()
            .unwrap_or(0),
    };
    let segments = recordings(i.recording_dirs, span, r);
    let dir = i.store.stream_dir(i.stream);
    std::fs::create_dir_all(&dir).map_err(io(&dir))?;
    for m in wanted {
        if stop() {
            outcome.stopped = true;
            break;
        }
        let previous = clips.iter().position(|c| c.marker == m.id);
        let Some(clip) = cut_one(i, m, &segments, &dir, r, stop) else {
            outcome.stopped = true;
            break;
        };
        let decision = previous.and_then(|p| clips[p].decision.clone());
        let clip = Clip {
            // The trim's points are from the clip's start: a new cut means a new render.
            render: trim_points(decision.as_ref()).map(|(a, b)| TrimRender::queued(a, b, i.now_ms)),
            decision,
            ..clip
        };
        match previous {
            Some(p) => clips[p] = clip.clone(),
            None => clips.push(clip.clone()),
        }
        clips.sort_by_key(|c| c.marker);
        i.store.save(i.stream, &clips)?;
        outcome.cut += 1;
        progress(&clip);
    }
    outcome.clips = clips;
    Ok(outcome)
}

/// One marker's clip. `None` when `stop` cut it short: nothing of it is left on disk.
fn cut_one(
    i: &CutInputs<'_>,
    m: &Marker,
    segments: &[Segment],
    dir: &Path,
    r: &dyn Renderer,
    stop: &dyn Fn() -> bool,
) -> Option<Clip> {
    let scene = scene_at(i.marks, m.at_ms);
    let mut clip = Clip {
        marker: m.id,
        at_ms: m.at_ms,
        offset_ms: m.offset_ms,
        by: m.by.clone(),
        note: m.note.clone(),
        scene: scene.clone(),
        covers: None,
        marker_in_ms: None,
        duration_ms: 0,
        clamped: false,
        file: None,
        vertical: None,
        error: None,
        decision: None,
        render: None,
        cut_ms: i.now_ms,
    };
    let window = Window::around(m.at_ms, i.config.before_ms(), i.config.after_ms());
    let Some(cut) = locate(segments, window, m.at_ms) else {
        clip.error = Some("no recording holds this moment".into());
        return Some(clip);
    };
    clip.covers = Some(cut.covers);
    clip.clamped = cut.clamped;
    clip.duration_ms = cut.len_ms();
    clip.marker_in_ms = Some(m.at_ms.saturating_sub(cut.covers.from_ms));
    let (name, vname) = file_names(m.id);
    let job = |out: &str, vertical: Option<Vertical>| RenderJob {
        pieces: cut.pieces.clone(),
        out: dir.join(part_name(out)),
        vertical,
    };
    // Both render into `.part` files and only take their names once both are done, so a
    // stop between them leaves the clip as it was.
    let flat = job(&name, None);
    if let Err(e) = render_part(r, &flat, stop, &|_| {}) {
        if stop() {
            return None;
        }
        clip.error = Some(format!("the clip didn't render: {e}"));
        return Some(clip);
    }
    let mut vertical_part = None;
    if let Some(layout) = i.config.layout_for(scene.as_deref()) {
        match r.probe(&cut.pieces[0].source) {
            Err(e) => clip.error = Some(format!("the vertical clip didn't render: {e}")),
            Ok(p) => {
                let v = job(
                    &vname,
                    Some(Vertical {
                        size: VERTICAL,
                        placements: place(&layout.regions, i.canvas, (p.width, p.height), VERTICAL),
                    }),
                );
                match render_part(r, &v, stop, &|_| {}) {
                    Ok(()) => vertical_part = Some(v.out),
                    Err(_) if stop() => {
                        let _ = std::fs::remove_file(&flat.out);
                        return None;
                    }
                    Err(e) => clip.error = Some(format!("the vertical clip didn't render: {e}")),
                }
            }
        }
    }
    let settle = |part: &Path, name: &str| std::fs::rename(part, dir.join(name));
    match settle(&flat.out, &name) {
        Ok(()) => clip.file = Some(name),
        Err(e) => clip.error = Some(format!("the clip didn't save: {e}")),
    }
    if let Some(part) = vertical_part {
        match settle(&part, &vname) {
            Ok(()) => clip.vertical = Some(vname),
            Err(e) => clip.error = Some(format!("the vertical clip didn't save: {e}")),
        }
    }
    Some(clip)
}

fn part_name(name: &str) -> String {
    format!("{name}.part")
}

/// Renders `job` (whose `out` is a `.part`), removing the part on failure.
fn render_part(
    r: &dyn Renderer,
    job: &RenderJob,
    stop: &dyn Fn() -> bool,
    progress: &dyn Fn(u64),
) -> Result<(), String> {
    let _ = std::fs::remove_file(&job.out);
    r.render_with_progress(job, stop, progress)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&job.out);
        })
}

// ---------- rendering a trim ----------

/// A decision's trim points, when it's a trim.
pub fn trim_points(d: Option<&Decision>) -> Option<(u64, u64)> {
    match d {
        Some(Decision {
            action: Action::Trim,
            in_ms: Some(a),
            out_ms: Some(b),
            ..
        }) => Some((*a, *b)),
        _ => None,
    }
}

/// Removes a clip's trimmed files from `dir`, whatever state its render is in.
fn remove_trim_files(dir: &Path, marker: u64) {
    let (a, b) = trim_names(marker);
    let _ = std::fs::remove_file(dir.join(&a));
    let _ = std::fs::remove_file(dir.join(&b));
}

/// Saves a review decision on `clip` (in `dir`, its stream's folder) and moves its trim
/// render along:
/// - a trim that's new, or different, or failed last time: queued;
/// - the same trim again, queued or rendering or ready: left alone;
/// - keep or drop: the trimmed files go, and so does the render.
pub fn apply_decision(dir: &Path, clip: &mut Clip, d: Decision) {
    match trim_points(Some(&d)) {
        Some((a, b)) => {
            let same = clip
                .render
                .as_ref()
                .is_some_and(|r| r.is_of(a, b) && r.state != RenderState::Failed);
            if !same {
                // The old files stay until the new ones replace them whole.
                clip.render = Some(TrimRender::queued(a, b, d.at_ms));
            }
        }
        None => {
            remove_trim_files(dir, clip.marker);
            clip.render = None;
        }
    }
    clip.decision = Some(d);
}

/// The first clip in `clips` with a trim to render: queued, or left rendering by an engine
/// that stopped mid-way.
pub fn next_trim(clips: &[Clip]) -> Option<u64> {
    clips
        .iter()
        .find(|c| {
            let Some((a, b)) = trim_points(c.decision.as_ref()) else {
                return false;
            };
            c.render.as_ref().is_some_and(|r| {
                r.is_of(a, b) && matches!(r.state, RenderState::Queued | RenderState::Rendering)
            })
        })
        .map(|c| c.marker)
}

/// What [`render_trim`] needs, besides the clip.
pub struct TrimInputs<'a> {
    pub config: &'a ClipsConfig,
    /// The canvas the vertical regions are in.
    pub canvas: (u32, u32),
    pub recording_dirs: &'a [PathBuf],
    /// The clip's stream folder.
    pub dir: &'a Path,
}

/// A trim rendered into `.part` files, for [`settle_trim`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimParts {
    pub in_ms: u64,
    pub out_ms: u64,
    pub flat: PathBuf,
    pub vertical: Option<PathBuf>,
    pub from: RenderFrom,
    /// Why there's no vertical part when the clip has a vertical version.
    pub error: Option<String>,
}

/// What [`render_trim`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trimmed {
    Parts(TrimParts),
    /// The trim `in_ms..out_ms` couldn't render.
    Failed {
        in_ms: u64,
        out_ms: u64,
        error: String,
    },
    /// `stop` said so; nothing of it is left on disk.
    Stopped {
        in_ms: u64,
        out_ms: u64,
    },
}

/// Renders `clip`'s trim (its render's points) into `.part` files beside the clip: cut again
/// from the recording when it still holds the whole trim (across its files, when the trim
/// crosses from one into the next), else re-encoded from the cut
/// clip. A vertical one too when the clip has one — from the recording through the scene's
/// layout as it stands, else from the vertical clip. `progress` hears 0–100 across both.
/// Touches nothing the index names: [`settle_trim`] puts the parts in place.
pub fn render_trim(
    i: &TrimInputs<'_>,
    clip: &Clip,
    r: &dyn Renderer,
    stop: &dyn Fn() -> bool,
    progress: &dyn Fn(u8),
) -> Trimmed {
    let Some((a, b)) = clip.render.as_ref().map(|t| (t.in_ms, t.out_ms)) else {
        return Trimmed::Failed {
            in_ms: 0,
            out_ms: 0,
            error: "there's no trim to render".into(),
        };
    };
    let failed = |error: String| Trimmed::Failed {
        in_ms: a,
        out_ms: b,
        error,
    };
    let (Some(file), Some(covers)) = (clip.file.as_deref(), clip.covers) else {
        return failed("there's no clip to trim".into());
    };
    if b > clip.duration_ms || b < a + MIN_CLIP_MS {
        return failed(format!(
            "the trim {a}..{b} ms doesn't fit the {} ms clip; trim it again",
            clip.duration_ms
        ));
    }
    if stop() {
        return Trimmed::Stopped {
            in_ms: a,
            out_ms: b,
        };
    }
    // The trim in wall time, and the recording that still holds all of it.
    let window = Window {
        from_ms: covers.from_ms + a,
        to_ms: covers.from_ms + b,
    };
    let cut = locate(
        &recordings(i.recording_dirs, window, r),
        window,
        window.from_ms,
    )
    .filter(|c| !c.clamped);
    let (name, vname) = trim_names(clip.marker);
    let mut from = RenderFrom::Recording;
    let flat = match &cut {
        Some(c) => RenderJob {
            pieces: c.pieces.clone(),
            out: i.dir.join(part_name(&name)),
            vertical: None,
        },
        None => {
            from = RenderFrom::Clip;
            RenderJob {
                pieces: vec![Piece {
                    source: i.dir.join(file),
                    in_ms: a,
                    out_ms: b,
                }],
                out: i.dir.join(part_name(&name)),
                vertical: None,
            }
        }
    };
    let vertical = clip.vertical.as_deref().map(|vfile| {
        let layout = i.config.layout_for(clip.scene.as_deref());
        let from_recording = cut.as_ref().zip(layout).and_then(|(c, l)| {
            let p = r.probe(&c.pieces[0].source).ok()?;
            Some(RenderJob {
                vertical: Some(Vertical {
                    size: VERTICAL,
                    placements: place(&l.regions, i.canvas, (p.width, p.height), VERTICAL),
                }),
                out: i.dir.join(part_name(&vname)),
                ..flat.clone()
            })
        });
        from_recording.unwrap_or_else(|| {
            from = RenderFrom::Clip;
            RenderJob {
                pieces: vec![Piece {
                    source: i.dir.join(vfile),
                    in_ms: a,
                    out_ms: b,
                }],
                out: i.dir.join(part_name(&vname)),
                vertical: None,
            }
        })
    });
    let parts = 1 + u64::from(vertical.is_some());
    let len = (b - a).max(1);
    let report = |k: u64| {
        move |done: u64| {
            let pct = (k * 100 + done.min(len) * 100 / len) / parts;
            progress(pct.min(100) as u8);
        }
    };
    progress(0);
    if let Err(e) = render_part(r, &flat, stop, &report(0)) {
        if stop() {
            return Trimmed::Stopped {
                in_ms: a,
                out_ms: b,
            };
        }
        return failed(format!("the trim didn't render: {e}"));
    }
    let mut out = TrimParts {
        in_ms: a,
        out_ms: b,
        flat: flat.out.clone(),
        vertical: None,
        from,
        error: None,
    };
    if let Some(v) = vertical {
        match render_part(r, &v, stop, &report(1)) {
            Ok(()) => out.vertical = Some(v.out),
            Err(_) if stop() => {
                let _ = std::fs::remove_file(&flat.out);
                return Trimmed::Stopped {
                    in_ms: a,
                    out_ms: b,
                };
            }
            Err(e) => out.error = Some(format!("the vertical trim didn't render: {e}")),
        }
    }
    progress(100);
    Trimmed::Parts(out)
}

/// Marks `clip`'s trim as rendering, when it has one queued.
pub fn start_trim(clip: &mut Clip, now_ms: u64) {
    if let Some(r) = clip.render.as_mut() {
        r.state = RenderState::Rendering;
        r.error = None;
        r.at_ms = now_ms;
    }
}

/// Puts a [`render_trim`]'s outcome on `clip`, re-read from the index: the parts take their
/// names (replacing an earlier trim's files whole) and the render is ready; or it failed, and
/// the earlier files go; or it stopped, and it's queued again for after the stream. A render
/// the review has moved on from — another trim, keep or drop since — is thrown away, parts
/// and all. Returns whether `clip` changed.
pub fn settle_trim(dir: &Path, clip: &mut Clip, t: Trimmed, now_ms: u64) -> bool {
    let (a, b) = match &t {
        Trimmed::Parts(p) => (p.in_ms, p.out_ms),
        Trimmed::Failed { in_ms, out_ms, .. } | Trimmed::Stopped { in_ms, out_ms } => {
            (*in_ms, *out_ms)
        }
    };
    let current = trim_points(clip.decision.as_ref()) == Some((a, b))
        && clip.render.as_ref().is_some_and(|r| {
            r.is_of(a, b) && matches!(r.state, RenderState::Rendering | RenderState::Queued)
        });
    if !current {
        if let Trimmed::Parts(p) = &t {
            let _ = std::fs::remove_file(&p.flat);
            if let Some(v) = &p.vertical {
                let _ = std::fs::remove_file(v);
            }
        }
        return false;
    }
    let Some(r) = clip.render.as_mut() else {
        return false;
    };
    r.at_ms = now_ms;
    match t {
        Trimmed::Stopped { .. } => r.state = RenderState::Queued,
        Trimmed::Failed { error, .. } => {
            remove_trim_files(dir, clip.marker);
            r.state = RenderState::Failed;
            r.file = None;
            r.vertical = None;
            r.from = None;
            r.error = Some(error);
        }
        Trimmed::Parts(p) => {
            let (name, vname) = trim_names(clip.marker);
            if let Err(e) = std::fs::rename(&p.flat, dir.join(&name)) {
                let _ = std::fs::remove_file(&p.flat);
                if let Some(v) = &p.vertical {
                    let _ = std::fs::remove_file(v);
                }
                remove_trim_files(dir, clip.marker);
                r.state = RenderState::Failed;
                r.file = None;
                r.vertical = None;
                r.from = None;
                r.error = Some(format!("the trim didn't save: {e}"));
                return true;
            }
            r.state = RenderState::Ready;
            r.file = Some(name);
            r.from = Some(p.from);
            r.error = p.error;
            r.vertical = None;
            match p.vertical {
                Some(v) => match std::fs::rename(&v, dir.join(&vname)) {
                    Ok(()) => r.vertical = Some(vname),
                    Err(e) => {
                        let _ = std::fs::remove_file(&v);
                        let _ = std::fs::remove_file(dir.join(&vname));
                        r.error = Some(format!("the vertical trim didn't save: {e}"));
                    }
                },
                // No vertical this time: an earlier trim's vertical file is stale.
                None => {
                    let _ = std::fs::remove_file(dir.join(&vname));
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests;
