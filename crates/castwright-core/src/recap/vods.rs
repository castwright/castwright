// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where chapters land in each platform's VOD when the stream stopped mid-way and the
//! broadcast was kept (#688).
//!
//! A stop that keeps the broadcast (`end_broadcast: false`, a QA stop) leaves a gap in the
//! encoder's output, and each platform's VOD treats that gap its own way. The engine knows
//! when it stopped and restarted (the timeline's `off` and `live` marks), which YouTube videos
//! each go-live went to (`video` marks), and where Twitch put each stream marker in its VOD
//! (the marker's `position_s`). What it can't see is the VOD itself, so the rest is a rule
//! with a config switch:
//!
//! - **YouTube**: the go-live after a kept stop reuses the broadcast still on air (the engine
//!   turns auto-stop off), so it's one video. Its VOD counts the gap by default
//!   (`[recap] youtube_gaps = "kept"`): chapters after the restart sit at wall time from the
//!   first go-live. `"cut"` counts only the time on air. A go-live that went to a **new**
//!   video (a different broadcast id, e.g. the old one was ended in Studio) starts a new
//!   chapter list at `0:00` for that video.
//! - **Twitch**: a stream marker made after the restart says where Twitch's VOD is, and wins
//!   over any rule: a position close to the time since the restart means Twitch started a new
//!   VOD; anything else is the restart's place in the same VOD. With no such marker, a gap
//!   longer than `[recap] twitch_new_vod_secs` (default 30, about as long as Twitch's
//!   disconnect protection holds a stream) is taken as a new VOD, and a shorter one as the
//!   same VOD with the gap cut out (`[recap] twitch_gaps = "cut"`, the default; `"kept"`
//!   counts it).
//!
//! Each VOD gets its own chapter list from [`build_chapters`], so each starts at `0:00` and
//! follows YouTube's rules (at least [`MIN_CHAPTERS`], each [`YOUTUBE_MIN_SECS`] or more) on
//! its own. A scene change or marker made while off air lands at the restart. Every gap is
//! named in the VOD's notes with how it was counted and whether that was measured or assumed.
//!
//! [`MIN_CHAPTERS`]: super::MIN_CHAPTERS
//! [`YOUTUBE_MIN_SECS`]: super::YOUTUBE_MIN_SECS

use serde::{Deserialize, Serialize};

use super::{
    Chapter, Mark, Point, Rules, Source, Timeline, build_chapters, chapter_text, timestamp,
};
use crate::stream_events::Platform;

/// Twitch's new-VOD threshold, unless the config says otherwise.
pub const DEFAULT_TWITCH_NEW_VOD_SECS: u64 = 30;

/// How close a Twitch marker's VOD position must be to the time since the restart to say
/// Twitch started a new VOD there: Twitch counts whole seconds, and its VOD starts a moment
/// after the encoder connects.
const NEW_VOD_SLACK_MS: u64 = 15_000;

/// What a VOD does with the time the encoder was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gap {
    /// The VOD's clock kept running: the gap is in its timeline.
    Kept,
    /// The VOD only holds what was streamed: the gap isn't in it.
    Cut,
    /// The platform started a new VOD after it.
    New,
}

/// Whether a gap's handling came from the platform or from a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Basis {
    /// The platform said so: a Twitch marker's VOD position, a new YouTube video id.
    Measured,
    /// The configured rule ([`VodRules`]).
    Assumed,
}

/// How each platform's VOD treats a stop that kept the broadcast, from `[recap]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodRules {
    /// `youtube_gaps`: [`Gap::Kept`] (default) or [`Gap::Cut`]; never [`Gap::New`], since a new
    /// YouTube video is seen, not assumed.
    pub youtube_gaps: Gap,
    /// `twitch_gaps`, for a gap short enough to stay in one VOD: [`Gap::Cut`] (default) or
    /// [`Gap::Kept`].
    pub twitch_gaps: Gap,
    /// `twitch_new_vod_secs`: a longer gap is taken as a new Twitch VOD when no marker says.
    pub twitch_new_vod_secs: u64,
}

impl Default for VodRules {
    fn default() -> Self {
        Self {
            youtube_gaps: Gap::Kept,
            twitch_gaps: Gap::Cut,
            twitch_new_vod_secs: DEFAULT_TWITCH_NEW_VOD_SECS,
        }
    }
}

impl VodRules {
    /// From the config's `[recap]` table. Bad values keep the default and are reported.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut r = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("recap").and_then(|t| t.as_table()) else {
            return (r, problems);
        };
        let gap = |key: &str, slot: &mut Gap, problems: &mut Vec<String>| match t.get(key) {
            None => {}
            Some(toml::Value::String(s)) if s == "kept" => *slot = Gap::Kept,
            Some(toml::Value::String(s)) if s == "cut" => *slot = Gap::Cut,
            Some(v) => problems.push(format!("[recap] {key} = {v}: must be \"kept\" or \"cut\"")),
        };
        gap("youtube_gaps", &mut r.youtube_gaps, &mut problems);
        gap("twitch_gaps", &mut r.twitch_gaps, &mut problems);
        match t.get("twitch_new_vod_secs") {
            None => {}
            Some(toml::Value::Integer(n)) if *n >= 0 => r.twitch_new_vod_secs = *n as u64,
            Some(v) => problems.push(format!(
                "[recap] twitch_new_vod_secs = {v}: must be a whole number of seconds"
            )),
        }
        (r, problems)
    }
}

/// Where Twitch put a stream marker in its VOD: the marker's wall time, and Twitch's
/// `position_seconds` for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VodPosition {
    pub at_ms: u64,
    pub position_s: u64,
}

/// One stop inside a VOD, and how it was counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VodGap {
    /// Where the restart is in this VOD.
    pub at_secs: u64,
    /// How long the encoder was stopped.
    pub off_secs: u64,
    /// [`Gap::Kept`] or [`Gap::Cut`] (a [`Gap::New`] starts the next VOD instead).
    pub counted: Gap,
    pub basis: Basis,
}

/// One VOD on one platform, with its own chapters from `0:00`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vod {
    pub platform: Platform,
    /// 1, 2, … within the platform: a new VOD after a stop is the next part.
    pub part: u32,
    /// The wall time of this VOD's `0:00` (its go-live), in ms since the Unix epoch.
    pub started_ms: u64,
    /// How long the VOD is, by the rules above.
    pub duration_secs: u64,
    /// The YouTube videos (broadcast ids) this part went to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_ids: Vec<String>,
    pub chapters: Vec<Chapter>,
    /// Why chapters were left out, and how each gap was counted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapter_notes: Vec<String>,
    /// The chapters meet YouTube's rules (first at `0:00`, at least 3, each 10 s or more).
    pub youtube_ok: bool,
    /// The chapter lines, one per chapter.
    pub text: String,
    /// Each stop inside this VOD.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<VodGap>,
}

/// A stretch on air: go-live to the stop.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    live_ms: u64,
    off_ms: u64,
    /// YouTube video ids recorded while it was on air.
    videos: Vec<String>,
}

/// The stretches on air, from the timeline's marks, the last one closed at `end_ms` if it's
/// still open. With no go-live at all, `started_ms..end_ms` is one stretch.
fn segments(t: &Timeline, started_ms: u64, end_ms: u64) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut open = false;
    for m in &t.marks {
        match m {
            Mark::Live { at_ms, .. } => {
                // A go-live with no stop before it (an engine that died on air): the last
                // stretch ends here.
                if open && let Some(s) = out.last_mut() {
                    s.off_ms = *at_ms;
                }
                out.push(Segment {
                    live_ms: *at_ms,
                    off_ms: end_ms,
                    videos: Vec::new(),
                });
                open = true;
            }
            Mark::Off { at_ms } | Mark::End { at_ms } => {
                if open && let Some(s) = out.last_mut() {
                    s.off_ms = (*at_ms).max(s.live_ms);
                }
                open = false;
            }
            Mark::Video { id, .. } => {
                if let Some(s) = out.last_mut()
                    && !s.videos.contains(id)
                {
                    s.videos.push(id.clone());
                }
            }
            Mark::Scene { .. } => {}
        }
    }
    if out.is_empty() {
        out.push(Segment {
            live_ms: started_ms,
            off_ms: end_ms.max(started_ms),
            videos: Vec::new(),
        });
    }
    for s in &mut out {
        s.off_ms = s.off_ms.min(end_ms).max(s.live_ms);
    }
    out
}

/// One VOD's stretches: each with where it starts in the VOD.
#[derive(Debug, Default)]
struct Part {
    /// (segment index, VOD offset in ms).
    segs: Vec<(usize, u64)>,
    gaps: Vec<VodGap>,
    videos: Vec<String>,
}

impl Part {
    fn end_ms(&self, segs: &[Segment]) -> u64 {
        self.segs
            .last()
            .map_or(0, |&(i, at)| at + (segs[i].off_ms - segs[i].live_ms))
    }
}

fn youtube_parts(segs: &[Segment], rules: &VodRules) -> Vec<Part> {
    let mut parts = vec![Part::default()];
    for (i, s) in segs.iter().enumerate() {
        let part = parts.last_mut().unwrap();
        // A go-live whose videos are all new, after one that had videos: a new broadcast.
        let new_video = !s.videos.is_empty()
            && !part.videos.is_empty()
            && !s.videos.iter().any(|v| part.videos.contains(v));
        if part.segs.is_empty() || new_video {
            if new_video {
                parts.push(Part::default());
            }
            let part = parts.last_mut().unwrap();
            part.segs.push((i, 0));
            part.videos.extend(s.videos.iter().cloned());
            continue;
        }
        let first = segs[part.segs[0].0].live_ms;
        let prev = &segs[i - 1];
        let at = match rules.youtube_gaps {
            Gap::Cut => part.end_ms(segs),
            _ => s.live_ms - first,
        };
        part.gaps.push(VodGap {
            at_secs: at / 1000,
            off_secs: (s.live_ms - prev.off_ms) / 1000,
            counted: rules.youtube_gaps,
            basis: Basis::Assumed,
        });
        part.segs.push((i, at));
        for v in &s.videos {
            if !part.videos.contains(v) {
                part.videos.push(v.clone());
            }
        }
    }
    parts
}

fn twitch_parts(segs: &[Segment], rules: &VodRules, positions: &[VodPosition]) -> Vec<Part> {
    let mut parts = vec![Part::default()];
    for (i, s) in segs.iter().enumerate() {
        if i == 0 {
            parts[0].segs.push((0, 0));
            continue;
        }
        let prev = &segs[i - 1];
        let off_ms = s.live_ms - prev.off_ms;
        let part = parts.last_mut().unwrap();
        let wall = s.live_ms - segs[part.segs[0].0].live_ms;
        let cut = part.end_ms(segs);
        // The first marker Twitch placed during this stretch. `Some(None)`: Twitch started a
        // new VOD (the position is about the time since the restart; never more than half the
        // time already on air, so a short first stretch isn't mistaken for one);
        // `Some(Some(at))`: the restart is `at` ms into the same VOD.
        let slack = NEW_VOD_SLACK_MS.min(cut / 2);
        let measured = positions
            .iter()
            .filter(|p| (s.live_ms..=s.off_ms).contains(&p.at_ms))
            .min_by_key(|p| p.at_ms)
            .map(|p| {
                let since = p.at_ms - s.live_ms;
                let pos = p.position_s * 1000;
                (pos > since + slack).then(|| pos - since)
            });
        let (gap, at, basis) = match measured {
            Some(None) => (Gap::New, 0, Basis::Measured),
            // Kept if it sits nearer wall time than the time on air.
            Some(Some(at)) if at.abs_diff(wall) <= at.abs_diff(cut) => {
                (Gap::Kept, at, Basis::Measured)
            }
            Some(Some(at)) => (Gap::Cut, at, Basis::Measured),
            None if off_ms > rules.twitch_new_vod_secs * 1000 => (Gap::New, 0, Basis::Assumed),
            None if rules.twitch_gaps == Gap::Kept => (Gap::Kept, wall, Basis::Assumed),
            None => (Gap::Cut, cut, Basis::Assumed),
        };
        if gap == Gap::New {
            let mut p = Part::default();
            p.segs.push((i, at));
            parts.push(p);
        } else {
            part.gaps.push(VodGap {
                at_secs: at / 1000,
                off_secs: off_ms / 1000,
                counted: gap,
                basis,
            });
            part.segs.push((i, at));
        }
    }
    parts
}

/// `points` (wall time) moved into `part`'s VOD time; those in other parts are left out. A
/// marker before the part's first go-live (back to the stop before it) is at `0:00`, one in a
/// gap inside it at the restart; a scene change off air is left out.
fn place(points: &[Point], segs: &[Segment], part: &Part) -> Vec<Point> {
    let i0 = part.segs[0].0;
    // Where this part's points start: the stop before it, or the beginning of time.
    let from = if i0 == 0 { 0 } else { segs[i0 - 1].off_ms };
    let (il, at_l) = *part.segs.last().unwrap();
    let to = segs[il].off_ms;
    points
        .iter()
        .filter(|p| (from..=to).contains(&p.at_ms))
        .filter_map(|p| {
            let at_ms = match part.segs.iter().find(|&&(i, _)| p.at_ms < segs[i].off_ms) {
                // Off air: a scene change there is superseded by the scene the go-live
                // records; a marker lands at the restart.
                Some(&(i, _)) if p.at_ms < segs[i].live_ms && p.source == Source::Scene => {
                    return None;
                }
                Some(&(i, at)) => at + p.at_ms.saturating_sub(segs[i].live_ms),
                // At the very end.
                None => at_l + (to - segs[il].live_ms),
            };
            Some(Point { at_ms, ..p.clone() })
        })
        .collect()
}

fn gap_note(platform: &str, g: &VodGap) -> String {
    let how = match (g.counted, g.basis) {
        (Gap::Kept, Basis::Measured) => "Twitch's marker positions show the gap is in the VOD",
        (Gap::Cut, Basis::Measured) => "Twitch's marker positions show the gap isn't in the VOD",
        (Gap::Kept, _) => "counted as in the VOD (assumed)",
        _ => "counted as cut from the VOD (assumed)",
    };
    format!(
        "{platform}: stopped for {} s, back on at {}: {how}",
        g.off_secs,
        timestamp(g.at_secs)
    )
}

/// What [`split`] works from.
pub struct VodInputs<'a> {
    pub timeline: &'a Timeline,
    /// The stream's first go-live (or its session id without one) and its end (or now).
    pub started_ms: u64,
    pub end_ms: u64,
    /// Scene changes, markers and tracks, in wall time.
    pub points: &'a [Point],
    pub rules: &'a Rules,
    pub vod_rules: &'a VodRules,
    /// Where Twitch placed the stream's markers in its VOD.
    pub twitch_positions: &'a [VodPosition],
}

/// The stream's VODs, YouTube's first, each with its own chapters from `0:00`.
pub fn split(inputs: VodInputs<'_>) -> Vec<Vod> {
    let VodInputs {
        timeline,
        started_ms,
        end_ms,
        points,
        rules,
        vod_rules,
        twitch_positions,
    } = inputs;
    let segs = segments(timeline, started_ms, end_ms);
    let mut out = Vec::new();
    for (platform, name, parts) in [
        (
            Platform::Youtube,
            "YouTube",
            youtube_parts(&segs, vod_rules),
        ),
        (
            Platform::Twitch,
            "Twitch",
            twitch_parts(&segs, vod_rules, twitch_positions),
        ),
    ] {
        let n = parts.len();
        for (k, part) in parts.into_iter().enumerate() {
            let placed = place(points, &segs, &part);
            let len = part.end_ms(&segs);
            let mut built = build_chapters(0, len, placed, rules);
            for g in &part.gaps {
                built.notes.push(gap_note(name, g));
            }
            if n > 1 {
                built.notes.insert(
                    0,
                    format!(
                        "{name} VOD {} of {n}: its chapters start again at 0:00",
                        k + 1
                    ),
                );
            }
            out.push(Vod {
                platform,
                part: k as u32 + 1,
                started_ms: segs[part.segs[0].0].live_ms,
                duration_secs: len / 1000,
                video_ids: part.videos,
                text: chapter_text(&built.chapters),
                chapters: built.chapters,
                chapter_notes: built.notes,
                youtube_ok: built.youtube_ok,
                gaps: part.gaps,
            });
        }
    }
    out
}
