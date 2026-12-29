// SPDX-License-Identifier: AGPL-3.0-or-later
//! Talking into a muted mic (castwright#874): the detector, and which strips it watches.
//!
//! The streamer talks, chat hears nothing, and nobody says so for minutes. The mixer meters
//! every strip before its volume and mute, so a muted mic still shows what it hears; this
//! decides when that looks like someone talking.
//!
//! **The rule.** While a watched strip is muted, and only while live or recording: its
//! pre-mute level at or above `threshold_db` (default -40 dBFS) for `for_ms` (default 1.5 s)
//! of the last [`WINDOW`] (3 s), *and* the level comes and goes like speech, raises it. It
//! clears the moment the strip is unmuted, after [`CLEAR_AFTER`] with nothing above the
//! threshold, or when the stream and recording stop.
//!
//! **Speech, not music.** Speech is syllables and pauses: a 100 ms peak meter on a voice jumps
//! 15–30 dB between words and breaths. Steady music doesn't — sustained bass, pads and reverb
//! hold the short-term peak within a few dB of its top, and even a four-on-the-floor kick only
//! swings it by about 6. So on top of the time above the threshold, the window has to hold at
//! least [`MIN_DIP`] spent [`DIP_DB`] or more under its own loud level (its 90th percentile),
//! with the level coming back up after a dip: a voice that stops and starts again. Only a dip
//! after something loud counts, so the silence before a sound starts isn't a pause in it. A song
//! fading out dips once and never comes back; a cough is loud for a few hundred ms and then
//! gone. It's a guard, not a classifier: the real guard against music is that only mics are
//! watched unless a strip opts in ([`watched_by_default`]).
//!
//! ```toml
//! [audio.talk_while_muted]
//! music = true                                 # opt a strip in
//! desk = false                                 # or a mic out
//! mic = { threshold_db = -35, for_ms = 1000 }  # on, with its own threshold and time
//! ```
//!
//! The detector is pure: it's fed level samples with their times and knows no clocks.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::SourceKind;

/// The level that counts as talking, by default, dBFS.
pub const DEFAULT_THRESHOLD_DB: f64 = -40.0;
/// How long of [`WINDOW`] it must be above that, by default.
pub const DEFAULT_FOR: Duration = Duration::from_millis(1500);
/// The stretch the rule looks back over.
pub const WINDOW: Duration = Duration::from_secs(3);
/// Quiet for this long (nothing at or above the threshold) clears it.
pub const CLEAR_AFTER: Duration = Duration::from_secs(3);
/// How far under the window's loud level a sample has to be to count as a pause.
pub const DIP_DB: f64 = 12.0;
/// How long of the window has to be pauses for the level to look like speech.
pub const MIN_DIP: Duration = Duration::from_millis(200);
/// The longest a single sample counts for: a gap in the samples doesn't count as level.
pub const MAX_STEP: Duration = Duration::from_millis(250);
/// What the first sample after a reset counts for: the engine samples every 100 ms.
pub const FIRST_STEP: Duration = Duration::from_millis(100);
/// Levels under this are this: silence is -inf, and -inf doesn't sort or subtract.
const FLOOR_DB: f64 = -120.0;

/// One strip's `[audio.talk_while_muted]` entry: `true`, `false`, or a table that turns it on
/// with its own numbers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TalkWhileMuted {
    Toggle(bool),
    Tuned(Tuning),
}

/// A strip's own numbers. Unset ones take the defaults; `enabled` left out means on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tuning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_ms: Option<u32>,
}

impl TalkWhileMuted {
    /// What's wrong with it, in plain words.
    pub fn problem(&self) -> Option<String> {
        let TalkWhileMuted::Tuned(t) = self else {
            return None;
        };
        if t.threshold_db.is_some_and(|d| !(-80.0..=0.0).contains(&d)) {
            return Some("threshold_db is -80 to 0".into());
        }
        let window = WINDOW.as_millis() as u32;
        if t.for_ms.is_some_and(|ms| !(100..=window).contains(&ms)) {
            return Some(format!("for_ms is 100 to {window}"));
        }
        None
    }
}

/// The detector's settings for one strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub threshold_db: f64,
    /// How long of [`WINDOW`] the level has to be at or above the threshold.
    pub for_: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            threshold_db: DEFAULT_THRESHOLD_DB,
            for_: DEFAULT_FOR,
        }
    }
}

/// Whether a strip of this kind is a mic, watched unless it opts out: a `pipewire-audio`
/// input node (the DJI receiver is one) and an OS `audio-input`. Not an output's monitor
/// (`….monitor`, `@DEFAULT_MONITOR@`: what speakers play), not app audio, media or browsers,
/// which are muted on purpose for long stretches.
pub fn watched_by_default(kind: &SourceKind) -> bool {
    match kind {
        SourceKind::PipewireAudio { node } => {
            !node.ends_with(".monitor") && node != "@DEFAULT_MONITOR@"
        }
        SourceKind::AudioInput { .. } => true,
        _ => false,
    }
}

/// A strip's settings, from its kind and its `[audio.talk_while_muted]` entry: `None` when
/// it isn't watched.
pub fn settings_for(kind: &SourceKind, entry: Option<&TalkWhileMuted>) -> Option<Settings> {
    let d = Settings::default();
    match entry {
        None => watched_by_default(kind).then_some(d),
        Some(TalkWhileMuted::Toggle(on)) => on.then_some(d),
        Some(TalkWhileMuted::Tuned(t)) => t.enabled.unwrap_or(true).then(|| Settings {
            threshold_db: t.threshold_db.unwrap_or(d.threshold_db),
            for_: t
                .for_ms
                .map_or(d.for_, |ms| Duration::from_millis(ms.into())),
        }),
    }
}

/// What a sample changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Muted, and someone's talking.
    Raised,
    /// It's over, and why.
    Cleared(Why),
}

/// Why it cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Unmuted,
    Quiet,
    /// Not live or recording any more, or the strip stopped being watched.
    Disarmed,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Unmuted => "unmuted",
            Why::Quiet => "quiet",
            Why::Disarmed => "disarmed",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Duration,
    /// How long it stands for: since the one before, at most [`MAX_STEP`].
    step: Duration,
    db: f64,
}

/// One strip's detector. Feed it a level sample at a time.
#[derive(Debug, Clone)]
pub struct Detector {
    settings: Settings,
    samples: VecDeque<Sample>,
    raised: bool,
    last_loud: Option<Duration>,
}

impl Detector {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            samples: VecDeque::new(),
            raised: false,
            last_loud: None,
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    pub fn raised(&self) -> bool {
        self.raised
    }

    /// One sample: at `at` (any monotonic clock), the strip's level before its mute (`db`,
    /// dBFS, -inf for silence), whether it's muted, and whether it's armed (live or recording,
    /// and watched).
    pub fn feed(&mut self, at: Duration, db: f64, muted: bool, armed: bool) -> Option<Change> {
        if !armed || !muted {
            // Only time spent muted counts: start over at the next mute.
            self.samples.clear();
            self.last_loud = None;
            if std::mem::take(&mut self.raised) {
                return Some(Change::Cleared(if armed {
                    Why::Unmuted
                } else {
                    Why::Disarmed
                }));
            }
            return None;
        }
        let db = if db.is_nan() {
            FLOOR_DB
        } else {
            db.max(FLOOR_DB)
        };
        let step = self
            .samples
            .back()
            .map_or(FIRST_STEP, |p| at.saturating_sub(p.at).min(MAX_STEP));
        self.samples.push_back(Sample { at, step, db });
        while self
            .samples
            .front()
            .is_some_and(|s| at.saturating_sub(s.at) >= WINDOW)
        {
            self.samples.pop_front();
        }
        let threshold = self.settings.threshold_db;
        if db >= threshold {
            self.last_loud = Some(at);
        }
        if self.raised {
            let quiet = self
                .last_loud
                .is_none_or(|l| at.saturating_sub(l) >= CLEAR_AFTER);
            if quiet {
                self.raised = false;
                self.samples.clear();
                return Some(Change::Cleared(Why::Quiet));
            }
            return None;
        }
        if self.talking() {
            self.raised = true;
            return Some(Change::Raised);
        }
        None
    }

    /// Whether the window holds speech by the rule above.
    fn talking(&self) -> bool {
        let threshold = self.settings.threshold_db;
        let loud: Duration = self
            .samples
            .iter()
            .filter(|s| s.db >= threshold)
            .map(|s| s.step)
            .sum();
        if loud < self.settings.for_ {
            return false;
        }
        // The window's loud level: its 90th percentile, so one spike doesn't set it.
        let mut levels: Vec<f64> = self.samples.iter().map(|s| s.db).collect();
        levels.sort_by(f64::total_cmp);
        let top = levels[(levels.len() - 1) * 9 / 10];
        let dip_under = top - DIP_DB;
        // A pause only counts after something loud: quiet at the start of the window is
        // whatever came before the sound, not a pause in it. Without this, steady music that
        // starts from silence looks like a voice that stopped and started again (#914).
        let mut dipped = Duration::ZERO;
        let mut in_dip = false;
        let mut came_back = false;
        let mut seen_loud = false;
        for s in &self.samples {
            if seen_loud && s.db <= dip_under {
                dipped += s.step;
                in_dip = true;
            } else if s.db >= threshold {
                came_back |= in_dip;
                in_dip = false;
                seen_loud = true;
            }
        }
        dipped >= MIN_DIP && came_back
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_millis(100);

    /// Feed `trace` (one level per 100 ms) from `start`: every change, with its time.
    fn run(
        d: &mut Detector,
        start: Duration,
        trace: &[f64],
        muted: bool,
    ) -> Vec<(Duration, Change)> {
        trace
            .iter()
            .enumerate()
            .filter_map(|(i, &db)| {
                let at = start + STEP * i as u32;
                d.feed(at, db, muted, true).map(|c| (at, c))
            })
            .collect()
    }

    /// Talking: syllables around -20 dBFS, short gaps between words, breaths.
    fn speech(seconds: usize) -> Vec<f64> {
        let phrase = [
            -22.0, -18.0, -25.0, -20.0, -48.0, -24.0, -19.0, -21.0, -52.0, -23.0, -17.0, -26.0,
            -20.0, -45.0, -60.0,
        ];
        phrase.iter().copied().cycle().take(seconds * 10).collect()
    }

    /// Steady music: loud and compressed, with a kick every half second swinging the peak.
    fn music(seconds: usize) -> Vec<f64> {
        (0..seconds * 10)
            .map(|i| match i % 5 {
                0 => -12.0,
                1 => -15.0,
                _ => -17.5 + (i % 3) as f64 * 0.8,
            })
            .collect()
    }

    fn silence(seconds: usize) -> Vec<f64> {
        vec![f64::NEG_INFINITY; seconds * 10]
    }

    fn room(seconds: usize) -> Vec<f64> {
        vec![-62.0; seconds * 10]
    }

    fn fresh() -> Detector {
        Detector::new(Settings::default())
    }

    #[test]
    fn talking_into_a_muted_mic_raises_within_two_seconds() {
        let mut d = fresh();
        let changes = run(&mut d, Duration::ZERO, &speech(5), true);
        assert_eq!(changes.len(), 1, "{changes:?}");
        let (at, change) = changes[0];
        assert_eq!(change, Change::Raised);
        assert!(at <= Duration::from_secs(2), "raised at {at:?}");
        assert!(d.raised());
    }

    #[test]
    fn steady_music_on_a_muted_strip_never_raises() {
        let mut d = fresh();
        assert_eq!(run(&mut d, Duration::ZERO, &music(60), true), vec![]);
    }

    #[test]
    fn steady_music_starting_from_silence_never_raises() {
        // The bench trace from #914: quiet, then a steady chord with noise under it.
        let mut d = fresh();
        let mut trace = silence(6);
        trace.extend(vec![-16.0; 120]);
        trace.extend(silence(5));
        trace.extend(room(3));
        trace.extend(music(30));
        assert_eq!(run(&mut d, Duration::ZERO, &trace, true), vec![]);
    }

    #[test]
    fn talking_after_silence_still_raises_within_two_seconds() {
        let mut d = fresh();
        let mut trace = silence(6);
        trace.extend(speech(5));
        let changes = run(&mut d, Duration::ZERO, &trace, true);
        assert_eq!(changes.len(), 1, "{changes:?}");
        let (at, change) = changes[0];
        assert_eq!(change, Change::Raised);
        assert!(at <= Duration::from_secs(8), "raised at {at:?}");
    }

    #[test]
    fn a_song_fading_out_dips_once_and_never_raises() {
        let mut d = fresh();
        let fade: Vec<f64> = (0..60).map(|i| -14.0 - f64::from(i) * 0.8).collect();
        assert_eq!(run(&mut d, Duration::ZERO, &fade, true), vec![]);
    }

    #[test]
    fn a_cough_is_not_talking() {
        let mut d = fresh();
        let mut trace = room(3);
        trace.extend([-10.0, -8.0, -14.0]);
        trace.extend(room(4));
        // And a second one a moment later.
        trace.extend([-9.0, -12.0]);
        trace.extend(room(4));
        assert_eq!(run(&mut d, Duration::ZERO, &trace, true), vec![]);
    }

    #[test]
    fn silence_and_room_noise_never_raise() {
        let mut d = fresh();
        assert_eq!(run(&mut d, Duration::ZERO, &silence(10), true), vec![]);
        assert_eq!(
            run(&mut d, Duration::from_secs(10), &room(10), true),
            vec![]
        );
    }

    #[test]
    fn talking_while_unmuted_never_raises() {
        let mut d = fresh();
        assert_eq!(run(&mut d, Duration::ZERO, &speech(10), false), vec![]);
    }

    #[test]
    fn unmuting_mid_speech_clears_it_at_once_and_it_stays_clear() {
        let mut d = fresh();
        let raised = run(&mut d, Duration::ZERO, &speech(3), true);
        assert_eq!(raised.last().map(|c| c.1), Some(Change::Raised));
        let t = Duration::from_secs(3);
        assert_eq!(
            d.feed(t, -20.0, false, true),
            Some(Change::Cleared(Why::Unmuted))
        );
        assert_eq!(run(&mut d, t + STEP, &speech(10), false), vec![]);
    }

    #[test]
    fn talking_before_the_mute_doesnt_count_toward_it() {
        let mut d = fresh();
        run(&mut d, Duration::ZERO, &speech(5), false);
        // Muted mid-sentence: one more syllable isn't 1.5 s of talking.
        assert_eq!(d.feed(Duration::from_secs(5), -20.0, true, true), None);
    }

    #[test]
    fn it_clears_after_three_seconds_of_quiet_and_can_raise_again() {
        let mut d = fresh();
        run(&mut d, Duration::ZERO, &speech(3), true);
        assert!(d.raised());
        let quiet = run(&mut d, Duration::from_secs(3), &room(5), true);
        assert_eq!(quiet.len(), 1, "{quiet:?}");
        let (at, c) = quiet[0];
        assert_eq!(c, Change::Cleared(Why::Quiet));
        // The last loud sample was a little before 3 s; clear comes [`CLEAR_AFTER`] later.
        assert!(at >= Duration::from_millis(5500) && at <= Duration::from_secs(6));
        let again = run(&mut d, Duration::from_secs(8), &speech(3), true);
        assert_eq!(
            again.iter().map(|c| c.1).collect::<Vec<_>>(),
            [Change::Raised]
        );
    }

    #[test]
    fn it_stays_up_while_the_talking_goes_on() {
        let mut d = fresh();
        let changes = run(&mut d, Duration::ZERO, &speech(30), true);
        assert_eq!(
            changes.iter().map(|c| c.1).collect::<Vec<_>>(),
            [Change::Raised]
        );
    }

    #[test]
    fn off_air_it_never_raises_and_going_off_air_clears_it() {
        let mut d = fresh();
        for (i, db) in speech(5).into_iter().enumerate() {
            assert_eq!(d.feed(STEP * i as u32, db, true, false), None);
        }
        run(&mut d, Duration::from_secs(5), &speech(3), true);
        assert!(d.raised());
        assert_eq!(
            d.feed(Duration::from_secs(8), -20.0, true, false),
            Some(Change::Cleared(Why::Disarmed))
        );
    }

    #[test]
    fn a_quieter_threshold_hears_a_quiet_talker() {
        let quiet: Vec<f64> = speech(5).into_iter().map(|db| db - 25.0).collect();
        let mut d = fresh();
        assert_eq!(run(&mut d, Duration::ZERO, &quiet, true), vec![]);
        let mut d = Detector::new(Settings {
            threshold_db: -55.0,
            ..Settings::default()
        });
        let changes = run(&mut d, Duration::ZERO, &quiet, true);
        assert_eq!(
            changes.iter().map(|c| c.1).collect::<Vec<_>>(),
            [Change::Raised]
        );
    }

    #[test]
    fn a_gap_in_the_samples_isnt_counted_as_level() {
        let mut d = fresh();
        // Three loud samples a second apart: 750 ms at most, not 3 s.
        for s in 0..3 {
            assert_eq!(d.feed(Duration::from_secs(s), -20.0, true, true), None);
        }
    }

    fn pw(node: &str) -> SourceKind {
        SourceKind::PipewireAudio { node: node.into() }
    }

    #[test]
    fn mics_are_watched_by_default_and_everything_else_isnt() {
        let dji =
            "alsa_input.usb-DJI_Technology_Co.__Ltd._Wireless_Mic_Rx_XSP12345678B-01.analog-stereo";
        assert!(watched_by_default(&pw(dji)));
        assert!(watched_by_default(&pw(
            "alsa_input.usb-Shure_MV7-00.mono-fallback"
        )));
        assert!(watched_by_default(&SourceKind::AudioInput { device: None }));
        assert!(!watched_by_default(&pw(
            "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"
        )));
        assert!(!watched_by_default(&pw("@DEFAULT_MONITOR@")));
        assert!(!watched_by_default(&SourceKind::AppAudio {
            app: "spotify".into()
        }));
    }

    #[test]
    fn the_config_turns_strips_on_off_and_tunes_them() {
        let mic = pw("alsa_input.usb-DJI_Mic");
        let music = SourceKind::AppAudio {
            app: "spotify".into(),
        };
        assert_eq!(settings_for(&mic, None), Some(Settings::default()));
        assert_eq!(settings_for(&music, None), None);
        assert_eq!(
            settings_for(&mic, Some(&TalkWhileMuted::Toggle(false))),
            None
        );
        assert_eq!(
            settings_for(&music, Some(&TalkWhileMuted::Toggle(true))),
            Some(Settings::default())
        );
        let tuned = TalkWhileMuted::Tuned(Tuning {
            threshold_db: Some(-35.0),
            for_ms: Some(1000),
            ..Tuning::default()
        });
        assert_eq!(
            settings_for(&music, Some(&tuned)),
            Some(Settings {
                threshold_db: -35.0,
                for_: Duration::from_secs(1),
            })
        );
        let off = TalkWhileMuted::Tuned(Tuning {
            enabled: Some(false),
            threshold_db: Some(-35.0),
            ..Tuning::default()
        });
        assert_eq!(settings_for(&mic, Some(&off)), None);
    }

    #[test]
    fn entries_read_as_a_bool_or_a_table_and_bad_numbers_say_so() {
        #[derive(Deserialize)]
        struct T {
            a: TalkWhileMuted,
            b: TalkWhileMuted,
        }
        let t: T = toml::from_str("a = false\nb = { threshold_db = -30 }").unwrap();
        assert_eq!(t.a, TalkWhileMuted::Toggle(false));
        assert_eq!(
            t.b,
            TalkWhileMuted::Tuned(Tuning {
                threshold_db: Some(-30.0),
                ..Tuning::default()
            })
        );
        assert!(toml::from_str::<T>("a = true\nb = { threshold = -30 }").is_err());
        let bad = TalkWhileMuted::Tuned(Tuning {
            for_ms: Some(5000),
            ..Tuning::default()
        });
        assert!(bad.problem().unwrap().contains("for_ms"));
        assert_eq!(TalkWhileMuted::Toggle(true).problem(), None);
    }
}
