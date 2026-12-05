// SPDX-License-Identifier: AGPL-3.0-or-later
//! Data-bound sources (§2.13): text with `{{key}}` placeholders filled from the data channel,
//! and a picture whose address is a data-channel value. Both run in the engine, not a source
//! host: they read the engine's [`DataStore`] and touch no device or decoder.
//!
//! A frame is drawn when the unit starts and again whenever a key it shows changes, then left
//! in the mailbox; the compositors keep showing the last frame until a new one arrives. Only
//! keys the on-air whitelist allows are filled in: any other shows blank, with one warning.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use castwright_core::data::DataStore;
use castwright_core::model::TextAlign;
use castwright_core::unit::{Unit, UnitHealth};
use cosmic_text::{Align, Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache};
use gstreamer as gst;
use gstreamer_video as gst_video;

use crate::frames::Mailbox;

/// The largest side a data-bound source may have.
const MAX_SIDE: u32 = 8192;
/// The largest picture fetched for a data image.
const MAX_IMAGE: usize = 16 * 1024 * 1024;

/// What a data-bound source draws.
#[derive(Debug, Clone, PartialEq)]
pub enum Drawing {
    Text(TextStyle),
    /// The picture at the URL `key` holds, fitted into the box.
    Image {
        key: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    pub template: String,
    pub size: f32,
    /// AARRGGBB.
    pub color: u32,
    pub font: Option<String>,
    /// AARRGGBB; transparent when unset.
    pub background: Option<u32>,
    pub align: TextAlign,
}

impl Drawing {
    /// The keys this drawing shows.
    pub fn keys(&self) -> BTreeSet<String> {
        match self {
            Drawing::Text(t) => placeholders(&t.template).into_iter().collect(),
            Drawing::Image { key } => [key.clone()].into(),
        }
    }
}

/// The keys in `template`'s `{{key}}` placeholders, in order.
pub fn placeholders(template: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        keys.push(after[..end].trim().to_string());
        rest = &after[end + 2..];
    }
    keys
}

/// `template` with each `{{key}}` replaced by what `value` gives for it (blank for `None`).
pub fn fill(template: &str, value: impl Fn(&str) -> Option<serde_json::Value>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push_str(&rest[..start]);
        if let Some(v) = value(after[..end].trim()) {
            out.push_str(&show(&v));
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// A value as text: strings bare, nothing for null, anything else as JSON.
fn show(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A frame of `width`×`height` straight-alpha BGRA pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32, fill: Option<u32>) -> Self {
        let px = fill.map_or([0; 4], argb_to_bgra);
        Self {
            width,
            height,
            bgra: px.repeat((width * height) as usize),
        }
    }

    /// Lay straight-alpha `bgra` over the pixel at `x`, `y`, if it's inside.
    fn blend(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height || src[3] == 0 {
            return;
        }
        let i = ((y as u32 * self.width + x as u32) * 4) as usize;
        let dst = &mut self.bgra[i..i + 4];
        let sa = f32::from(src[3]) / 255.0;
        let da = f32::from(dst[3]) / 255.0;
        let oa = sa + da * (1.0 - sa);
        for c in 0..3 {
            let v = (f32::from(src[c]) * sa + f32::from(dst[c]) * da * (1.0 - sa)) / oa;
            dst[c] = v.round() as u8;
        }
        dst[3] = (oa * 255.0).round() as u8;
    }
}

fn argb_to_bgra(argb: u32) -> [u8; 4] {
    let [a, r, g, b] = argb.to_be_bytes();
    [b, g, r, a]
}

fn fonts() -> &'static Mutex<(FontSystem, SwashCache)> {
    static FONTS: OnceLock<Mutex<(FontSystem, SwashCache)>> = OnceLock::new();
    FONTS.get_or_init(|| Mutex::new((FontSystem::new(), SwashCache::new())))
}

/// Draw `text` in `style` into a `width`×`height` box, centred vertically.
pub fn draw_text(text: &str, style: &TextStyle, width: u32, height: u32) -> Canvas {
    let mut canvas = Canvas::new(width, height, style.background);
    let mut guard = fonts().lock().unwrap();
    let (fs, cache) = &mut *guard;
    let size = style.size.clamp(1.0, 2048.0);
    let mut buffer = Buffer::new(fs, Metrics::new(size, size * 1.2));
    buffer.set_size(Some(width as f32), None);
    let attrs = match &style.font {
        Some(f) => Attrs::new().family(Family::Name(f)),
        None => Attrs::new().family(Family::SansSerif),
    };
    let align = match style.align {
        TextAlign::Left => Align::Left,
        TextAlign::Center => Align::Center,
        TextAlign::Right => Align::Right,
    };
    buffer.set_text(text, &attrs, Shaping::Advanced, Some(align));
    buffer.shape_until_scroll(fs, false);
    let used = buffer
        .layout_runs()
        .map(|r| r.line_top + r.line_height)
        .fold(0.0f32, f32::max);
    let top = ((height as f32 - used) / 2.0).max(0.0).round() as i32;
    let [b, g, r, a] = argb_to_bgra(style.color);
    buffer.draw(fs, cache, Color::rgba(r, g, b, a), |x, y, w, h, c| {
        for dy in 0..h as i32 {
            for dx in 0..w as i32 {
                canvas.blend(x + dx, top + y + dy, [c.b(), c.g(), c.r(), c.a()]);
            }
        }
    });
    canvas
}

/// `picture` (any format `image` reads) fitted into a `width`×`height` box, centred, on
/// transparent.
pub fn draw_image(picture: &[u8], width: u32, height: u32) -> Result<Canvas, String> {
    let img = image::load_from_memory(picture)
        .map_err(|e| format!("not a picture this build reads: {e}"))?
        .into_rgba8();
    let (iw, ih) = img.dimensions();
    if iw == 0 || ih == 0 {
        return Err("an empty picture".into());
    }
    let scale = (width as f32 / iw as f32).min(height as f32 / ih as f32);
    let (fw, fh) = (
        ((iw as f32 * scale).round() as u32).clamp(1, width),
        ((ih as f32 * scale).round() as u32).clamp(1, height),
    );
    let fitted = image::imageops::resize(&img, fw, fh, image::imageops::FilterType::Triangle);
    let mut canvas = Canvas::new(width, height, None);
    let (ox, oy) = ((width - fw) / 2, (height - fh) / 2);
    for (x, y, p) in fitted.enumerate_pixels() {
        let i = (((oy + y) * width + ox + x) * 4) as usize;
        canvas.bgra[i..i + 4].copy_from_slice(&[p[2], p[1], p[0], p[3]]);
    }
    Ok(canvas)
}

/// GET `url`, which must be plain http on this machine: a data image shows what the bench
/// serves itself (benchhud's artwork), never something from the internet.
pub fn fetch_local(url: &str) -> Result<Vec<u8>, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("a data image's address must be http:// on this machine")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host = match authority.rfind(':') {
        Some(i) if !authority.ends_with(']') => &authority[..i],
        _ => authority,
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return Err("a data image's address must be on this machine (127.0.0.1)".into());
    }
    let addr = if authority.contains(':') && !authority.ends_with(']') {
        authority.replace("localhost", "127.0.0.1")
    } else {
        format!("{}:80", authority.replace("localhost", "127.0.0.1"))
    };
    let sock: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| "a data image's address must be on this machine (127.0.0.1)")?;
    let mut stream = std::net::TcpStream::connect_timeout(&sock, Duration::from_secs(2))
        .map_err(|e| format!("couldn't reach it: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    // HTTP/1.0: the reply ends when the connection closes, with no chunking to undo.
    let req = format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("couldn't ask for it: {e}"))?;
    let mut reply = Vec::new();
    stream
        .take(MAX_IMAGE as u64 + 64 * 1024)
        .read_to_end(&mut reply)
        .map_err(|e| format!("couldn't read it: {e}"))?;
    let split = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("not an HTTP reply")?;
    let head = String::from_utf8_lossy(&reply[..split]);
    let status = head.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!("the server said {status}"));
    }
    let body = reply[split + 4..].to_vec();
    if body.len() > MAX_IMAGE {
        return Err("bigger than a data image may be".into());
    }
    Ok(body)
}

/// Draw `drawing` with values from `store` (blank without one).
pub fn render(
    drawing: &Drawing,
    store: Option<&DataStore>,
    width: u32,
    height: u32,
) -> Result<Canvas, String> {
    let value = |key: &str| store.and_then(|s| s.on_air(key));
    match drawing {
        Drawing::Text(style) => Ok(draw_text(
            &fill(&style.template, value),
            style,
            width,
            height,
        )),
        Drawing::Image { key } => match value(key).as_ref().and_then(|v| v.as_str()) {
            Some(url) if !url.is_empty() => {
                fetch_local(url).and_then(|bytes| draw_image(&bytes, width, height))
            }
            _ => Ok(Canvas::new(width, height, None)),
        },
    }
}

fn sample(canvas: Canvas) -> Result<gst::Sample, String> {
    let info =
        gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgra, canvas.width, canvas.height)
            .build()
            .map_err(|e| e.to_string())?;
    let caps = info.to_caps().map_err(|e| e.to_string())?;
    let buffer = gst::Buffer::from_mut_slice(canvas.bgra);
    Ok(gst::Sample::builder().buffer(&buffer).caps(&caps).build())
}

/// A supervised data-bound source.
pub struct DataUnit {
    id: String,
    drawing: Drawing,
    width: u32,
    height: u32,
    store: Option<Arc<DataStore>>,
    mailbox: Mailbox,
    problem: Arc<Mutex<Option<String>>>,
    running: Option<(u64, Sender<()>, JoinHandle<()>)>,
    warned: bool,
}

impl DataUnit {
    pub fn new(
        id: &str,
        drawing: Drawing,
        width: u32,
        height: u32,
        store: Option<Arc<DataStore>>,
    ) -> Self {
        Self {
            id: id.into(),
            drawing,
            width: width.clamp(1, MAX_SIDE),
            height: height.clamp(1, MAX_SIDE),
            store,
            mailbox: Mailbox::default(),
            problem: Default::default(),
            running: None,
            warned: false,
        }
    }

    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }

    /// Say once which of its keys this source will never show.
    fn warn_blocked(&mut self) {
        if self.warned {
            return;
        }
        self.warned = true;
        let Some(store) = &self.store else {
            eprintln!("{}: no data channel: its values show blank", self.id);
            return;
        };
        let blocked: Vec<String> = self
            .drawing
            .keys()
            .into_iter()
            .filter(|k| !store.whitelist().allows(k))
            .collect();
        if !blocked.is_empty() {
            eprintln!(
                "{}: keys the on-air whitelist doesn't allow show blank: {}",
                self.id,
                blocked.join(", ")
            );
        }
    }
}

/// What the redraw thread needs.
struct Job {
    id: String,
    drawing: Drawing,
    width: u32,
    height: u32,
    store: Option<Arc<DataStore>>,
    mailbox: Mailbox,
    problem: Arc<Mutex<Option<String>>>,
}

fn redraw_loop(job: Job, wake: Receiver<()>) {
    let Job {
        id,
        drawing,
        width,
        height,
        store,
        mailbox,
        problem,
    } = job;
    loop {
        match render(&drawing, store.as_deref(), width, height).and_then(sample) {
            Ok(s) => {
                *mailbox.lock().unwrap() = Some(s);
                *problem.lock().unwrap() = None;
            }
            Err(e) => {
                let mut p = problem.lock().unwrap();
                if p.as_deref() != Some(e.as_str()) {
                    eprintln!("{id}: couldn't draw it: {e}");
                }
                *p = Some(e);
            }
        }
        // Wait for a change, then take every change queued behind it: one redraw covers them.
        if wake.recv().is_err() {
            return;
        }
        while wake.try_recv().is_ok() {}
    }
}

impl Unit for DataUnit {
    fn start(&mut self) -> Result<(), String> {
        self.stop();
        self.warn_blocked();
        let (tx, rx) = channel();
        let sub = match &self.store {
            Some(store) => {
                let keys = self.drawing.keys();
                let tx = tx.clone();
                let tx = Mutex::new(tx);
                store.subscribe(move |key, _| {
                    if keys.contains(key) {
                        let _ = tx.lock().unwrap().send(());
                    }
                })
            }
            None => u64::MAX,
        };
        let job = Job {
            id: self.id.clone(),
            drawing: self.drawing.clone(),
            width: self.width,
            height: self.height,
            store: self.store.clone(),
            mailbox: self.mailbox.clone(),
            problem: self.problem.clone(),
        };
        let thread = std::thread::Builder::new()
            .name(format!("data-{}", self.id))
            .spawn(move || redraw_loop(job, rx))
            .map_err(|e| e.to_string())?;
        self.running = Some((sub, tx, thread));
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((sub, tx, thread)) = self.running.take() {
            if let Some(store) = &self.store {
                store.unsubscribe(sub);
            }
            drop(tx);
            let _ = thread.join();
        }
    }

    fn health(&mut self) -> UnitHealth {
        if self.running.is_none() {
            return UnitHealth::Starting;
        }
        // A picture that can't be fetched isn't fatal: it shows blank until the value changes.
        if self.mailbox.lock().unwrap().is_some() {
            UnitHealth::Live { fps: None }
        } else if let Some(p) = self.problem.lock().unwrap().clone() {
            UnitHealth::Failed(p)
        } else {
            UnitHealth::Starting
        }
    }
}

impl Drop for DataUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::data::Whitelist;
    use serde_json::json;

    fn style(template: &str) -> TextStyle {
        TextStyle {
            template: template.into(),
            size: 32.0,
            color: 0xFFFF_FFFF,
            font: None,
            background: None,
            align: TextAlign::Left,
        }
    }

    #[test]
    fn placeholders_are_filled_from_values_and_blank_otherwise() {
        assert_eq!(
            placeholders("{{psu.watts}} W / {{ dmm.value }}"),
            ["psu.watts", "dmm.value"]
        );
        let v = |k: &str| match k {
            "psu.watts" => Some(json!("12.5")),
            "n" => Some(json!(3)),
            "nil" => Some(serde_json::Value::Null),
            _ => None,
        };
        assert_eq!(
            fill(
                "{{psu.watts}} W, {{n}}x, [{{nil}}] [{{job.customer}}] {{open",
                v
            ),
            "12.5 W, 3x, [] [] {{open"
        );
    }

    #[test]
    fn blending_lays_straight_alpha_over_what_is_there() {
        let mut c = Canvas::new(1, 1, Some(0xFF00_0000)); // opaque black
        c.blend(0, 0, [255, 255, 255, 128]);
        assert_eq!(c.bgra, [128, 128, 128, 255]);
        let mut t = Canvas::new(1, 1, None);
        t.blend(0, 0, [0, 0, 255, 128]);
        assert_eq!(t.bgra, [0, 0, 255, 128]);
        t.blend(5, 5, [1, 2, 3, 255]); // outside: ignored
    }

    #[test]
    fn text_draws_only_whitelisted_values() {
        let store = DataStore::new(Whitelist::new(["psu.*"]));
        store.set("psu.watts", json!("88.8"), "test").unwrap();
        store.set("job.customer", json!("88.8"), "test").unwrap();
        let ink = |c: &Canvas| c.bgra.chunks(4).filter(|p| p[3] > 0).count();
        let shown = render(
            &Drawing::Text(style("{{psu.watts}}")),
            Some(&store),
            320,
            64,
        )
        .unwrap();
        let blocked = render(
            &Drawing::Text(style("{{job.customer}}")),
            Some(&store),
            320,
            64,
        )
        .unwrap();
        assert!(ink(&shown) > 50, "the value was drawn");
        assert_eq!(ink(&blocked), 0, "a key off the whitelist draws nothing");
    }

    #[test]
    fn images_are_fitted_and_centred() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(4, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let c = draw_image(&png, 8, 8).unwrap();
        // 4×2 fits 8×4, centred: rows 2–5 are red, the rest transparent.
        let at = |x: u32, y: u32| &c.bgra[((y * 8 + x) * 4) as usize..][..4];
        assert_eq!(at(0, 0), [0, 0, 0, 0]);
        assert_eq!(at(3, 3), [0, 0, 255, 255]);
        assert_eq!(at(7, 7), [0, 0, 0, 0]);
    }

    #[test]
    fn data_images_only_come_from_this_machine() {
        for url in [
            "https://127.0.0.1/a.png",
            "http://example.com/a.png",
            "http://10.0.0.1/a.png",
            "file:///etc/passwd",
        ] {
            assert!(fetch_local(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_unit_redraws_when_its_key_changes() {
        gst::init().unwrap();
        let store = Arc::new(DataStore::new(Whitelist::new(["psu.*"])));
        store.set("psu.watts", json!("1"), "test").unwrap();
        let mut unit = DataUnit::new(
            "watts",
            Drawing::Text(style("{{psu.watts}}")),
            200,
            50,
            Some(store.clone()),
        );
        unit.start().unwrap();
        // The first draw loads the system's fonts, which takes a while on a cold machine.
        let frame = |unit: &DataUnit| {
            for _ in 0..750 {
                if let Some(s) = unit.mailbox().lock().unwrap().clone() {
                    return s.buffer_owned().unwrap();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("no frame");
        };
        let first = frame(&unit);
        assert!(matches!(unit.health(), UnitHealth::Live { .. }));
        store.set("psu.other", json!("x"), "test").unwrap();
        store.set("psu.watts", json!("1000"), "test").unwrap();
        let mut changed = false;
        for _ in 0..100 {
            if frame(&unit).as_ptr() != first.as_ptr() {
                changed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(changed, "a new frame after psu.watts changed");
        unit.stop();
        store.set("psu.watts", json!("2"), "test").unwrap(); // no one listening: no panic
    }
}
