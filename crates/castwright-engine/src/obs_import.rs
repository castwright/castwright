// SPDX-License-Identifier: AGPL-3.0-or-later
//! `castwright-engine import-obs`: turn an OBS scene collection into a Castwright config.

use std::path::Path;

use castwright_core::config::Config;
use castwright_core::import_obs::{self, FileProbe, Probe};
use castwright_core::model::{Canvas, SourceKind};

/// Reads sizes the collection leaves out: images from their headers, V4L2 devices from
/// `v4l2-ctl` (the format they're set to now).
pub struct SystemProbe;

impl Probe for SystemProbe {
    fn video_size(&self, kind: &SourceKind) -> Option<(u32, u32)> {
        match kind {
            SourceKind::V4l2 { device, .. } => {
                let out = std::process::Command::new("v4l2-ctl")
                    .args(["-d", device, "--get-fmt-video"])
                    .output()
                    .ok()?;
                v4l2_size(&String::from_utf8_lossy(&out.stdout))
            }
            other => FileProbe.video_size(other),
        }
    }

    fn stable_device(&self, device: &str) -> Option<String> {
        stable_link(Path::new("/dev/v4l/by-id"), Path::new(device))
    }
}

/// The link in `dir` that points at `device`, preferring a camera's first interface
/// (`-video-index0`).
pub fn stable_link(dir: &Path, device: &Path) -> Option<String> {
    let target = std::fs::canonicalize(device).ok()?;
    let mut links: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| std::fs::canonicalize(p).is_ok_and(|t| t == target))
        .collect();
    links.sort_by_key(|p| !p.to_string_lossy().ends_with("-video-index0"));
    links.first().map(|p| p.to_string_lossy().into_owned())
}

/// The plugin origins to map for the plugins installed in the engine's plugins folder.
fn installed_plugin_origins() -> Vec<(String, String)> {
    let registry = castwright_core::plugins::Registry::new(
        crate::plugins::dir(),
        Default::default(),
        Default::default(),
    );
    import_obs::plugin_origins(
        registry
            .plugins()
            .iter()
            .filter(|p| p.manifest.is_some())
            .map(|p| (p.id.as_str(), None)),
    )
}

/// `Width/Height : 1280/720` from `v4l2-ctl --get-fmt-video`.
pub fn v4l2_size(text: &str) -> Option<(u32, u32)> {
    let line = text.lines().find(|l| l.contains("Width/Height"))?;
    let (w, h) = line.split(':').nth(1)?.trim().split_once('/')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

const USAGE: &str = "usage: castwright-engine import-obs <collection.json> [--profile <basic.ini>] [--base <castwright.toml>] [--plugin-urls]";

/// Print the imported config on stdout and what didn't carry over on stderr. `--base` keeps
/// that config's encoders and outputs; `--profile` takes the canvas from an OBS profile;
/// `--plugin-urls` points browser sources at installed plugins' ports (duplexchat's
/// `http://127.0.0.1:3131/…`) as `plugin://` URLs instead (#239).
pub fn run(args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let mut collection = None;
    let (mut profile, mut base) = (None, None);
    let mut plugin_urls = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--profile" => profile = Some(*it.next().ok_or(USAGE)?),
            "--base" => base = Some(*it.next().ok_or(USAGE)?),
            "--plugin-urls" => plugin_urls = true,
            p if collection.is_none() && !p.starts_with("--") => collection = Some(p),
            _ => return Err(USAGE.into()),
        }
    }
    let collection = collection.ok_or(USAGE)?;
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(collection)?)?;
    let base = base.map(|b| Config::load(Path::new(b))).transpose()?;
    let canvas = match profile {
        Some(p) => import_obs::canvas_from_basic_ini(&std::fs::read_to_string(p)?)
            .ok_or("the profile has no [Video] base resolution and frame rate")?,
        None => {
            let fps = base.as_ref().map_or(60, |b| b.canvas.fps);
            match (
                json["resolution"]["x"].as_u64(),
                json["resolution"]["y"].as_u64(),
            ) {
                (Some(w), Some(h)) => Canvas {
                    width: w as u32,
                    height: h as u32,
                    fps,
                    ..Canvas::default()
                },
                _ => base.as_ref().map(|b| b.canvas.clone()).unwrap_or_default(),
            }
        }
    };
    let out = import_obs::import(&json, canvas, &SystemProbe);
    let mut config = out.config;
    let mut notes = out.notes;
    if plugin_urls {
        notes.extend(import_obs::map_plugin_urls(
            &mut config,
            &installed_plugin_origins(),
        ));
    }
    if let Some(b) = base {
        config.encoders = b.encoders;
        config.outputs = b.outputs;
        config.extra = b.extra;
    }
    for e in &mut config.encoders {
        if e.fps > config.canvas.fps {
            notes.push(format!(
                "encoder `{}`: {} fps lowered to the canvas's {} fps (an encode can't outrun the canvas)",
                e.id, e.fps, config.canvas.fps
            ));
            e.fps = config.canvas.fps;
        }
    }
    let name = json["name"].as_str().unwrap_or("OBS");
    print!(
        "# Imported from the OBS scene collection \"{name}\" by `castwright-engine import-obs`.\n\n{}",
        config.to_toml()?
    );
    for n in &notes {
        eprintln!("note: {n}");
    }
    let problems = config.validate();
    for p in &problems {
        eprintln!("problem: {p}");
    }
    eprintln!(
        "imported {} scenes and {} sources; {} notes",
        config.scenes.len(),
        config.sources.len(),
        notes.len()
    );
    if problems.is_empty() {
        Ok(())
    } else {
        Err("the imported config doesn't validate".into())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_v4l2_ctl_sizes() {
        let text =
            "Format Video Capture:\n\tWidth/Height      : 1280/720\n\tPixel Format      : 'BGR3'\n";
        assert_eq!(super::v4l2_size(text), Some((1280, 720)));
        assert_eq!(super::v4l2_size("nothing"), None);
    }

    // `/dev/v4l/by-id` is Linux-only; the test builds its links with Unix symlinks.
    #[cfg(unix)]
    #[test]
    fn finds_the_by_id_link_for_a_device() {
        let dir = std::env::temp_dir().join(format!("cw-byid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("by-id")).unwrap();
        std::fs::write(dir.join("video0"), b"").unwrap();
        std::fs::write(dir.join("video1"), b"").unwrap();
        let link = |name: &str, to: &str| {
            std::os::unix::fs::symlink(dir.join(to), dir.join("by-id").join(name)).unwrap()
        };
        link("usb-Cam_1-video-index1", "video0");
        link("usb-Cam_1-video-index0", "video0");
        link("usb-Other-video-index0", "video1");
        let got = super::stable_link(&dir.join("by-id"), &dir.join("video0")).unwrap();
        assert!(got.ends_with("usb-Cam_1-video-index0"), "{got}");
        assert_eq!(
            super::stable_link(&dir.join("by-id"), &dir.join("nope")),
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
