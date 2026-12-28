// SPDX-License-Identifier: AGPL-3.0-or-later
//! Uploading a stream's local recording after the stream (#858): to YouTube as a video, and
//! to SoundCloud and Mixcloud as audio. No network code here: this is the config, the
//! templates, the jobs and their queue on disk. The API runs the queue
//! ([`castwright_api`'s `uploads`]); the engine talks to the sites and cuts the audio out.
//!
//! **Config**, one `[[upload]]` per destination:
//!
//! ```toml
//! [[upload]]
//! id = "yt"
//! site = "youtube"            # youtube | soundcloud | mixcloud
//! enabled = true              # default true
//! privacy = "private"         # public | unlisted | private; see below
//! title = "{title} ({date})"  # the default
//! description = "{chapters}"
//! tags = ["dj set", "live"]
//! audio_only = false          # SoundCloud and Mixcloud: always true; YouTube: always false
//! trim = "stream"             # stream (the default) | none
//! ```
//!
//! Privacy per site: YouTube takes all three (default `private`); SoundCloud `public` or
//! `private` (default `private`); Mixcloud `public` or `unlisted` (default `unlisted`: the
//! API's only way to keep a show off the profile).
//!
//! **Trim**: `stream` (the default) uploads only the stream's window, go-live to the end, even
//! when the recording ran before or after it: footage from before going live or after ending
//! never goes up, whatever the privacy. The cut is made without re-encoding, using the
//! recording's sidecar timing (the same timing chapters use): video from the keyframe at or
//! before go-live, so nothing of the stream is lost; audio alone from the frame that holds
//! go-live. A recording without its sidecar can't be placed exactly, so its files go up whole
//! and the job's `note` says so. `none` uploads the recording files whole.
//!
//! **Templates** fill `{title}` (the stream's title, as last read from Twitch or YouTube),
//! `Stream` when none was), `{date}` and `{time}` (when the recording started, the machine's local time, from the
//! recording's file name), `{duration}` (`1h 23m`), `{chapters}` (the recap's chapters, one
//! `0:00 Title` line each, timed from the start of the uploaded file) and `{tracklist}` (the
//! CDJs' tracklist, `0:00 Artist – Title` lines, timed the same way). `{{` and `}}` are
//! literal braces; any other `{name}` is a config problem. Defaults: title
//! `{title} ({date})`, description `{chapters}`.
//!
//! Each site's limits are applied after filling ([`fit`]): YouTube's 100-character title,
//! 5000-byte description, 500-character tags and no `<` or `>`; Mixcloud's 1000-character
//! description and five tags. An empty title becomes `Stream <date>`.
//!
//! **Jobs** ([`Job`]) are made when a stream ends, one per enabled destination, and kept in
//! a [`Queue`] on disk, so they survive a restart. A job remembers the stream's window and
//! what the templates need; the recording files are found when the job runs, once the
//! recording has stopped.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::clips::Segment;

/// What one `videos.insert` costs in YouTube quota.
pub const YOUTUBE_UPLOAD_COST: u64 = 100;
/// YouTube's longest video title, in characters.
pub const YOUTUBE_MAX_TITLE: usize = 100;
/// YouTube's longest description, in bytes.
pub const YOUTUBE_MAX_DESCRIPTION: usize = 5000;
/// YouTube's limit on all tags together, in characters.
pub const YOUTUBE_MAX_TAGS: usize = 500;
/// Mixcloud's longest description, in characters.
pub const MIXCLOUD_MAX_DESCRIPTION: usize = 1000;
/// Mixcloud takes at most this many tags.
pub const MIXCLOUD_MAX_TAGS: usize = 5;
/// How many times a job that failed for a passing reason (the network, a 5xx) is tried before
/// it's left failed for a person to retry.
pub const MAX_ATTEMPTS: u32 = 5;
/// The placeholders a template may use.
pub const PLACEHOLDERS: [&str; 6] = ["title", "date", "time", "duration", "chapters", "tracklist"];

// ---------- config ----------

/// Where an upload goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Site {
    Youtube,
    Soundcloud,
    Mixcloud,
}

impl Site {
    pub fn name(self) -> &'static str {
        match self {
            Site::Youtube => "youtube",
            Site::Soundcloud => "soundcloud",
            Site::Mixcloud => "mixcloud",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "youtube" => Some(Site::Youtube),
            "soundcloud" => Some(Site::Soundcloud),
            "mixcloud" => Some(Site::Mixcloud),
            _ => None,
        }
    }

    /// The privacy settings the site's upload API takes.
    pub fn privacies(self) -> &'static [Privacy] {
        match self {
            Site::Youtube => &[Privacy::Public, Privacy::Unlisted, Privacy::Private],
            Site::Soundcloud => &[Privacy::Public, Privacy::Private],
            Site::Mixcloud => &[Privacy::Public, Privacy::Unlisted],
        }
    }

    /// The most private setting the site takes: the default.
    pub fn default_privacy(self) -> Privacy {
        match self {
            Site::Youtube | Site::Soundcloud => Privacy::Private,
            Site::Mixcloud => Privacy::Unlisted,
        }
    }

    /// Whether the site takes audio only.
    pub fn audio_only(self) -> bool {
        !matches!(self, Site::Youtube)
    }
}

/// Who can see an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Privacy {
    Public,
    Unlisted,
    Private,
}

impl Privacy {
    pub fn name(self) -> &'static str {
        match self {
            Privacy::Public => "public",
            Privacy::Unlisted => "unlisted",
            Privacy::Private => "private",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "public" => Some(Privacy::Public),
            "unlisted" => Some(Privacy::Unlisted),
            "private" => Some(Privacy::Private),
            _ => None,
        }
    }
}

/// How much of the recording goes up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trim {
    /// The stream's window alone: go-live to the end.
    #[default]
    Stream,
    /// The recording files whole, whatever they hold before or after the stream.
    None,
}

impl Trim {
    pub fn name(self) -> &'static str {
        match self {
            Trim::Stream => "stream",
            Trim::None => "none",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "stream" => Some(Trim::Stream),
            "none" => Some(Trim::None),
            _ => None,
        }
    }
}

/// One `[[upload]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    pub id: String,
    pub site: Site,
    pub enabled: bool,
    pub privacy: Privacy,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    /// Upload the audio track alone. SoundCloud and Mixcloud only take audio.
    pub audio_only: bool,
    /// How much of the recording goes up.
    #[serde(default)]
    pub trim: Trim,
}

impl Destination {
    /// Whether an upload to `self` would go out the same as one to `other`: the same site,
    /// file and text. `enabled` only decides whether a stream's end queues it.
    pub fn same_upload(&self, other: &Destination) -> bool {
        let mut a = self.clone();
        a.enabled = other.enabled;
        &a == other
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    id: String,
    site: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    privacy: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    audio_only: Option<bool>,
    #[serde(default)]
    trim: Option<String>,
}

/// The `[[upload]]` destinations in a config's extra tables, and what's wrong with them. A
/// destination with a problem is left out; the rest stand.
pub fn destinations(extra: &toml::Table) -> (Vec<Destination>, Vec<String>) {
    let mut out: Vec<Destination> = Vec::new();
    let mut problems = Vec::new();
    let Some(v) = extra.get("upload") else {
        return (out, problems);
    };
    let Some(list) = v.as_array() else {
        problems.push("upload: use [[upload]], one per destination".into());
        return (out, problems);
    };
    for (i, v) in list.iter().enumerate() {
        let raw: Raw = match v.clone().try_into() {
            Ok(r) => r,
            Err(e) => {
                problems.push(format!("upload #{}: {}", i + 1, e.message()));
                continue;
            }
        };
        let id = raw.id.trim().to_string();
        let at = if id.is_empty() {
            format!("upload #{}", i + 1)
        } else {
            format!("upload `{id}`")
        };
        let mut bad = Vec::new();
        if id.is_empty() {
            bad.push(format!("{at}: id is empty"));
        } else if out.iter().any(|d| d.id == id) {
            bad.push(format!("{at}: another [[upload]] has this id"));
        } else if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bad.push(format!("{at}: id is letters, digits, - and _ only"));
        }
        let Some(site) = Site::parse(raw.site.trim()) else {
            problems.push(format!(
                "{at}: site is youtube, soundcloud or mixcloud, not `{}`",
                raw.site
            ));
            continue;
        };
        let privacy = match raw.privacy.as_deref().map(str::trim) {
            None => site.default_privacy(),
            Some(p) => match Privacy::parse(p) {
                Some(p) if site.privacies().contains(&p) => p,
                _ => {
                    let takes: Vec<_> = site.privacies().iter().map(|p| p.name()).collect();
                    bad.push(format!(
                        "{at}: {} takes privacy {}, not `{p}`",
                        site.name(),
                        takes.join(" or ")
                    ));
                    site.default_privacy()
                }
            },
        };
        let audio_only = match (site, raw.audio_only) {
            (Site::Youtube, Some(true)) => {
                bad.push(format!(
                    "{at}: YouTube takes video; audio_only can't be true"
                ));
                false
            }
            (Site::Soundcloud | Site::Mixcloud, Some(false)) => {
                bad.push(format!(
                    "{at}: {} takes audio only; audio_only can't be false",
                    site.name()
                ));
                true
            }
            (s, _) => s.audio_only(),
        };
        let trim = match raw.trim.as_deref().map(str::trim) {
            None => Trim::default(),
            Some(t) => Trim::parse(t).unwrap_or_else(|| {
                bad.push(format!("{at}: trim is stream or none, not `{t}`"));
                Trim::default()
            }),
        };
        let title = raw.title.unwrap_or_else(|| "{title} ({date})".into());
        let description = raw.description.unwrap_or_else(|| "{chapters}".into());
        for (what, t) in [("title", &title), ("description", &description)] {
            if let Err(e) = check_template(t) {
                bad.push(format!("{at}: {what}: {e}"));
            }
        }
        let tags: Vec<String> = raw
            .tags
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if site == Site::Mixcloud && tags.len() > MIXCLOUD_MAX_TAGS {
            bad.push(format!(
                "{at}: Mixcloud takes at most {MIXCLOUD_MAX_TAGS} tags"
            ));
        }
        if !bad.is_empty() {
            problems.extend(bad);
            continue;
        }
        out.push(Destination {
            id,
            site,
            enabled: raw.enabled.unwrap_or(true),
            privacy,
            title,
            description,
            tags,
            audio_only,
            trim,
        });
    }
    (out, problems)
}

// ---------- templates ----------

/// What fills a template.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fill {
    pub title: String,
    pub date: String,
    pub time: String,
    pub duration: String,
    pub chapters: String,
    pub tracklist: String,
}

impl Fill {
    fn get(&self, name: &str) -> Option<&str> {
        Some(match name {
            "title" => &self.title,
            "date" => &self.date,
            "time" => &self.time,
            "duration" => &self.duration,
            "chapters" => &self.chapters,
            "tracklist" => &self.tracklist,
            _ => return None,
        })
    }
}

/// A template's pieces: literal text and placeholder names.
enum Piece<'a> {
    Text(&'a str),
    Brace(char),
    Name(&'a str),
}

fn pieces(t: &str) -> Result<Vec<Piece<'_>>, String> {
    let mut out = Vec::new();
    let mut rest = t;
    while !rest.is_empty() {
        let Some(i) = rest.find(['{', '}']) else {
            out.push(Piece::Text(rest));
            break;
        };
        if i > 0 {
            out.push(Piece::Text(&rest[..i]));
        }
        rest = &rest[i..];
        if let Some(r) = rest.strip_prefix("{{") {
            out.push(Piece::Brace('{'));
            rest = r;
        } else if let Some(r) = rest.strip_prefix("}}") {
            out.push(Piece::Brace('}'));
            rest = r;
        } else if rest.starts_with('}') {
            return Err("a lone `}` (write `}}` for a brace)".into());
        } else {
            let end = rest
                .find('}')
                .ok_or("a `{` with no `}` (write `{{` for a brace)")?;
            let name = &rest[1..end];
            if !PLACEHOLDERS.contains(&name) {
                return Err(format!(
                    "no placeholder `{{{name}}}`; there are {}",
                    PLACEHOLDERS
                        .iter()
                        .map(|p| format!("{{{p}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            out.push(Piece::Name(name));
            rest = &rest[end + 1..];
        }
    }
    Ok(out)
}

/// Whether a template only uses known placeholders and balanced braces.
pub fn check_template(t: &str) -> Result<(), String> {
    pieces(t).map(|_| ())
}

/// `t` with its placeholders filled. A template that doesn't check out comes back as it is.
pub fn fill(t: &str, f: &Fill) -> String {
    let Ok(ps) = pieces(t) else {
        return t.to_string();
    };
    let mut out = String::with_capacity(t.len());
    for p in ps {
        match p {
            Piece::Text(s) => out.push_str(s),
            Piece::Brace(c) => out.push(c),
            Piece::Name(n) => out.push_str(f.get(n).unwrap_or_default()),
        }
    }
    out
}

/// What a site is told about an upload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// The longest prefix of `s` that's at most `max` characters, cut at a line end when one is
/// close, else at a word.
fn cut_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let end = s.char_indices().nth(max).map_or(s.len(), |(i, _)| i);
    cut_at(s, end)
}

/// [`cut_chars`] in bytes.
fn cut_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    cut_at(s, end)
}

fn cut_at(s: &str, end: usize) -> String {
    let head = &s[..end];
    // A whole line is better than half of one, unless that loses too much.
    let at = head
        .rfind('\n')
        .filter(|&i| i >= end / 2)
        .or_else(|| head.rfind(' ').filter(|&i| i >= end / 2))
        .unwrap_or(end);
    head[..at].trim_end().to_string()
}

/// `m` within `site`'s limits. YouTube refuses `<` and `>` in titles and descriptions, so
/// they become `‹` and `›`.
pub fn fit(site: Site, mut m: Meta) -> Meta {
    m.title = m.title.trim().to_string();
    m.description = m.description.trim().to_string();
    match site {
        Site::Youtube => {
            let angle = |s: &str| s.replace('<', "‹").replace('>', "›");
            m.title = cut_chars(&angle(&m.title), YOUTUBE_MAX_TITLE);
            m.description = cut_bytes(&angle(&m.description), YOUTUBE_MAX_DESCRIPTION);
            // YouTube counts a tag with a space as quoted, and a comma between tags.
            let mut used = 0;
            m.tags.retain(|t| {
                let len = t.chars().count() + if t.contains(' ') { 2 } else { 0 };
                let add = len + usize::from(used > 0);
                if used + add > YOUTUBE_MAX_TAGS || t.contains(['<', '>']) {
                    return false;
                }
                used += add;
                true
            });
        }
        Site::Soundcloud => {}
        Site::Mixcloud => {
            m.description = cut_chars(&m.description, MIXCLOUD_MAX_DESCRIPTION);
            m.tags.truncate(MIXCLOUD_MAX_TAGS);
        }
    }
    m
}

/// `0:05`, `12:34`, `1:02:03`.
pub fn clock(secs: u64) -> String {
    crate::recap::timestamp(secs)
}

/// `1h 23m`, `45m`, `30s`.
pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match (s / 3600, (s % 3600) / 60) {
        (0, 0) => format!("{s}s"),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

// ---------- what a stream gives an upload ----------

/// A chapter at a wall-clock time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub at_ms: u64,
    pub title: String,
}

/// A track from the CDJs at a wall-clock time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Track {
    fn line(&self) -> String {
        match (&self.artist, &self.title) {
            (Some(a), Some(t)) => format!("{a} – {t}"),
            (None, Some(t)) => t.clone(),
            (Some(a), None) => format!("{a} – {}", crate::dj::UNKNOWN),
            (None, None) => crate::dj::UNKNOWN.to_string(),
        }
    }
}

/// One of Mixcloud's sections: a track, or a chapter when there's no tracklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Section {
    Track {
        start_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artist: Option<String>,
        song: String,
    },
    Chapter {
        start_secs: u64,
        title: String,
    },
}

/// What a stream gives its uploads, taken when it ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    /// The stream's title, if one was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The recap's chapters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<Mark>,
    /// The CDJs' tracklist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Track>,
}

/// The recording files an upload is made of, laid on wall time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    /// In order: joined end to end, they're what the upload is cut from.
    pub files: Vec<PathBuf>,
    /// Each stretch of those files with the wall time it starts at, in order: the files
    /// whole, cut or not. A paused recording's file has one stretch either side of each pause.
    pub stretches: Vec<Stretch>,
    /// The part of the joined files that goes up; the whole of them without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Cut>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stretch {
    pub start_ms: u64,
    pub duration_ms: u64,
}

/// A part of a recording's joined files, in ms from the first file's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub in_ms: u64,
    pub out_ms: u64,
}

impl Recording {
    /// The files of `segments` (from [`crate::clips::recordings`]) that hold any of
    /// `from_ms..to_ms`, whole. `None` when none do.
    pub fn covering(segments: &[Segment], from_ms: u64, to_ms: u64) -> Option<Self> {
        let mut files: Vec<PathBuf> = Vec::new();
        for s in segments {
            if s.start_ms < to_ms && s.end_ms() > from_ms && !files.contains(&s.path) {
                files.push(s.path.clone());
            }
        }
        if files.is_empty() {
            return None;
        }
        // Whole files, in the order they're joined: every stretch of each chosen file.
        let mut order: Vec<&Segment> = segments
            .iter()
            .filter(|s| files.contains(&s.path))
            .collect();
        order.sort_by_key(|s| s.start_ms);
        let mut by_file: Vec<PathBuf> = Vec::new();
        for s in &order {
            if !by_file.contains(&s.path) {
                by_file.push(s.path.clone());
            }
        }
        let stretches = by_file
            .iter()
            .flat_map(|f| {
                let mut ss: Vec<&&Segment> = order.iter().filter(|s| &s.path == f).collect();
                ss.sort_by_key(|s| s.offset_ms);
                ss.into_iter().map(|s| Stretch {
                    start_ms: s.start_ms,
                    duration_ms: s.duration_ms,
                })
            })
            .collect();
        Some(Self {
            files: by_file,
            stretches,
            cut: None,
        })
    }

    /// `self` cut to wall time `from_ms..to_ms`: the files stay whole on disk, the cut says
    /// what of them goes up. Unchanged when the window holds all of them.
    pub fn trimmed(mut self, from_ms: u64, to_ms: u64) -> Self {
        let whole = Self {
            cut: None,
            ..self.clone()
        };
        let len = whole.len_ms();
        let in_ms = whole.offset_ms(from_ms).unwrap_or(len);
        let out_ms = whole.offset_ms(to_ms).unwrap_or(len).max(in_ms);
        self.cut = (in_ms > 0 || out_ms < len).then_some(Cut { in_ms, out_ms });
        self
    }

    /// `self` with its cut starting at `in_ms` in the joined files, where the made file
    /// really starts (a video cut starts at a keyframe, at or before the stream's start).
    pub fn starting_at(mut self, in_ms: u64) -> Self {
        if let Some(c) = &mut self.cut {
            c.in_ms = in_ms.min(c.out_ms);
        }
        self
    }

    /// The stretches of what goes up, on wall time: the cut's part of [`Self::stretches`].
    pub fn uploaded(&self) -> Vec<Stretch> {
        let Some(c) = self.cut else {
            return self.stretches.clone();
        };
        let mut out = Vec::new();
        let mut at = 0;
        for s in &self.stretches {
            let (lo, hi) = (at.max(c.in_ms), (at + s.duration_ms).min(c.out_ms));
            if lo < hi {
                out.push(Stretch {
                    start_ms: s.start_ms + (lo - at),
                    duration_ms: hi - lo,
                });
            }
            at += s.duration_ms;
        }
        out
    }

    /// When the upload starts, in wall time.
    pub fn start_ms(&self) -> u64 {
        self.uploaded().first().map_or(0, |s| s.start_ms)
    }

    /// How long the upload is.
    pub fn len_ms(&self) -> u64 {
        self.uploaded().iter().map(|s| s.duration_ms).sum()
    }

    /// Where wall time `at_ms` falls in the upload. A time in a gap (a pause, between two
    /// recordings) moves to what comes next; `None` past the end.
    pub fn offset_ms(&self, at_ms: u64) -> Option<u64> {
        let mut before = 0;
        for s in &self.uploaded() {
            if at_ms < s.start_ms {
                return Some(before);
            }
            if at_ms < s.start_ms + s.duration_ms {
                return Some(before + at_ms - s.start_ms);
            }
            before += s.duration_ms;
        }
        None
    }

    /// The `(seconds into the upload, title)` lines for `marks`, in order, one per second at
    /// most, starting at `0:00` (YouTube wants it there for chapters).
    fn lines(&self, marks: impl Iterator<Item = (u64, String)>) -> Vec<(u64, String)> {
        let mut out: Vec<(u64, String)> = Vec::new();
        let mut all: Vec<(u64, String)> = marks
            .filter_map(|(at, t)| Some((self.offset_ms(at)? / 1000, t)))
            .collect();
        all.sort_by_key(|(s, _)| *s);
        for (secs, title) in all {
            match out.last_mut() {
                // Two at one second: the later wins.
                Some(last) if last.0 == secs => last.1 = title,
                _ => out.push((secs, title)),
            }
        }
        if let Some(first) = out.first_mut()
            && first.0 > 0
        {
            if first.0 < crate::recap::YOUTUBE_MIN_SECS {
                first.0 = 0;
            } else {
                out.insert(0, (0, "Start".into()));
            }
        }
        out
    }

    /// The chapters, timed in the upload.
    pub fn chapter_lines(&self, info: &StreamInfo) -> Vec<(u64, String)> {
        self.lines(info.chapters.iter().map(|m| (m.at_ms, m.title.clone())))
    }

    /// The tracklist, timed in the upload: no `Start` line, and a track before the upload
    /// starts at `0:00`.
    pub fn track_lines(&self, info: &StreamInfo) -> Vec<(u64, Track)> {
        let mut out: Vec<(u64, Track)> = Vec::new();
        for t in &info.tracks {
            let at = t.at_ms.max(self.start_ms());
            let Some(ms) = self.offset_ms(at) else {
                continue;
            };
            out.push((ms / 1000, t.clone()));
        }
        out.sort_by_key(|(s, _)| *s);
        out.dedup_by(|b, a| {
            // `dedup_by` hands (later, earlier): the later track at the same second wins.
            if a.0 == b.0 {
                a.1 = b.1.clone();
                true
            } else {
                false
            }
        });
        out
    }
}

/// `castwright-<YYYYmmdd-HHMMSS>-…` → (`YYYY-mm-dd`, `HH:MM`), the recording's local start.
pub fn local_start(path: &Path) -> Option<(String, String)> {
    let name = path.file_name()?.to_str()?;
    let stamp = name.strip_prefix("castwright-")?.get(..15)?;
    let (d, t) = stamp.split_once('-')?;
    if d.len() != 8 || t.len() != 6 || !d.bytes().chain(t.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..]),
        format!("{}:{}", &t[..2], &t[2..4]),
    ))
}

/// Whether every one of `files` has its recording's sidecar beside it: the timing that lays
/// them on wall time exactly. Without it their start is guessed from when they were written.
pub fn timed(files: &[PathBuf]) -> bool {
    !files.is_empty()
        && files.iter().all(|f| {
            let (Some(dir), Some(name)) = (f.parent(), f.file_name().and_then(|n| n.to_str()))
            else {
                return false;
            };
            let Some((prefix, _)) = crate::clips::parse_recording_name(name) else {
                return false;
            };
            std::fs::read(dir.join(crate::clips::sidecar_name(prefix)))
                .ok()
                .and_then(|b| serde_json::from_slice::<crate::clips::Sidecar>(&b).ok())
                .is_some()
        })
}

/// What a job's note says when its recording has no timing to trim by.
pub const UNTIMED_NOTE: &str = "the recording has no sidecar timing, so it couldn't be trimmed to the stream: \
    its files went up whole, with anything recorded before go-live or after the end";

/// The text an upload goes out with, and Mixcloud's sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub meta: Meta,
    pub sections: Vec<Section>,
}

/// Fills `d`'s templates for a stream's `info`. With a `recording`, chapters and tracks are
/// timed in it; without one (before it's found), from `from_ms`, the stream's start.
pub fn render(
    d: &Destination,
    info: &StreamInfo,
    recording: Option<&Recording>,
    from_ms: u64,
) -> Rendered {
    let fallback;
    let rec = match recording {
        Some(r) => r,
        None => {
            fallback = Recording {
                files: Vec::new(),
                stretches: vec![Stretch {
                    start_ms: from_ms,
                    duration_ms: u64::MAX / 2,
                }],
                cut: None,
            };
            &fallback
        }
    };
    let (date, time) = recording
        .and_then(|r| r.files.first())
        .and_then(|f| local_start(f))
        .unwrap_or_else(|| {
            let s = crate::stream_events::rfc3339(from_ms / 1000);
            (
                s.get(..10).unwrap_or_default().to_string(),
                s.get(11..16).unwrap_or_default().to_string(),
            )
        });
    let chapters = rec.chapter_lines(info);
    let tracks = rec.track_lines(info);
    let text = |lines: Vec<(u64, String)>| {
        lines
            .into_iter()
            .map(|(s, t)| format!("{} {t}", clock(s)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let f = Fill {
        title: info.title.clone().unwrap_or_else(|| "Stream".into()),
        date: date.clone(),
        time,
        duration: recording.map(|r| duration(r.len_ms())).unwrap_or_default(),
        chapters: text(chapters.clone()),
        tracklist: text(tracks.iter().map(|(s, t)| (*s, t.line())).collect()),
    };
    let mut meta = fit(
        d.site,
        Meta {
            title: fill(&d.title, &f),
            description: fill(&d.description, &f),
            tags: d.tags.clone(),
        },
    );
    if meta.title.is_empty() {
        meta.title = format!("Stream {date}");
    }
    let sections = if tracks.is_empty() {
        chapters
            .into_iter()
            .map(|(start_secs, title)| Section::Chapter { start_secs, title })
            .collect()
    } else {
        tracks
            .into_iter()
            .map(|(start_secs, t)| Section::Track {
                start_secs,
                artist: t.artist.clone(),
                song: t
                    .title
                    .clone()
                    .unwrap_or_else(|| crate::dj::UNKNOWN.to_string()),
            })
            .collect()
    };
    Rendered { meta, sections }
}

// ---------- jobs ----------

/// Where a job stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Waiting its turn, or for the stream or recording to end, the quota, a retry.
    Queued,
    /// Finding the recording and copying out what's uploaded.
    Preparing,
    Uploading,
    Done,
    /// Gave up; a person can retry it.
    Failed,
    Cancelled,
}

impl State {
    /// Whether it's finished, for good or not.
    pub fn ended(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }
}

/// Bytes sent of the file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub sent: u64,
    pub total: u64,
}

/// Where an upload ended up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uploaded {
    /// The site's id for it: a YouTube video id, a SoundCloud track URN, a Mixcloud key.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// What an upload asks of whoever runs it, as it goes.
pub trait Control {
    /// Whether to give up now: the stream went live, or the job was cancelled.
    fn stopped(&self) -> bool;
    /// `sent` of `total` bytes are with the site.
    fn progress(&self, sent: u64, total: u64);
    /// Where a resumable upload carries on from (YouTube's session URI), or `None` once it's
    /// no use. Kept on disk at once, so a restart resumes rather than starts over.
    fn resume_at(&self, uri: Option<&str>);
}

/// Why an upload didn't finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    /// [`Control::stopped`] said so.
    Stopped,
    /// Something that may pass: the network, the site's 5xx, a rate limit. Tried again
    /// later, after `after` if the site said.
    Retry {
        message: String,
        after: Option<std::time::Duration>,
    },
    /// YouTube's daily quota hasn't room for it: tried again later.
    Quota(String),
    /// Won't work without a person: not signed in, refused, a file the site won't take.
    Fatal(String),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadError::Stopped => f.write_str("stopped"),
            UploadError::Retry { message, .. }
            | UploadError::Quota(message)
            | UploadError::Fatal(message) => f.write_str(message),
        }
    }
}

/// One upload of one stream to one destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub destination: Destination,
    /// The stream events session it's from.
    pub stream: u64,
    /// The stream's wall-clock window: the recording files that hold any of it go up.
    pub from_ms: u64,
    pub to_ms: u64,
    pub info: StreamInfo,
    pub state: State,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Why a queued job is waiting: `live`, `recording`, `quota`, `retry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    /// Not before this, ms since the Unix epoch (a retry's back-off, the quota's reset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before_ms: Option<u64>,
    /// Tries that failed for a passing reason.
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Something a person should know about how it went up: the recording couldn't be
    /// trimmed to the stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The files, once found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Recording>,
    /// What goes up: filled from the templates when the job is made, again once the
    /// recording is found.
    pub meta: Meta,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<Section>,
    /// The file that goes up, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub progress: Progress,
    /// Where a resumable upload carries on (YouTube's session URI). Never shown: it's as
    /// good as a token for this one upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded: Option<Uploaded>,
}

impl Job {
    /// The job as the API shows it: everything but the resume URI.
    pub fn view(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("resume");
            o.insert("resumable".into(), serde_json::json!(self.resume.is_some()));
        }
        v
    }

    /// Whether it may run at `now_ms`.
    pub fn due(&self, now_ms: u64) -> bool {
        self.state == State::Queued && self.not_before_ms.is_none_or(|t| t <= now_ms)
    }

    /// Whether what goes up is cut to the stream: as the recording found says, else as the
    /// destination asks.
    pub fn trimmed(&self) -> bool {
        match &self.recording {
            Some(r) => r.cut.is_some(),
            None => self.destination.trim == Trim::Stream,
        }
    }

    /// The name of the file that goes up when it has to be made (audio copied out, files
    /// joined, a cut): one per stream, kind and cut, shared by every job that needs the same.
    pub fn media_name(&self) -> String {
        let cut = if self.trimmed() { "-stream" } else { "" };
        if self.destination.audio_only {
            format!("{}-audio{cut}.m4a", self.stream)
        } else {
            format!("{}-video{cut}.mkv", self.stream)
        }
    }

    /// Whether the file that goes up has to be made: audio only, more than one file, or cut.
    pub fn needs_media(&self) -> bool {
        self.destination.audio_only
            || self
                .recording
                .as_ref()
                .is_some_and(|r| r.files.len() > 1 || r.cut.is_some())
    }

    /// Back to how it was made, for a fresh start with destination `d`: no recording, file,
    /// progress or YouTube session, the text filled again.
    pub fn restart(&mut self, d: &Destination) {
        self.destination = d.clone();
        self.recording = None;
        self.file = None;
        self.progress = Progress::default();
        self.resume = None;
        self.note = None;
        let r = render(d, &self.info, None, self.from_ms);
        self.meta = r.meta;
        self.sections = r.sections;
    }
}

/// What [`Queue::add`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub id: u64,
    /// The failed or cancelled jobs it took the place of, gone from the queue.
    pub replaced: Vec<Job>,
}

/// The job that keeps [`Queue::add`] from making another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InTheWay {
    pub id: u64,
    pub state: State,
}

/// The jobs, kept in a JSON file.
#[derive(Debug)]
pub struct Queue {
    path: PathBuf,
    jobs: Vec<Job>,
}

#[derive(Serialize, Deserialize)]
struct File {
    jobs: Vec<Job>,
}

/// How long ended jobs stay listed.
pub const KEEP_ENDED_MS: u64 = 30 * 24 * 60 * 60 * 1000;

impl Queue {
    /// The queue at `path`. Jobs a crash or restart left preparing or uploading go back in
    /// line. A file that can't be read is set aside as `<path>.bad` and the queue starts empty.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let jobs = match std::fs::read(&path) {
            Ok(b) => match serde_json::from_slice::<File>(&b) {
                Ok(f) => f.jobs,
                Err(_) => {
                    let _ = std::fs::rename(&path, path.with_extension("bad"));
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        let mut q = Self { path, jobs };
        for j in &mut q.jobs {
            if matches!(j.state, State::Preparing | State::Uploading) {
                j.state = State::Queued;
                j.waiting = None;
            }
        }
        q
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the queue: to a temporary file, then renamed over the old one.
    pub fn save(&self) -> std::io::Result<()> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = self.path.with_extension("tmp");
        let body = serde_json::to_vec_pretty(&File {
            jobs: self.jobs.clone(),
        })?;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &self.path)
    }

    /// Every job, oldest first.
    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }

    pub fn get(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    /// Queues an upload of a stream to `d`. A failed or cancelled job of the stream for that
    /// destination is replaced (and handed back), so a fixed config gets a fresh start. While
    /// one is queued or running, or once one is done, there's no new job: `Err` says which
    /// job is in the way, because a stream goes up once per destination.
    pub fn add(
        &mut self,
        d: &Destination,
        stream: u64,
        window: (u64, u64),
        info: StreamInfo,
        now_ms: u64,
    ) -> Result<Added, InTheWay> {
        let same = |j: &Job| j.stream == stream && j.destination.id == d.id;
        if let Some(j) = self
            .jobs
            .iter()
            .find(|j| same(j) && !matches!(j.state, State::Failed | State::Cancelled))
        {
            return Err(InTheWay {
                id: j.id,
                state: j.state,
            });
        }
        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        let replaced: Vec<Job> = self.jobs.iter().filter(|j| same(j)).cloned().collect();
        self.jobs.retain(|j| !same(j));
        let r = render(d, &info, None, window.0);
        self.jobs.push(Job {
            id,
            destination: d.clone(),
            stream,
            from_ms: window.0,
            to_ms: window.1,
            info,
            state: State::Queued,
            created_ms: now_ms,
            updated_ms: now_ms,
            waiting: None,
            not_before_ms: None,
            attempts: 0,
            error: None,
            note: None,
            recording: None,
            meta: r.meta,
            sections: r.sections,
            file: None,
            progress: Progress::default(),
            resume: None,
            uploaded: None,
        });
        Ok(Added { id, replaced })
    }

    /// The next job to run at `now_ms`, oldest first, skipping those `blocked` says to.
    pub fn next(&self, now_ms: u64, blocked: impl Fn(&Job) -> bool) -> Option<u64> {
        self.jobs
            .iter()
            .find(|j| j.due(now_ms) && !blocked(j))
            .map(|j| j.id)
    }

    /// Whether another job that isn't finished still needs the made file `name`.
    pub fn media_needed(&self, name: &str, except: u64) -> bool {
        self.jobs
            .iter()
            .any(|j| j.id != except && !j.state.ended() && j.media_name() == name)
    }

    /// Forgets ended jobs last changed before `before_ms`. Returns how many went.
    pub fn prune(&mut self, before_ms: u64) -> usize {
        let n = self.jobs.len();
        self.jobs
            .retain(|j| !(j.state.ended() && j.updated_ms < before_ms));
        n - self.jobs.len()
    }
}

/// How streams' chapters and tracks become a [`StreamInfo`]: the recap's chapters are timed
/// from the VOD's start, `started_ms`.
pub fn stream_info(
    title: Option<String>,
    started_ms: u64,
    chapters: &[crate::recap::Chapter],
    tracks: &[crate::dj::Played],
) -> StreamInfo {
    StreamInfo {
        title: title.filter(|t| !t.trim().is_empty()),
        chapters: chapters
            .iter()
            .map(|c| Mark {
                at_ms: started_ms + c.at_secs * 1000,
                title: c.title.clone(),
            })
            .collect(),
        tracks: tracks
            .iter()
            .map(|p| Track {
                at_ms: p.at_ms,
                artist: p.artist.clone(),
                title: p.title.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;
