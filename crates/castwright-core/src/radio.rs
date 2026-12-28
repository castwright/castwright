// SPDX-License-Identifier: AGPL-3.0-or-later
//! Audio-only radio outputs (#857): Program's mix, encoded to MP3, Opus or Vorbis and sent to
//! an Icecast 2 or SHOUTcast v1 server, the way BUTT or obs-radio-output do it.
//!
//! No network code here: this is the `[[radio]]` config and its checks. The engine's source
//! client (`castwright_engine::radio`) connects and sends, and the media layer encodes.
//!
//! ```toml
//! [[radio]]
//! id = "night"
//! name = "Night radio"
//! protocol = "icecast"          # or "shoutcast" (v1)
//! host = "radio.example.net"
//! port = 8443
//! mount = "/live"               # Icecast only
//! tls = true                    # TLS or nothing: never falls back to plain text
//! username = "source"           # Icecast only; default "source"
//! codec = "mp3"                 # "mp3", "opus" or "vorbis"
//! bitrate_kbps = 192
//! mode = "cbr"                  # or "vbr"
//! sample_rate = 44100           # default 44100, 48000 for Opus
//! channels = 2
//! stream_name = "Night radio"
//! genre = "Bass"
//! public = false
//! reconnect_delay_s = 5
//! retry_limit = 10              # 0: keep trying until stopped
//! with_go_live = false          # also start and stop with Go Live
//! now_playing = "cdj"           # or "manual": Now Playing from the CDJs (#685) or only by hand
//! ```
//!
//! The source password lives in the keyring, never the config: `password_ref` names it
//! (`keyring:<service>/<account>` or `env:<VAR>`), and without one the engine reads
//! `keyring:<sign-in service>/radio-<id>`.

use serde::{Deserialize, Serialize};

use crate::model::Id;

/// One `[[radio]]` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Radio {
    pub id: Id,
    pub name: String,
    #[serde(default)]
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    /// Icecast's mount point, `/live`. SHOUTcast v1 has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mount: String,
    /// TLS to the server. On, it's TLS or an error: no fallback to plain text.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tls: bool,
    /// Icecast's source user. Default `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Where the source password is: `keyring:<service>/<account>` or `env:<VAR>`. Default:
    /// `keyring:<sign-in service>/radio-<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_ref: Option<String>,
    /// What it carries. Only Program for now; a chosen bus comes with #486.
    #[serde(default, skip_serializing_if = "RadioAudio::is_program")]
    pub audio: RadioAudio,
    #[serde(default)]
    pub codec: RadioCodec,
    #[serde(default = "default_bitrate")]
    pub bitrate_kbps: u32,
    #[serde(default, skip_serializing_if = "RateMode::is_cbr")]
    pub mode: RateMode,
    /// Hz. Default [`RadioCodec::default_sample_rate`]. Read it through [`Self::sample_rate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default = "default_channels")]
    pub channels: u32,
    /// The stream's name as directories and players show it. Default: `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// List it in the server's public directory.
    #[serde(default, skip_serializing_if = "is_false")]
    pub public: bool,
    /// Seconds between a drop and the next try. Default [`DEFAULT_RECONNECT_DELAY_S`].
    #[serde(default = "default_reconnect_delay")]
    pub reconnect_delay_s: u32,
    /// Tries in a row before giving up with an error. `0`: keep trying until stopped.
    #[serde(default = "default_retry_limit")]
    pub retry_limit: u32,
    /// Also start with Go Live and stop with off air. Its own start and stop work either way.
    #[serde(default, skip_serializing_if = "is_false")]
    pub with_go_live: bool,
    /// Where Now Playing comes from. Default [`NowPlayingFrom::Cdj`]: the CDJs' track
    /// whenever the DJ listener (`[dj]`, #685) hears one, else only what's pushed by hand.
    #[serde(default, skip_serializing_if = "NowPlayingFrom::is_cdj")]
    pub now_playing: NowPlayingFrom,
    #[serde(flatten)]
    pub extra: toml::Table,
}

pub const DEFAULT_BITRATE_KBPS: u32 = 128;
pub const DEFAULT_RECONNECT_DELAY_S: u32 = 5;
pub const DEFAULT_RETRY_LIMIT: u32 = 10;
/// Icecast's source user unless `username` says otherwise.
pub const DEFAULT_USERNAME: &str = "source";

fn default_bitrate() -> u32 {
    DEFAULT_BITRATE_KBPS
}
fn default_channels() -> u32 {
    2
}
fn default_reconnect_delay() -> u32 {
    DEFAULT_RECONNECT_DELAY_S
}
fn default_retry_limit() -> u32 {
    DEFAULT_RETRY_LIMIT
}
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Icecast 2: HTTP `PUT` to the mount.
    #[default]
    Icecast,
    /// SHOUTcast v1: the password on the source port (the listener port + 1).
    Shoutcast,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RadioCodec {
    #[default]
    Mp3,
    /// Opus in Ogg.
    Opus,
    /// Vorbis in Ogg.
    Vorbis,
}

impl RadioCodec {
    /// The stream's `Content-Type`.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Opus | Self::Vorbis => "audio/ogg",
        }
    }

    pub fn default_sample_rate(self) -> u32 {
        match self {
            Self::Opus => 48_000,
            Self::Mp3 | Self::Vorbis => 44_100,
        }
    }

    /// Sample rates the encoder takes.
    pub fn sample_rates(self) -> &'static [u32] {
        match self {
            Self::Mp3 => &[
                8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000,
            ],
            Self::Opus => &[8_000, 12_000, 16_000, 24_000, 48_000],
            Self::Vorbis => &[
                8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000,
            ],
        }
    }
}

/// Constant or variable bitrate. Variable is an average around `bitrate_kbps` (ABR for MP3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateMode {
    #[default]
    Cbr,
    Vbr,
}

impl RateMode {
    fn is_cbr(&self) -> bool {
        *self == Self::Cbr
    }
}

/// What a radio output carries. Only Program today; a bus of its own (no mic, no alerts)
/// is the hook for #486.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RadioAudio {
    #[default]
    Program,
}

impl RadioAudio {
    fn is_program(&self) -> bool {
        *self == Self::Program
    }
}

/// Where a radio's Now Playing comes from. A push by hand (API, booth, obs-websocket) works
/// either way; with `cdj` the next track change replaces it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NowPlayingFrom {
    /// Follow the CDJs: each new track goes out as `Artist - Title` while the radio is live.
    /// With `[dj] enabled` the DJ listener runs while such a radio does, stream or not; with
    /// `[dj]` off nothing comes, so it's the same as `manual`.
    #[default]
    Cdj,
    /// Only what's pushed by hand.
    Manual,
}

impl NowPlayingFrom {
    fn is_cdj(&self) -> bool {
        *self == Self::Cdj
    }
}

impl Radio {
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
            .unwrap_or_else(|| self.codec.default_sample_rate())
    }

    pub fn username(&self) -> &str {
        self.username.as_deref().unwrap_or(DEFAULT_USERNAME)
    }

    pub fn stream_name(&self) -> &str {
        self.stream_name.as_deref().unwrap_or(&self.name)
    }

    /// The keyring account the password lives under when there's no `password_ref`.
    pub fn default_password_account(&self) -> String {
        format!("radio-{}", self.id)
    }

    /// Everything wrong with this output, said in full.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let me = format!("radio `{}`", self.id);
        if self.host.trim().is_empty() {
            out.push(format!("{me}: `host` is empty"));
        }
        if self.host.contains(['/', ' ', ':']) && !self.host.starts_with('[') {
            out.push(format!(
                "{me}: `host` is a name or address, without a scheme, path or port"
            ));
        }
        if self.port == 0 {
            out.push(format!("{me}: `port` is 0"));
        }
        if self.protocol == Protocol::Shoutcast && self.port == u16::MAX {
            out.push(format!(
                "{me}: SHOUTcast's source port is `port` + 1, so `port` can't be 65535"
            ));
        }
        if self.protocol == Protocol::Icecast {
            let m = &self.mount;
            if !m.starts_with('/') || m.len() < 2 {
                out.push(format!(
                    "{me}: `mount` is the Icecast mount point, like `/live`"
                ));
            } else if m
                .chars()
                .any(|c| c.is_whitespace() || "?#%\"<>\\".contains(c))
            {
                out.push(format!(
                    "{me}: `mount` `{m}` has a character a URL path can't"
                ));
            }
        }
        if !(8..=512).contains(&self.bitrate_kbps) {
            out.push(format!(
                "{me}: `bitrate_kbps` is {}; use 8 to 512",
                self.bitrate_kbps
            ));
        }
        if !(1..=2).contains(&self.channels) {
            out.push(format!("{me}: `channels` is 1 or 2, not {}", self.channels));
        }
        let rate = self.sample_rate();
        if !self.codec.sample_rates().contains(&rate) {
            out.push(format!(
                "{me}: {:?} doesn't take a {rate} Hz sample rate; use one of {:?}",
                self.codec,
                self.codec.sample_rates()
            ));
        }
        if self.reconnect_delay_s == 0 {
            out.push(format!("{me}: `reconnect_delay_s` is at least 1"));
        }
        if self.username().is_empty() || self.username().contains(':') {
            out.push(format!("{me}: `username` can't be empty or hold a `:`"));
        }
        // These go out as header lines: a line break would start a header of its own.
        let headers = [
            ("name", Some(self.name.as_str())),
            ("stream_name", self.stream_name.as_deref()),
            ("description", self.description.as_deref()),
            ("genre", self.genre.as_deref()),
            ("url", self.url.as_deref()),
            ("username", self.username.as_deref()),
        ];
        for (key, value) in headers {
            if value.is_some_and(|v| v.contains(['\r', '\n'])) {
                out.push(format!("{me}: `{key}` can't hold a line break"));
            }
        }
        out
    }
}

/// Problems across every `[[radio]]`: each one's own, and ids used twice.
pub fn problems(radios: &[Radio]) -> Vec<String> {
    let mut out: Vec<String> = radios.iter().flat_map(Radio::problems).collect();
    let mut seen = std::collections::BTreeSet::new();
    for r in radios {
        if r.id.as_str().is_empty() {
            out.push("a radio output has an empty id".into());
        } else if !seen.insert(r.id.as_str()) {
            out.push(format!("radio id `{}` is used more than once", r.id));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radio(extra: &str) -> Radio {
        toml::from_str(&format!(
            "id = \"night\"\nname = \"Night\"\nhost = \"radio.example.net\"\nport = 8000\nmount = \"/live\"\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn a_bare_radio_takes_the_defaults_and_writes_none_of_them_back() {
        let r = radio("");
        assert_eq!(r.protocol, Protocol::Icecast);
        assert_eq!(r.codec, RadioCodec::Mp3);
        assert_eq!(r.mode, RateMode::Cbr);
        assert_eq!(r.bitrate_kbps, 128);
        assert_eq!(r.sample_rate(), 44_100);
        assert_eq!(r.channels, 2);
        assert_eq!(r.username(), "source");
        assert_eq!(r.stream_name(), "Night");
        assert_eq!(r.reconnect_delay_s, 5);
        assert_eq!(r.retry_limit, 10);
        assert!(!r.tls && !r.public && !r.with_go_live);
        assert_eq!(r.now_playing, NowPlayingFrom::Cdj);
        assert!(r.extra.is_empty());
        assert!(r.problems().is_empty(), "{:?}", r.problems());
        let text = toml::to_string(&r).unwrap();
        for absent in [
            "tls",
            "mode",
            "audio",
            "with_go_live",
            "public",
            "now_playing",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        let back: Radio = toml::from_str(&text).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn opus_defaults_to_48k_and_refuses_44k() {
        let r = radio("codec = \"opus\"");
        assert_eq!(r.sample_rate(), 48_000);
        assert_eq!(r.codec.content_type(), "audio/ogg");
        assert!(r.problems().is_empty());
        let r = radio("codec = \"opus\"\nsample_rate = 44100");
        assert!(r.problems()[0].contains("44100 Hz"), "{:?}", r.problems());
    }

    #[test]
    fn an_unknown_codec_or_protocol_is_a_parse_error() {
        let e = toml::from_str::<Radio>(
            "id = \"a\"\nname = \"A\"\nhost = \"h\"\nport = 1\ncodec = \"aac\"",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("aac"), "{e}");
        assert!(
            toml::from_str::<Radio>(
                "id = \"a\"\nname = \"A\"\nhost = \"h\"\nport = 1\nprotocol = \"rtmp\""
            )
            .is_err()
        );
    }

    #[test]
    fn problems_name_what_to_fix() {
        let mut r = radio("bitrate_kbps = 4\nchannels = 6\nreconnect_delay_s = 0");
        r.mount = "live".into();
        let p = r.problems().join("\n");
        for want in [
            "`mount`",
            "`bitrate_kbps`",
            "`channels`",
            "`reconnect_delay_s`",
        ] {
            assert!(p.contains(want), "{want} in {p}");
        }
        let r = radio("genre = \"Bass\\r\\nX-Evil: 1\"");
        assert!(r.problems()[0].contains("line break"));
        let mut r = radio("");
        r.host = "http://radio.example.net".into();
        assert!(r.problems()[0].contains("without a scheme"));
        // SHOUTcast has no mount to check.
        let mut r = radio("protocol = \"shoutcast\"");
        r.mount.clear();
        assert!(r.problems().is_empty(), "{:?}", r.problems());
    }

    #[test]
    fn now_playing_is_cdj_or_manual() {
        let r = radio("now_playing = \"manual\"");
        assert_eq!(r.now_playing, NowPlayingFrom::Manual);
        assert!(r.extra.is_empty(), "a known key, not an extra one");
        assert!(
            toml::to_string(&r)
                .unwrap()
                .contains("now_playing = \"manual\"")
        );
        assert_eq!(
            radio("now_playing = \"cdj\"").now_playing,
            NowPlayingFrom::Cdj
        );
        assert!(
            toml::from_str::<Radio>(
                "id = \"a\"\nname = \"A\"\nhost = \"h\"\nport = 1\nnow_playing = \"spotify\""
            )
            .is_err()
        );
    }

    #[test]
    fn ids_must_be_unique() {
        let p = problems(&[radio(""), radio("")]);
        assert_eq!(p, vec!["radio id `night` is used more than once"]);
    }
}
