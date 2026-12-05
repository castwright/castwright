// SPDX-License-Identifier: AGPL-3.0-or-later
//! The audio mixer: one stereo mix of every audio source, with per-strip volume, mute and sync
//! offset, and peak meters for the control page.
//!
//! Each strip reads its source's inter-pipeline channel (`interaudiosrc`), which plays silence
//! while the source is down — so a dead mic is a silent strip, never a stalled mix. A silent
//! live source keeps the mix clock running with no strips at all. The mix goes out on
//! [`PROGRAM_AUDIO_CHANNEL`](crate::PROGRAM_AUDIO_CHANNEL) for the encoders. No processing by
//! default: the hardware mix is the source of truth.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::pipeline::PipelineUnit;
use crate::{MIX_CAPS, PROGRAM_AUDIO_CHANNEL, audio_channel};

/// One strip's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    pub source: String,
    /// Linear gain, 0.0 – 4.0 (1.0 = unchanged).
    pub volume: f64,
    pub mute: bool,
    /// Delay this strip by this much to line it up with the picture. 0 – 2000 ms.
    pub offset_ms: u32,
}

impl Strip {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            volume: 1.0,
            mute: false,
            offset_ms: 0,
        }
    }

    /// Starting at `volume` (clamped like [`MixerControl::set`]).
    pub fn with_volume(mut self, volume: f64) -> Self {
        self.volume = volume.clamp(0.0, MAX_VOLUME);
        self
    }
}

/// A strip's settings plus its current peak, for the API.
#[derive(Debug, Clone, PartialEq)]
pub struct StripStatus {
    pub strip: Strip,
    /// Peak level over the last ~300 ms, dBFS (-inf when silent or down).
    pub peak_db: f64,
}

const MAX_VOLUME: f64 = 4.0;
const MAX_OFFSET_MS: u32 = 2000;
const PEAK_WINDOW: Duration = Duration::from_millis(300);

/// Shared between the mixer and the API. Settings survive mixer restarts.
pub struct MixerControl {
    strips: Mutex<Vec<Strip>>,
    peaks: Mutex<Vec<(f32, Instant)>>,
    /// Per strip: whether its source is on program. A strip off program is silent whatever
    /// its own mute says; the API's `mute` stays the operator's.
    on_air: Mutex<Vec<bool>>,
    /// The running pipeline's per-strip `volume` and delay `queue`, while it runs.
    live: Mutex<Vec<(gst::Element, gst::Element)>>,
}

impl MixerControl {
    pub fn new(strips: Vec<Strip>) -> Self {
        Self {
            on_air: Mutex::new(vec![true; strips.len()]),
            peaks: Mutex::new(vec![(0.0, Instant::now()); strips.len()]),
            strips: Mutex::new(strips),
            live: Mutex::default(),
        }
    }

    /// A new set of strips, for a mixer about to restart (a rig profile switch). A strip for a
    /// source that already had one keeps the operator's volume, mute and offset.
    pub fn replace_strips(&self, strips: Vec<Strip>) {
        let mut old = self.strips.lock().unwrap();
        let strips: Vec<Strip> = strips
            .into_iter()
            .map(|s| {
                old.iter()
                    .find(|o| o.source == s.source)
                    .cloned()
                    .unwrap_or(s)
            })
            .collect();
        *self.on_air.lock().unwrap() = vec![true; strips.len()];
        *self.peaks.lock().unwrap() = vec![(0.0, Instant::now()); strips.len()];
        *old = strips;
    }

    fn index(&self, source: &str) -> Option<usize> {
        self.strips
            .lock()
            .unwrap()
            .iter()
            .position(|s| s.source == source)
    }

    /// Change a strip. `None` leaves a setting as it is. Values are clamped to their range.
    pub fn set(
        &self,
        source: &str,
        volume: Option<f64>,
        mute: Option<bool>,
        offset_ms: Option<u32>,
    ) -> Result<Strip, String> {
        let i = self
            .index(source)
            .ok_or_else(|| format!("no audio strip `{source}`"))?;
        let strip = {
            let mut strips = self.strips.lock().unwrap();
            let s = &mut strips[i];
            if let Some(v) = volume {
                s.volume = v.clamp(0.0, MAX_VOLUME);
            }
            if let Some(m) = mute {
                s.mute = m;
            }
            if let Some(o) = offset_ms {
                s.offset_ms = o.min(MAX_OFFSET_MS);
            }
            s.clone()
        };
        let silent = strip.mute || !self.on_air.lock().unwrap()[i];
        if let Some((vol, delay)) = self.live.lock().unwrap().get(i) {
            vol.set_property("volume", strip.volume);
            vol.set_property("mute", silent);
            delay.set_property("min-threshold-time", u64::from(strip.offset_ms) * 1_000_000);
        }
        Ok(strip)
    }

    /// Which sources are on program, by id. Strips not named keep their state.
    pub fn set_on_air(&self, sources: &[(&str, bool)]) {
        let strips = self.strips.lock().unwrap();
        let mut on_air = self.on_air.lock().unwrap();
        let live = self.live.lock().unwrap();
        for (source, on) in sources {
            let Some(i) = strips.iter().position(|s| s.source == *source) else {
                continue;
            };
            if on_air[i] != *on {
                on_air[i] = *on;
                if let Some((vol, _)) = live.get(i) {
                    vol.set_property("mute", strips[i].mute || !on);
                }
            }
        }
    }

    /// Whether a strip's source is on program.
    pub fn on_air(&self, source: &str) -> Option<bool> {
        let i = self.index(source)?;
        Some(self.on_air.lock().unwrap()[i])
    }

    /// Every strip with its current peak.
    pub fn status(&self) -> Vec<StripStatus> {
        let strips = self.strips.lock().unwrap().clone();
        let peaks = self.peaks.lock().unwrap().clone();
        strips
            .into_iter()
            .zip(peaks)
            .map(|(strip, (p, at))| {
                let p = if at.elapsed() > PEAK_WINDOW { 0.0 } else { p };
                StripStatus {
                    strip,
                    peak_db: if p > 0.0 {
                        20.0 * f64::from(p).log10()
                    } else {
                        f64::NEG_INFINITY
                    },
                }
            })
            .collect()
    }

    fn record_peak(&self, i: usize, value: f32) {
        if let Some(p) = self.peaks.lock().unwrap().get_mut(i)
            && (p.1.elapsed() > PEAK_WINDOW || value > p.0)
        {
            *p = (value, Instant::now());
        }
    }
}

pub struct MixerUnit {
    control: Arc<MixerControl>,
    inner: Option<PipelineUnit>,
}

impl MixerUnit {
    pub fn new(control: Arc<MixerControl>) -> Self {
        Self {
            control,
            inner: None,
        }
    }

    pub fn description(&self) -> String {
        let mut d = format!(
            "audiomixer name=mix ! {MIX_CAPS} ! identity name=cw-tap silent=true ! interaudiosink sync=false channel={PROGRAM_AUDIO_CHANNEL} \
             audiotestsrc is-live=true wave=silence ! {MIX_CAPS} ! mix. "
        );
        let on_air = self.control.on_air.lock().unwrap().clone();
        for (i, s) in self.control.strips.lock().unwrap().iter().enumerate() {
            let silent = s.mute || !on_air.get(i).copied().unwrap_or(true);
            d += &format!(
                "interaudiosrc channel={} ! audioconvert ! audioresample ! {MIX_CAPS} \
                 ! volume name=vol{i} volume={} mute={} ! identity name=meter{i} silent=true \
                 ! queue name=delay{i} max-size-time=0 max-size-buffers=0 max-size-bytes=0 min-threshold-time={} ! mix. ",
                audio_channel(&s.source),
                s.volume,
                silent,
                u64::from(s.offset_ms) * 1_000_000
            );
        }
        d
    }
}

/// Peak of an interleaved F32 buffer, |x| over all channels.
pub fn peak_f32(bytes: &[u8]) -> f32 {
    let (samples, _) = bytes.as_chunks::<4>();
    samples
        .iter()
        .map(|s| f32::from_le_bytes(*s).abs())
        .fold(0.0, f32::max)
}

impl Unit for MixerUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(2));
        inner.start()?;
        let n = self.control.strips.lock().unwrap().len();
        let mut live = Vec::with_capacity(n);
        for i in 0..n {
            let vol = inner
                .element(&format!("vol{i}"))
                .ok_or("mixer strip has no volume")?;
            let delay = inner
                .element(&format!("delay{i}"))
                .ok_or("mixer strip has no delay")?;
            if let Some(pad) = inner
                .element(&format!("meter{i}"))
                .and_then(|m| m.static_pad("src"))
            {
                let control = self.control.clone();
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(buf) = info.buffer()
                        && let Ok(map) = buf.map_readable()
                    {
                        control.record_peak(i, peak_f32(&map));
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            live.push((vol, delay));
        }
        *self.control.live.lock().unwrap() = live;
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        self.control.live.lock().unwrap().clear();
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        match &mut self.inner {
            Some(inner) => inner.health(),
            None => UnitHealth::Failed("not running".into()),
        }
    }
}

impl Drop for MixerUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_strips_keeps_the_settings_of_strips_that_stay() {
        let ctl = MixerControl::new(vec![Strip::new("mic"), Strip::new("music")]);
        ctl.set("mic", Some(0.5), Some(true), Some(80)).unwrap();
        ctl.replace_strips(vec![Strip::new("bars-tone"), Strip::new("mic")]);
        let s: Vec<_> = ctl.status().into_iter().map(|s| s.strip).collect();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].source, "bars-tone");
        assert_eq!((s[1].volume, s[1].mute, s[1].offset_ms), (0.5, true, 80));
        assert!(
            ctl.set("music", Some(1.0), None, None).is_err(),
            "music is gone"
        );
    }

    #[test]
    fn description_has_a_strip_per_source_and_a_silent_clock() {
        let mut mic = Strip::new("mic");
        mic.offset_ms = 120;
        mic.volume = 0.5;
        let ctl = Arc::new(MixerControl::new(vec![mic, Strip::new("music")]));
        let d = MixerUnit::new(ctl).description();
        assert!(
            d.starts_with("audiomixer name=mix ! audio/x-raw,format=F32LE"),
            "{d}"
        );
        assert!(
            d.contains("interaudiosink sync=false channel=cw-program-audio"),
            "unsynced: {d}"
        );
        assert!(d.contains("audiotestsrc is-live=true wave=silence"), "{d}");
        assert!(
            d.contains("interaudiosrc channel=cw-audio-mic")
                && d.contains("interaudiosrc channel=cw-audio-music"),
            "{d}"
        );
        assert!(d.contains("volume name=vol0 volume=0.5 mute=false"), "{d}");
        assert!(d.contains("queue name=delay0 max-size-time=0 max-size-buffers=0 max-size-bytes=0 min-threshold-time=120000000"), "{d}");
    }

    #[test]
    fn a_strip_off_program_is_silent_but_keeps_its_own_mute() {
        let ctl = Arc::new(MixerControl::new(vec![
            Strip::new("mic"),
            Strip::new("music").with_volume(0.3),
        ]));
        ctl.set_on_air(&[("music", false), ("ghost", true)]);
        assert_eq!(ctl.on_air("music"), Some(false));
        let d = MixerUnit::new(ctl.clone()).description();
        assert!(d.contains("volume name=vol0 volume=1 mute=false"), "{d}");
        assert!(d.contains("volume name=vol1 volume=0.3 mute=true"), "{d}");
        assert!(
            !ctl.status()[1].strip.mute,
            "the operator's mute is untouched"
        );
        ctl.set_on_air(&[("music", true)]);
        assert!(
            MixerUnit::new(ctl)
                .description()
                .contains("vol1 volume=0.3 mute=false")
        );
    }

    #[test]
    fn settings_clamp_and_unknown_strips_error() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        let s = ctl.set("mic", Some(9.0), Some(true), Some(5000)).unwrap();
        assert_eq!((s.volume, s.mute, s.offset_ms), (4.0, true, 2000));
        let s = ctl.set("mic", None, Some(false), None).unwrap();
        assert_eq!((s.volume, s.mute), (4.0, false), "unset fields are kept");
        assert!(ctl.set("ghost", Some(1.0), None, None).is_err());
    }

    #[test]
    fn peaks_report_in_dbfs_and_expire() {
        let ctl = MixerControl::new(vec![Strip::new("mic")]);
        assert_eq!(ctl.status()[0].peak_db, f64::NEG_INFINITY);
        ctl.record_peak(0, 0.5);
        let db = ctl.status()[0].peak_db;
        assert!((db - -6.02).abs() < 0.01, "{db}");
        let buf: Vec<u8> = [0.25f32, -0.75, 0.1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(peak_f32(&buf), 0.75);
    }
}
