// SPDX-License-Identifier: AGPL-3.0-or-later
//! A `pipewire-audio` source that fails because its input is gone says so, instead of
//! GStreamer's "won't play: Element failed to change its state" (castwright#466).

use castwright_core::model::{Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};

/// Why an input won't open, given its node: `None` when that's not the reason.
pub type Explain = Box<dyn Fn(&str) -> Option<String> + Send>;

/// `unit`, its failures explained when its input is missing. Other sources come back as they
/// are.
pub fn explained(source: &Source, unit: Box<dyn Unit>) -> Box<dyn Unit> {
    with_explain(
        source,
        unit,
        Box::new(castwright_media::audio_devices::missing_input),
    )
}

pub fn with_explain(source: &Source, unit: Box<dyn Unit>, explain: Explain) -> Box<dyn Unit> {
    match &source.kind {
        SourceKind::PipewireAudio { node } => Box::new(Explained {
            inner: unit,
            node: node.clone(),
            explain,
        }),
        _ => unit,
    }
}

struct Explained {
    inner: Box<dyn Unit>,
    node: String,
    explain: Explain,
}

impl Explained {
    fn why(&self, raw: String) -> String {
        (self.explain)(&self.node).unwrap_or(raw)
    }
}

impl Unit for Explained {
    fn start(&mut self) -> Result<(), String> {
        self.inner.start().map_err(|e| self.why(e))
    }
    fn stop(&mut self) {
        self.inner.stop();
    }
    fn health(&mut self) -> UnitHealth {
        match self.inner.health() {
            UnitHealth::Failed(e) => UnitHealth::Failed(self.why(e)),
            h => h,
        }
    }
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.inner.metrics()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fails(&'static str);
    impl Unit for Fails {
        fn start(&mut self) -> Result<(), String> {
            Err(self.0.into())
        }
        fn stop(&mut self) {}
        fn health(&mut self) -> UnitHealth {
            UnitHealth::Failed(self.0.into())
        }
    }

    fn source(kind: SourceKind) -> Source {
        let mut s: Source =
            toml::from_str("id = \"mic\"\nname = \"Mic\"\nkind = \"pipewire-audio\"\nnode = \"x\"")
                .unwrap();
        s.kind = kind;
        s
    }

    #[test]
    fn a_missing_input_replaces_gstreamers_words() {
        let mic = source(SourceKind::PipewireAudio { node: "dji".into() });
        let gone: Explain = Box::new(|n| Some(format!("{n} lost its transmitter")));
        let mut u = with_explain(&mic, Box::new(Fails("won't play")), gone);
        assert_eq!(u.start().unwrap_err(), "dji lost its transmitter");
        assert!(matches!(u.health(), UnitHealth::Failed(w) if w == "dji lost its transmitter"));

        let there: Explain = Box::new(|_| None);
        let mut u = with_explain(&mic, Box::new(Fails("won't play")), there);
        assert_eq!(
            u.start().unwrap_err(),
            "won't play",
            "something else failed"
        );
    }
}
