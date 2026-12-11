// SPDX-License-Identifier: AGPL-3.0-or-later
//! The EMEET PIXY's smart controls (castwright/castwright#447): AI mode (tracking, privacy),
//! gesture control, the auto-privacy timer, the microphone's audio mode, and the flip and
//! auto-rotate toggles. They aren't UVC controls: the camera takes them on its vendor HID
//! interface (`/dev/hidrawN`), so EMEET's own app isn't needed.
//!
//! The protocol comes from three public notes, each checked against a real PIXY:
//! [fmeet](https://github.com/absolute-zer013/fmeet) (MIT; from a labeled EMEET Studio
//! capture), [omarchy-emeet-pixy](https://github.com/nille/omarchy-emeet-pixy) (MIT) and
//! [PixyPilot](https://github.com/Romonaga/PixyPilot). Every query here was answered by the
//! bench's PIXY (`328f:00c0`) on 2026-12-11.
//!
//! Reports are 32 bytes: `09 group channel sub 00 len_lo len_hi chunk payload…`. A reply
//! echoes `group channel sub` (with flag bits above `0x1f` in `group`) and its value from
//! byte 8.
//!
//! What the camera does that the code works around:
//! - the first report on a freshly opened node can be dropped: every query is retried;
//! - a change commits when the matching query follows it, so each set reads back;
//! - standard/tracking changes are dropped unless video streams (the engine streams it).
//!
//! Not here, on purpose: HID pan/tilt (out-of-range moves can wedge the camera until a power
//! cycle, and they leave the UVC position readout wrong — pan, tilt and zoom stay on UVC), and
//! focus metering (it needs autofocus locked and an area to aim at).

use castwright_core::device_controls::{Control, ControlKind, MenuOption};

/// The camera, as USB ids.
pub const VENDOR: u16 = 0x328f;
pub const PRODUCT: u16 = 0x00c0;
/// The usage page and usage only the PIXY's vendor HID node declares.
pub const VENDOR_USAGE: [u8; 4] = [0x05, 0x83, 0x09, 0x83];

/// The group the smart controls are shown under.
pub const GROUP: &str = "Smart";

/// Reads and writes 32-byte reports. A trait so tests can stand in a camera.
pub trait Hid: Send {
    fn write(&mut self, report: &[u8; 32]) -> Result<(), String>;
    /// The next report, or `None` after `timeout_ms` without one.
    fn read(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, String>;
}

/// A report: header `09 group channel sub`, then the payload's length (twice) and the payload.
pub fn report(group: u8, channel: u8, sub: u8, payload: &[u8]) -> [u8; 32] {
    let mut r = [0u8; 32];
    let n = payload.len().min(24);
    r[..4].copy_from_slice(&[0x09, group, channel, sub]);
    r[5..7].copy_from_slice(&(n as u16).to_le_bytes());
    r[7] = n as u8;
    r[8..8 + n].copy_from_slice(&payload[..n]);
    r
}

/// Sends a query and returns the reply's payload. Tries up to four times: a fresh node can drop
/// the first report, and the camera can answer late.
pub fn ask(
    hid: &mut dyn Hid,
    group: u8,
    channel: u8,
    sub: u8,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let q = report(group, channel, sub, payload);
    for _ in 0..4 {
        // Old replies and the camera's own pushes first.
        while hid.read(0)?.is_some() {}
        hid.write(&q)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            let Some(r) = hid.read(left.as_millis() as u64)? else {
                break;
            };
            if r.len() >= 8 && r[0] == 0x09 && (r[1] & 0x1f, r[2], r[3]) == (group, channel, sub) {
                let n = usize::from(u16::from_le_bytes([r[5], r[6]]));
                return Ok(r[8..r.len().min(8 + n)].to_vec());
            }
        }
    }
    Err(format!(
        "the PIXY didn't answer `{:02x} {group:02x} {channel:02x} {sub:02x}`",
        0x09
    ))
}

/// One smart control: how it's read and written, and how it's shown.
struct Smart {
    id: &'static str,
    name: &'static str,
    kind: fn() -> ControlKind,
    get: fn(&mut dyn Hid) -> Result<i64, String>,
    set: fn(&mut dyn Hid, i64) -> Result<(), String>,
}

fn menu(options: &[(i64, &str)]) -> ControlKind {
    ControlKind::Menu {
        options: options
            .iter()
            .map(|(value, label)| MenuOption {
                value: *value,
                label: (*label).to_string(),
            })
            .collect(),
    }
}

fn byte(p: &[u8], i: usize) -> Result<i64, String> {
    p.get(i)
        .map(|b| i64::from(*b))
        .ok_or_else(|| "the PIXY's answer was too short".to_string())
}

fn u8_of(v: i64) -> Result<u8, String> {
    u8::try_from(v).map_err(|_| format!("{v} doesn't fit"))
}

/// The flip and rotate toggles: `09 04 00 08 <id> <on>`, read with `09 04 00 07 <id>`.
fn feature_get(hid: &mut dyn Hid, id: u8) -> Result<i64, String> {
    byte(&ask(hid, 0x04, 0x00, 0x07, &[id])?, 1)
}

fn feature_set(hid: &mut dyn Hid, id: u8, v: i64) -> Result<(), String> {
    hid.write(&report(0x04, 0x00, 0x08, &[id, u8_of(v)?]))?;
    feature_get(hid, id).map(|_| ())
}

const MODES: &[(i64, &str)] = &[(0, "Standard"), (1, "Tracking"), (2, "Privacy")];
// fmeet's labeled capture: 1 Live, 2 Noise cancelling, 3 Original.
const AUDIO: &[(i64, &str)] = &[(1, "Live"), (2, "Noise cancelling"), (3, "Original")];
// The choices EMEET's app offers.
const PRIVACY: &[(i64, &str)] = &[(0, "Never"), (10, "10 s"), (60, "1 min"), (900, "15 min")];

const SMART: &[Smart] = &[
    Smart {
        id: "ai_mode",
        name: "AI mode",
        kind: || menu(MODES),
        get: |h| byte(&ask(h, 0x01, 0x01, 0x01, &[])?, 0),
        set: |h, v| {
            h.write(&report(0x01, 0x01, 0x00, &[u8_of(v)?]))?;
            // Commits when the query follows.
            ask(h, 0x01, 0x01, 0x01, &[]).map(|_| ())
        },
    },
    Smart {
        id: "gesture_control",
        name: "Gesture control",
        kind: || ControlKind::Bool,
        get: |h| byte(&ask(h, 0x04, 0x02, 0x01, &[0x02])?, 1),
        set: |h, v| {
            h.write(&report(0x04, 0x02, 0x00, &[0x02, u8_of(v)?]))?;
            ask(h, 0x04, 0x02, 0x01, &[0x02]).map(|_| ())
        },
    },
    Smart {
        id: "auto_privacy_s",
        name: "Privacy when no one's there",
        kind: || menu(PRIVACY),
        get: |h| {
            let p = ask(h, 0x02, 0x01, 0x01, &[])?;
            let b: [u8; 4] = p
                .get(..4)
                .and_then(|s| s.try_into().ok())
                .ok_or("the PIXY's answer was too short")?;
            Ok(i64::from(u32::from_le_bytes(b)))
        },
        set: |h, v| {
            let s = u32::try_from(v).map_err(|_| format!("{v} s doesn't fit"))?;
            h.write(&report(0x02, 0x01, 0x00, &s.to_le_bytes()))?;
            ask(h, 0x02, 0x01, 0x01, &[]).map(|_| ())
        },
    },
    Smart {
        id: "audio_mode",
        name: "Microphone mode",
        kind: || menu(AUDIO),
        get: |h| byte(&ask(h, 0x05, 0x00, 0x04, &[])?, 0),
        set: |h, v| {
            h.write(&report(0x05, 0x00, 0x03, &[u8_of(v)?]))?;
            ask(h, 0x05, 0x00, 0x04, &[]).map(|_| ())
        },
    },
    Smart {
        id: "flip_vertical",
        name: "Flip vertically",
        kind: || ControlKind::Bool,
        get: |h| feature_get(h, 0x01),
        set: |h, v| feature_set(h, 0x01, v),
    },
    Smart {
        id: "flip_horizontal",
        name: "Flip horizontally",
        kind: || ControlKind::Bool,
        get: |h| feature_get(h, 0x02),
        set: |h, v| feature_set(h, 0x02, v),
    },
    Smart {
        id: "auto_rotate",
        name: "Turn the picture when upside down",
        kind: || ControlKind::Bool,
        get: |h| feature_get(h, 0x04),
        set: |h, v| feature_set(h, 0x04, v),
    },
];

/// Whether `id` is one of the smart controls.
pub fn is_smart(id: &str) -> bool {
    SMART.iter().any(|s| s.id == id)
}

/// The smart controls and their values now. One that doesn't answer is left out.
pub fn list(hid: &mut dyn Hid) -> Vec<Control> {
    let mut out = Vec::new();
    for s in SMART {
        let Ok(v) = (s.get)(hid) else { continue };
        let mut kind = (s.kind)();
        // A value the menu doesn't offer (a timer EMEET's app didn't set, mode 3 before
        // video streams) is shown as it is rather than hidden.
        if let ControlKind::Menu { options } = &mut kind
            && !options.iter().any(|o| o.value == v)
        {
            options.push(MenuOption {
                value: v,
                label: if s.id == "ai_mode" && v == 3 {
                    "Starting (no video yet)".into()
                } else {
                    v.to_string()
                },
            });
        }
        out.push(Control {
            id: s.id.into(),
            name: s.name.into(),
            group: GROUP.into(),
            kind,
            default: None,
            value: Some(v),
            inactive: false,
            read_only: false,
            decimals: None,
            unit: None,
        });
    }
    out
}

/// Sets one smart control, and reads it back: a dropped report is sent again, up to three
/// times in all.
pub fn set(hid: &mut dyn Hid, id: &str, v: i64) -> Result<(), String> {
    let s = SMART
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("the PIXY has no smart control `{id}`"))?;
    let mut now = None;
    for _ in 0..3 {
        (s.set)(hid, v)?;
        now = Some((s.get)(hid)?);
        if now == Some(v) {
            return Ok(());
        }
    }
    Err(format!(
        "the PIXY kept {} for {id} instead of {v}",
        now.unwrap_or_default()
    ))
}

#[cfg(target_os = "linux")]
pub use linux::{HidRaw, node_for};

/// A V4L2 backend with the PIXY's smart controls added for a PIXY's video device.
#[cfg(target_os = "linux")]
pub struct WithSmart<C>(pub C);

#[cfg(target_os = "linux")]
impl<C: crate::v4l2_controls::Controls> crate::v4l2_controls::Controls for WithSmart<C> {
    fn list(&self, device: &str) -> Result<Vec<Control>, String> {
        let mut out = self.0.list(device)?;
        if let Some(node) = node_for(device) {
            match HidRaw::open_primed(&node) {
                Ok(mut h) => out.extend(list(&mut h)),
                Err(e) => warn_once(&e),
            }
        }
        Ok(out)
    }

    fn set(&self, device: &str, values: &[(String, i64)]) -> Result<(), String> {
        let (smart, rest): (Vec<_>, Vec<_>) =
            values.iter().cloned().partition(|(id, _)| is_smart(id));
        self.0.set(device, &rest)?;
        if smart.is_empty() {
            return Ok(());
        }
        let node = node_for(device)
            .ok_or_else(|| format!("{device} isn't a PIXY with its smart controls"))?;
        let mut h = HidRaw::open_primed(&node)?;
        for (id, v) in smart {
            set(&mut h, &id, v)?;
        }
        Ok(())
    }
}

/// Says once per run that the PIXY's smart controls are out of reach.
#[cfg(target_os = "linux")]
fn warn_once(why: &str) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::warn!("{why}"));
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};

    use super::{Hid, PRODUCT, VENDOR, VENDOR_USAGE};

    /// The USB device a sysfs path sits under: the first ancestor with an `idVendor`.
    fn usb_device(p: &Path) -> Option<PathBuf> {
        let mut p = std::fs::canonicalize(p).ok()?;
        loop {
            if p.join("idVendor").exists() {
                return Some(p);
            }
            if !p.pop() {
                return None;
            }
        }
    }

    fn hex_id(p: &Path, f: &str) -> Option<u16> {
        u16::from_str_radix(std::fs::read_to_string(p.join(f)).ok()?.trim(), 16).ok()
    }

    /// The PIXY's vendor HID node for the video device `video` (`/dev/video0` or a
    /// `/dev/v4l/by-id/…` link), if `video` is a PIXY: the `hidraw` node on the same USB
    /// device whose report descriptor declares the vendor usage.
    pub fn node_for(video: &str) -> Option<PathBuf> {
        let dev = std::fs::canonicalize(video).ok()?;
        let name = dev.file_name()?.to_str()?;
        let usb = usb_device(
            &Path::new("/sys/class/video4linux")
                .join(name)
                .join("device"),
        )?;
        if (hex_id(&usb, "idVendor"), hex_id(&usb, "idProduct")) != (Some(VENDOR), Some(PRODUCT)) {
            return None;
        }
        for entry in std::fs::read_dir("/sys/class/hidraw").ok()?.flatten() {
            let d = entry.path().join("device");
            if usb_device(&d).as_ref() != Some(&usb) {
                continue;
            }
            let desc = std::fs::read(d.join("report_descriptor")).unwrap_or_default();
            if desc.windows(4).any(|w| w == VENDOR_USAGE) {
                return Some(Path::new("/dev").join(entry.file_name()));
            }
        }
        None
    }

    /// An open `hidraw` node.
    pub struct HidRaw(std::fs::File);

    impl HidRaw {
        /// Opens `node` and sends a throwaway query: a freshly opened node can drop its first
        /// report, and that mustn't be a change.
        pub fn open_primed(node: &Path) -> Result<Self, String> {
            let mut h = Self::open(node)?;
            let _ = super::ask(&mut h, 0x01, 0x01, 0x01, &[]);
            Ok(h)
        }

        pub fn open(node: &Path) -> Result<Self, String> {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(node)
                .map(Self)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        format!(
                            "no access to {} (the PIXY's smart controls): it needs a udev rule \
                             giving your user access",
                            node.display()
                        )
                    } else {
                        format!("can't open {}: {e}", node.display())
                    }
                })
        }
    }

    impl Hid for HidRaw {
        fn write(&mut self, report: &[u8; 32]) -> Result<(), String> {
            self.0
                .write_all(report)
                .map_err(|e| format!("writing to the PIXY: {e}"))
        }

        fn read(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, String> {
            let ready = {
                let fd = self.0.as_fd();
                let mut fds = [rustix::event::PollFd::new(
                    &fd,
                    rustix::event::PollFlags::IN,
                )];
                let t = rustix::event::Timespec {
                    tv_sec: (timeout_ms / 1000) as i64,
                    tv_nsec: ((timeout_ms % 1000) * 1_000_000) as i64,
                };
                rustix::event::poll(&mut fds, Some(&t))
                    .map_err(|e| format!("waiting on the PIXY: {e}"))?
            };
            if ready == 0 {
                return Ok(None);
            }
            let mut buf = [0u8; 64];
            let n = self
                .0
                .read(&mut buf)
                .map_err(|e| format!("reading from the PIXY: {e}"))?;
            Ok(Some(buf[..n].to_vec()))
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::{BTreeMap, VecDeque};

    use super::Hid;

    /// A PIXY on the wire, as the bench's answered on 2026-12-11: it drops the first report,
    /// answers queries with the group echoed in byte 1, and keeps what's set.
    pub struct FakePixy {
        pub state: BTreeMap<&'static str, u32>,
        pub writes: Vec<Vec<u8>>,
        replies: VecDeque<Vec<u8>>,
        dropped_first: bool,
    }

    impl FakePixy {
        pub fn new() -> Self {
            Self {
                state: BTreeMap::from([
                    ("mode", 1),
                    ("gesture", 1),
                    ("audio", 2),
                    ("privacy", 0),
                    ("f1", 0),
                    ("f2", 0),
                    ("f4", 0),
                ]),
                writes: Vec::new(),
                replies: VecDeque::new(),
                dropped_first: false,
            }
        }

        fn answer(&mut self, head: [u8; 4], payload: &[u8]) {
            let mut r = vec![0u8; 32];
            r[..4].copy_from_slice(&head);
            r[5..7].copy_from_slice(&(payload.len() as u16).to_le_bytes());
            r[7] = payload.len() as u8;
            r[8..8 + payload.len()].copy_from_slice(payload);
            self.replies.push_back(r);
        }
    }

    impl Hid for FakePixy {
        fn write(&mut self, r: &[u8; 32]) -> Result<(), String> {
            if !self.dropped_first {
                self.dropped_first = true;
                return Ok(());
            }
            self.writes.push(r.to_vec());
            let p = &r[8..];
            match (r[1], r[2], r[3]) {
                (0x01, 0x01, 0x00) => {
                    self.state.insert("mode", u32::from(p[0]));
                }
                (0x01, 0x01, 0x01) => {
                    let v = self.state["mode"] as u8;
                    self.answer([0x09, 0x01, 0x01, 0x01], &[v]);
                }
                (0x04, 0x02, 0x00) => {
                    self.state.insert("gesture", u32::from(p[1]));
                }
                (0x04, 0x02, 0x01) => {
                    let v = self.state["gesture"] as u8;
                    self.answer([0x09, 0x04, 0x02, 0x01], &[0x02, v]);
                }
                (0x05, 0x00, 0x03) => {
                    self.state.insert("audio", u32::from(p[0]));
                }
                (0x05, 0x00, 0x04) => {
                    let v = self.state["audio"] as u8;
                    self.answer([0x09, 0x05, 0x00, 0x04], &[v]);
                }
                (0x02, 0x01, 0x00) => {
                    self.state
                        .insert("privacy", u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
                }
                (0x02, 0x01, 0x01) => {
                    let v = self.state["privacy"].to_le_bytes();
                    self.answer([0x09, 0x02, 0x01, 0x01], &v);
                }
                (0x04, 0x00, 0x08) => {
                    let key = match p[0] {
                        1 => "f1",
                        2 => "f2",
                        _ => "f4",
                    };
                    self.state.insert(key, u32::from(p[1]));
                }
                (0x04, 0x00, 0x07) => {
                    let key = match p[0] {
                        1 => "f1",
                        2 => "f2",
                        _ => "f4",
                    };
                    let v = self.state[key] as u8;
                    self.answer([0x09, 0x04, 0x00, 0x07], &[p[0], v]);
                }
                _ => {}
            }
            Ok(())
        }

        fn read(&mut self, _: u64) -> Result<Option<Vec<u8>>, String> {
            Ok(self.replies.pop_front())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakePixy;
    use super::*;

    #[test]
    fn reports_are_laid_out_as_the_camera_wants() {
        // pixy-track's mode set, byte for byte.
        let r = report(0x01, 0x01, 0x00, &[1]);
        assert_eq!(
            &r[..9],
            &[0x09, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x01]
        );
        assert!(r[9..].iter().all(|b| *b == 0));
        // And a query with no payload is the header and zeros.
        assert_eq!(
            &report(0x01, 0x01, 0x01, &[])[..8],
            &[0x09, 1, 1, 1, 0, 0, 0, 0]
        );
    }

    #[test]
    fn reads_what_the_bench_pixy_said() {
        let mut cam = FakePixy::new();
        let c = list(&mut cam);
        let v = |id: &str| c.iter().find(|c| c.id == id).and_then(|c| c.value);
        assert_eq!(v("ai_mode"), Some(1));
        assert_eq!(v("gesture_control"), Some(1));
        assert_eq!(v("audio_mode"), Some(2));
        assert_eq!(v("auto_privacy_s"), Some(0));
        assert_eq!(v("flip_horizontal"), Some(0));
        assert_eq!(c.len(), 7);
        assert!(c.iter().all(|c| c.group == GROUP));
    }

    #[test]
    fn a_set_is_followed_by_its_query() {
        let mut cam = FakePixy::new();
        set(&mut cam, "ai_mode", 0).unwrap();
        set(&mut cam, "auto_privacy_s", 60).unwrap();
        set(&mut cam, "flip_horizontal", 1).unwrap();
        assert_eq!(cam.state["mode"], 0);
        assert_eq!(cam.state["privacy"], 60);
        assert_eq!(cam.state["f2"], 1);
        let heads: Vec<[u8; 4]> = cam
            .writes
            .iter()
            .map(|w| [w[0], w[1], w[2], w[3]])
            .collect();
        let set_at = heads
            .iter()
            .position(|h| *h == [0x09, 0x01, 0x01, 0x00])
            .unwrap();
        assert_eq!(
            heads[set_at + 1],
            [0x09, 0x01, 0x01, 0x01],
            "the mode query commits it"
        );
        assert!(
            set(&mut cam, "pan_absolute", 1).is_err(),
            "pan stays on UVC"
        );
    }

    #[test]
    fn a_dropped_set_is_sent_again() {
        // The fake drops the very first report, which here is the set itself.
        let mut cam = FakePixy::new();
        set(&mut cam, "audio_mode", 3).unwrap();
        assert_eq!(cam.state["audio"], 3);
    }

    #[test]
    fn an_unoffered_value_still_shows() {
        let mut cam = FakePixy::new();
        cam.state.insert("mode", 3);
        cam.state.insert("privacy", 300);
        let c = list(&mut cam);
        let options = |id: &str| match &c.iter().find(|c| c.id == id).unwrap().kind {
            ControlKind::Menu { options } => options.clone(),
            _ => panic!(),
        };
        assert!(
            options("ai_mode")
                .iter()
                .any(|o| o.value == 3 && o.label.contains("no video"))
        );
        assert!(options("auto_privacy_s").iter().any(|o| o.value == 300));
    }

    #[test]
    fn a_camera_that_doesnt_answer_offers_nothing() {
        struct Silent;
        impl Hid for Silent {
            fn write(&mut self, _: &[u8; 32]) -> Result<(), String> {
                Ok(())
            }
            fn read(&mut self, _: u64) -> Result<Option<Vec<u8>>, String> {
                Ok(None)
            }
        }
        assert!(list(&mut Silent).is_empty());
    }

    /// The bench's PIXY found from its video device, as the engine finds it:
    /// `CASTWRIGHT_TEST_PIXY_VIDEO=/dev/video0` (and, to check the answer,
    /// `CASTWRIGHT_TEST_PIXY_HID=/dev/hidraw4`). Reads sysfs only.
    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_pixys_hid_node_from_its_video_device() {
        let Some(video) = std::env::var_os("CASTWRIGHT_TEST_PIXY_VIDEO") else {
            return;
        };
        let found = node_for(&video.to_string_lossy());
        if let Some(want) = std::env::var_os("CASTWRIGHT_TEST_PIXY_HID") {
            assert_eq!(found.as_deref(), Some(std::path::Path::new(&want)));
        } else {
            assert!(found.is_some());
        }
        // Another camera isn't a PIXY.
        assert_eq!(node_for("/dev/null"), None);
    }

    /// The bench's PIXY: `CASTWRIGHT_TEST_PIXY_HID=/dev/hidraw4`, with access to the node.
    /// Reads everything, then turns gesture control over and back (nothing shows on camera).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_pixy_answers_and_takes_a_change() {
        let Some(node) = std::env::var_os("CASTWRIGHT_TEST_PIXY_HID") else {
            return;
        };
        let mut hid = HidRaw::open(std::path::Path::new(&node)).unwrap();
        let c = list(&mut hid);
        assert_eq!(c.len(), 7, "{c:#?}");
        let was = c
            .iter()
            .find(|c| c.id == "gesture_control")
            .unwrap()
            .value
            .unwrap();
        set(&mut hid, "gesture_control", 1 - was).unwrap();
        let now = list(&mut hid)
            .into_iter()
            .find(|c| c.id == "gesture_control")
            .unwrap();
        set(&mut hid, "gesture_control", was).unwrap();
        assert_eq!(now.value, Some(1 - was));
        let back = list(&mut hid)
            .into_iter()
            .find(|c| c.id == "gesture_control")
            .unwrap();
        assert_eq!(back.value, Some(was));
    }
}
