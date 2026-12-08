// SPDX-License-Identifier: AGPL-3.0-or-later
//! `.cwtheme` theme packages (castwright/castwright#177): a zip that carries a theme's own
//! fonts and images, so a shared theme never has to fetch anything.
//!
//! ```text
//! midnight.cwtheme
//! ├── theme.cwtheme.toml      the theme (castwright_core::theme), required
//! ├── fonts/plex.woff2        woff2, woff, ttf or otf
//! └── images/grain.png        png, jpeg, gif or webp (never SVG: it can carry script)
//! ```
//!
//! The theme refers to them by relative path: `[[faces]] src = "fonts/plex.woff2"` and
//! `url(images/grain.png)` in its CSS. A package is untrusted, so [`unpack`] refuses:
//!
//! - any path that isn't `theme.cwtheme.toml`, `fonts/<file>` or `images/<file>`: no `..`, no
//!   absolute paths, no backslashes, no deeper folders;
//! - symlinks and encrypted entries;
//! - a file whose type isn't on the list, by name *and* by its first bytes;
//! - more than [`MAX_ENTRIES`] entries, a file over [`MAX_ASSET`], an archive over
//!   [`MAX_PACK`], or more than [`MAX_UNPACKED`] once unzipped: sizes are counted as the bytes
//!   come out, not taken from the headers, so a zip bomb stops at the cap.
//!
//! A package installs as `<themes>/<id>.cwtheme.toml` plus `<themes>/<id>/fonts/…` and
//! `<themes>/<id>/images/…`, and the engine serves those at `/themes/<id>/fonts/<file>` and
//! `/themes/<id>/images/<file>` ([`asset_file`]). One wrapping folder (what zipping a folder
//! makes) and macOS's `__MACOSX/` and `.DS_Store` litter are allowed and skipped.

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use crate::theme::{self, Entry, InstallError, Theme};

/// What a package's file name ends with.
pub const EXTENSION: &str = ".cwtheme";
/// The theme file inside a package.
pub const THEME_FILE: &str = "theme.cwtheme.toml";
/// The biggest package accepted, in bytes.
pub const MAX_PACK: usize = 6 * 1024 * 1024;
/// The biggest font or image, in bytes.
pub const MAX_ASSET: u64 = 2 * 1024 * 1024;
/// The most a package may unzip to, in bytes.
pub const MAX_UNPACKED: u64 = 6 * 1024 * 1024;
/// The most entries (files and folders) in a package.
pub const MAX_ENTRIES: usize = 64;
/// The folders a package's files go in.
pub const FOLDERS: &[&str] = &["fonts", "images"];

/// Each allowed file type: its folder, extension, MIME type and (fonts) CSS `format()`.
const TYPES: &[(&str, &str, &str, &str)] = &[
    ("fonts", "woff2", "font/woff2", "woff2"),
    ("fonts", "woff", "font/woff", "woff"),
    ("fonts", "ttf", "font/ttf", "truetype"),
    ("fonts", "otf", "font/otf", "opentype"),
    ("images", "png", "image/png", ""),
    ("images", "jpg", "image/jpeg", ""),
    ("images", "jpeg", "image/jpeg", ""),
    ("images", "gif", "image/gif", ""),
    ("images", "webp", "image/webp", ""),
];

fn type_of(rel: &str) -> Option<&'static (&'static str, &'static str, &'static str, &'static str)> {
    let (folder, name) = rel.split_once('/')?;
    let ext = name.rsplit_once('.')?.1;
    TYPES.iter().find(|t| t.0 == folder && t.1 == ext)
}

/// The MIME type a theme file (`fonts/<file>`, `images/<file>`) is served as.
pub fn content_type(rel: &str) -> Option<&'static str> {
    type_of(rel).map(|t| t.2)
}

/// A font's CSS `format()` hint.
pub fn font_format(rel: &str) -> Option<&'static str> {
    type_of(rel).filter(|t| t.0 == "fonts").map(|t| t.3)
}

/// Is `rel` an allowed theme file path, `fonts/<file>` or `images/<file>`? The file name is
/// lowercase letters, digits, `.`, `-` and `_` (lowercase so two can't collide on a
/// case-insensitive disk), and its extension fits the folder.
pub fn check_asset_name(rel: &str) -> Result<(), String> {
    let Some((folder, name)) = rel.split_once('/') else {
        return Err(format!(
            "`{rel}` isn't where a theme's files go: `fonts/` or `images/`"
        ));
    };
    if !FOLDERS.contains(&folder) {
        return Err(format!(
            "`{rel}` isn't where a theme's files go: `fonts/` or `images/`"
        ));
    }
    if name.contains('/') {
        return Err(format!("`{rel}`: no folders inside `{folder}/`"));
    }
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('.')
        || !name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
    {
        return Err(format!(
            "`{rel}`: file names are lowercase letters, digits, `.`, `-` and `_`"
        ));
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if ext == "svg" || ext == "svgz" {
        return Err(format!("`{rel}`: SVG isn't allowed (it can carry script)"));
    }
    if type_of(rel).is_none() {
        let allowed: Vec<&str> = TYPES
            .iter()
            .filter(|t| t.0 == folder)
            .map(|t| t.1)
            .collect();
        return Err(format!(
            "`{rel}`: `{folder}/` takes {} files only",
            allowed.join(", ")
        ));
    }
    Ok(())
}

/// Do `bytes` start the way a file of `rel`'s type does? So an SVG or a script renamed to
/// `.png` is still refused.
fn sniff(rel: &str, bytes: &[u8]) -> bool {
    let Some(t) = type_of(rel) else { return false };
    match t.1 {
        "woff2" => bytes.starts_with(b"wOF2"),
        "woff" => bytes.starts_with(b"wOFF"),
        "ttf" => bytes.starts_with(&[0, 1, 0, 0]) || bytes.starts_with(b"true"),
        "otf" => bytes.starts_with(b"OTTO"),
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

/// A package, unpacked and checked file by file (the theme itself is checked by [`check`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pack {
    /// `theme.cwtheme.toml`.
    pub text: String,
    /// `fonts/<file>` and `images/<file>`, with their bytes, sorted by path.
    pub files: Vec<(String, Vec<u8>)>,
}

impl Pack {
    /// The paths of the files it carries.
    pub fn assets(&self) -> Vec<String> {
        self.files.iter().map(|(p, _)| p.clone()).collect()
    }
}

/// What's wrong with an entry's path, if anything: it must stay inside the archive.
fn path_problem(raw: &str) -> Option<String> {
    if raw.contains('\0') || raw.contains('\\') {
        return Some(format!(
            "`{raw}`: backslashes and NULs aren't allowed in paths"
        ));
    }
    let b = raw.as_bytes();
    if raw.starts_with('/') || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()) {
        return Some(format!("`{raw}` is an absolute path"));
    }
    let parts: Vec<&str> = raw.strip_suffix('/').unwrap_or(raw).split('/').collect();
    if parts.contains(&"..") {
        return Some(format!("`{raw}` points outside the archive (`..`)"));
    }
    if parts.iter().any(|p| p.is_empty() || *p == ".") {
        return Some(format!("`{raw}`: empty or `.` path parts aren't allowed"));
    }
    None
}

/// macOS's zip litter, skipped.
fn litter(rel: &str) -> bool {
    rel == "__MACOSX/"
        || rel.starts_with("__MACOSX/")
        || rel == ".DS_Store"
        || rel.ends_with("/.DS_Store")
}

/// Open a package and check every entry. Every problem is reported, except that reading
/// stops at the first size cap a zip bomb would blow past.
pub fn unpack(bytes: &[u8]) -> Result<Pack, Vec<String>> {
    if bytes.len() > MAX_PACK {
        return Err(vec![format!(
            "the package is bigger than {} MiB",
            MAX_PACK / 1024 / 1024
        )]);
    }
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| vec![format!("not a .cwtheme package (a zip): {e}")])?;
    if zip.len() > MAX_ENTRIES {
        return Err(vec![format!(
            "the package has {} entries; at most {MAX_ENTRIES}",
            zip.len()
        )]);
    }

    // One wrapping folder, as zipping a folder makes, is fine: `<top>/theme.cwtheme.toml`.
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| {
            zip.name_for_index(i)
                .and_then(Result::ok)
                .map(|n| n.into_owned())
        })
        .collect();
    let prefix = if names.iter().any(|n| n == THEME_FILE) {
        String::new()
    } else {
        names
            .iter()
            .find_map(|n| {
                let top = n.strip_suffix(THEME_FILE)?;
                (top.ends_with('/') && top.matches('/').count() == 1 && !litter(top))
                    .then(|| top.to_string())
            })
            .unwrap_or_default()
    };

    let mut problems = Vec::new();
    let mut text = None;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let mut f = match zip.by_index(i) {
            Ok(f) => f,
            Err(e) => {
                problems.push(format!("entry {i} can't be read: {e}"));
                continue;
            }
        };
        let raw = match f.name() {
            Ok(n) => n.into_owned(),
            Err(e) => {
                problems.push(format!("entry {i} has a bad name: {e}"));
                continue;
            }
        };
        let mut bad = false;
        if f.is_symlink() {
            problems.push(format!("`{raw}` is a symlink"));
            bad = true;
        }
        if let Some(why) = path_problem(&raw) {
            problems.push(why);
            bad = true;
        }
        if f.encrypted() {
            problems.push(format!("`{raw}` is encrypted"));
            bad = true;
        }
        if bad || litter(&raw) {
            continue;
        }
        let rel = if prefix.is_empty() {
            raw.as_str()
        } else if let Some(r) = raw.strip_prefix(&prefix) {
            r
        } else if raw == prefix.trim_end_matches('/') {
            ""
        } else {
            problems.push(format!(
                "`{raw}` is outside the package's folder `{prefix}`"
            ));
            continue;
        };
        if f.is_dir() {
            let dir = rel.trim_end_matches('/');
            if !dir.is_empty() && !FOLDERS.contains(&dir) {
                problems.push(format!(
                    "`{raw}`: a package has only `fonts/` and `images/` folders"
                ));
            }
            continue;
        }
        let cap = if rel == THEME_FILE {
            theme::MAX_FILE
        } else {
            if let Err(why) = check_asset_name(rel) {
                problems.push(why);
                continue;
            }
            MAX_ASSET
        };
        if f.size() > cap {
            problems.push(format!("`{raw}` is bigger than {} KiB", cap / 1024));
            continue;
        }
        // Count what really comes out, not what the header says.
        let mut buf = Vec::new();
        if let Err(e) = (&mut f).take(cap + 1).read_to_end(&mut buf) {
            problems.push(format!("`{raw}` can't be unzipped: {e}"));
            continue;
        }
        if buf.len() as u64 > cap {
            problems.push(format!("`{raw}` is bigger than {} KiB", cap / 1024));
            continue;
        }
        total += buf.len() as u64;
        if total > MAX_UNPACKED {
            problems.push(format!(
                "the package unzips to more than {} MiB",
                MAX_UNPACKED / 1024 / 1024
            ));
            break;
        }
        if rel == THEME_FILE {
            if text.is_some() {
                problems.push(format!("`{THEME_FILE}` is in the package twice"));
            }
            match String::from_utf8(buf) {
                Ok(t) => text = Some(t),
                Err(_) => problems.push(format!("`{THEME_FILE}` isn't UTF-8 text")),
            }
            continue;
        }
        if !sniff(rel, &buf) {
            problems.push(format!(
                "`{rel}` isn't really a {} file",
                rel.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
            ));
            continue;
        }
        if files.iter().any(|(p, _)| p == rel) {
            problems.push(format!("`{rel}` is in the package twice"));
            continue;
        }
        files.push((rel.to_string(), buf));
    }
    if text.is_none() && !problems.iter().any(|p| p.contains("unzips to more")) {
        problems.push(format!("the package has no `{THEME_FILE}`"));
    }
    problems.dedup();
    if !problems.is_empty() {
        return Err(problems);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Pack {
        text: text.unwrap_or_default(),
        files,
    })
}

/// Check a package someone wants to add, by every rule [`unpack`] and
/// [`theme::check_import`] apply: the theme may use the fonts and images it carries.
pub fn check(id: &str, bytes: &[u8]) -> Result<(Theme, Pack), Vec<String>> {
    let pack = unpack(bytes)?;
    let theme = theme::check_import_with(id, &pack.text, &pack.assets())?;
    Ok((theme, pack))
}

/// Install a checked package as `<dir>/<id>.cwtheme.toml` and `<dir>/<id>/`. Its fonts and
/// images replace whatever was installed with that id; the files go in under a temporary
/// name first, so the folder never holds half a package.
pub fn install(dir: &Path, id: &str, bytes: &[u8], replace: bool) -> Result<Theme, InstallError> {
    let (theme, pack) = check(id, bytes).map_err(InstallError::Invalid)?;
    theme::room_for(dir, id, replace)?;
    let io = |e: std::io::Error| InstallError::Io(e.to_string());
    std::fs::create_dir_all(dir).map_err(io)?;
    let assets = dir.join(id);
    let part = dir.join(format!(".{id}.part"));
    let old = dir.join(format!(".{id}.old"));
    let _ = std::fs::remove_dir_all(&part);
    let _ = std::fs::remove_dir_all(&old);
    if !pack.files.is_empty() {
        let write = || -> std::io::Result<()> {
            for (rel, bytes) in &pack.files {
                let path = part.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, bytes)?;
            }
            Ok(())
        };
        write().map_err(|e| {
            let _ = std::fs::remove_dir_all(&part);
            io(e)
        })?;
    }
    if assets.exists() {
        std::fs::rename(&assets, &old).map_err(io)?;
    }
    if !pack.files.is_empty() {
        std::fs::rename(&part, &assets).map_err(io)?;
    }
    let _ = std::fs::remove_dir_all(&old);
    theme::write_whole(dir, id, &pack.text)?;
    Ok(theme)
}

/// The fonts and images installed with theme `id` in `dir`: regular files only (no
/// symlinks), with allowed names, under the size cap. Sorted.
pub fn assets_in(dir: &Path, id: &str) -> Vec<String> {
    if !theme::valid_id(id) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for folder in FOLDERS {
        let Ok(read) = std::fs::read_dir(dir.join(id).join(folder)) else {
            continue;
        };
        for e in read.filter_map(Result::ok) {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let rel = format!("{folder}/{name}");
            let ok = std::fs::symlink_metadata(e.path())
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_ASSET);
            if ok && check_asset_name(&rel).is_ok() {
                out.push(rel);
            }
        }
    }
    out.sort();
    out.truncate(MAX_ENTRIES);
    out
}

/// The file to serve for `/themes/<id>/<folder>/<name>`, and its MIME type, when that is one
/// of the theme's own files: an allowed name, a regular file (not a symlink) inside
/// `<dir>/<id>/`.
pub fn asset_file(
    dir: &Path,
    id: &str,
    folder: &str,
    name: &str,
) -> Option<(PathBuf, &'static str)> {
    if !theme::valid_id(id) {
        return None;
    }
    let rel = format!("{folder}/{name}");
    check_asset_name(&rel).ok()?;
    let path = dir.join(id).join(folder).join(name);
    let m = std::fs::symlink_metadata(&path).ok()?;
    // The folders on the way must be real folders too.
    let real_dirs = [dir.join(id), dir.join(id).join(folder)]
        .iter()
        .all(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()));
    (m.is_file() && m.len() <= MAX_ASSET && real_dirs).then(|| {
        (
            path,
            content_type(&rel).unwrap_or("application/octet-stream"),
        )
    })
}

/// A theme as a `.cwtheme` package: its file as written, plus the fonts and images installed
/// with it in `dir`. A theme without any still exports, as a package of one file.
pub fn export(dir: Option<&Path>, entry: &Entry) -> Result<Vec<u8>, String> {
    let text = entry
        .source
        .as_deref()
        .ok_or_else(|| format!("theme `{}` can't be read", entry.id))?;
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let err = |e: zip::result::ZipError| format!("couldn't write the package: {e}");
    zip.start_file(THEME_FILE, opts).map_err(err)?;
    zip.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    if let Some(dir) = dir.filter(|_| !entry.builtin) {
        for rel in &entry.assets {
            let Some((folder, name)) = rel.split_once('/') else {
                continue;
            };
            let Some((path, _)) = asset_file(dir, &entry.id, folder, name) else {
                continue;
            };
            let bytes = std::fs::read(&path).map_err(|e| format!("can't read `{rel}`: {e}"))?;
            zip.start_file(rel.as_str(), opts).map_err(err)?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
    }
    Ok(zip.finish().map_err(err)?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEME: &str = r##"
name = "Grain"
author = "Me"
version = "1.0.0"
license = "CC0-1.0"
base = "dark"
css = "body { background: url(images/grain.png) repeat; }"

[fonts]
ui = ["Plex", "sans-serif"]

[[faces]]
family = "Plex"
src = "fonts/plex.woff2"
weight = 400
"##;

    pub(crate) const WOFF2: &[u8] = b"wOF2\x00\x01\x00\x00fake font body";
    pub(crate) const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake";

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in files {
            z.start_file(*name, o).unwrap();
            z.write_all(bytes).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    fn good() -> Vec<u8> {
        zip_of(&[
            (THEME_FILE, THEME.as_bytes()),
            ("fonts/plex.woff2", WOFF2),
            ("images/grain.png", PNG),
        ])
    }

    fn refused(bytes: &[u8], needle: &str) {
        let why = check("grain", bytes).expect_err("should be refused");
        assert!(
            why.iter().any(|w| w.contains(needle)),
            "expected {needle:?} in {why:?}"
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-pack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_good_package_writes_font_faces_and_points_at_its_images() {
        let (t, pack) = check("grain", &good()).unwrap();
        assert_eq!(pack.assets(), ["fonts/plex.woff2", "images/grain.png"]);
        let css = t.to_css();
        assert!(
            css.contains(
                "@font-face { font-family: \"Plex\"; src: url(\"/themes/grain/fonts/plex.woff2\") \
                 format(\"woff2\"); font-weight: 400; font-style: normal; font-display: swap; }"
            ),
            "{css}"
        );
        assert!(css.contains("--cw-font: \"Plex\", sans-serif;"), "{css}");
        assert!(
            css.contains("background: url(\"/themes/grain/images/grain.png\") repeat;"),
            "{css}"
        );
    }

    #[test]
    fn image_urls_are_pointed_at_however_they_are_written() {
        let theme = THEME.replace(
            "url(images/grain.png)",
            "URL( \\\"images/grain.png\\\" ), url('images/grain.png')",
        );
        let bytes = zip_of(&[
            (THEME_FILE, theme.as_bytes()),
            ("fonts/plex.woff2", WOFF2),
            ("images/grain.png", PNG),
        ]);
        let (t, _) = check("grain", &bytes).unwrap();
        let css = t.to_css();
        assert!(
            css.contains(
                "background: url(\"/themes/grain/images/grain.png\"), \
                 url(\"/themes/grain/images/grain.png\") repeat;"
            ),
            "{css}"
        );
    }

    #[test]
    fn a_wrapping_folder_and_mac_litter_are_fine() {
        let bytes = zip_of(&[
            ("grain/theme.cwtheme.toml", THEME.as_bytes()),
            ("grain/fonts/plex.woff2", WOFF2),
            ("grain/images/grain.png", PNG),
            ("grain/.DS_Store", b"junk"),
            ("__MACOSX/grain/._theme.cwtheme.toml", b"junk"),
        ]);
        let (_, pack) = check("grain", &bytes).unwrap();
        assert_eq!(pack.assets(), ["fonts/plex.woff2", "images/grain.png"]);
    }

    #[test]
    fn the_theme_may_only_name_files_it_carries() {
        // No font in the package: its face is refused.
        let bytes = zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images/grain.png", PNG)]);
        refused(&bytes, "isn't one of the theme's fonts");
        // A plain theme file can't name images it doesn't have.
        let why = theme::check_import("grain", THEME).unwrap_err();
        assert!(why.iter().any(|w| w.contains("`url(`")), "{why:?}");
    }

    #[test]
    fn remote_urls_are_refused() {
        let face = THEME.replace("fonts/plex.woff2", "https://fonts.example/plex.woff2");
        let bytes = zip_of(&[(THEME_FILE, face.as_bytes()), ("images/grain.png", PNG)]);
        refused(&bytes, "is remote: ship the font");
        let css = THEME.replace("images/grain.png", "https://tracker.example/p.png");
        let bytes = zip_of(&[(THEME_FILE, css.as_bytes()), ("fonts/plex.woff2", WOFF2)]);
        refused(&bytes, "`url(` may only hold");
        // Nor a path that merely starts like one of its own.
        let css = THEME.replace("images/grain.png", "images/grain.png?https://x.example");
        let bytes = zip_of(&[
            (THEME_FILE, css.as_bytes()),
            ("fonts/plex.woff2", WOFF2),
            ("images/grain.png", PNG),
        ]);
        refused(&bytes, "`url(` may only hold");
    }

    #[test]
    fn a_zip_bomb_is_refused() {
        // 50 MiB of zeros deflates to ~50 KiB: refused on its header…
        let zeros = vec![0u8; 50 * 1024 * 1024];
        let bomb = zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images/grain.png", &zeros)]);
        assert!(bomb.len() < MAX_PACK);
        refused(&bomb, "bigger than");
        // …and many files each under the cap stop at the total.
        let big = vec![0u8; MAX_ASSET as usize - 1];
        let names: Vec<String> = (0..5).map(|i| format!("images/z{i}.png")).collect();
        let mut files: Vec<(&str, &[u8])> = vec![(THEME_FILE, THEME.as_bytes())];
        files.extend(names.iter().map(|n| (n.as_str(), big.as_slice())));
        refused(&zip_of(&files), "unzips to more than");
    }

    #[test]
    fn a_header_that_lies_about_its_size_is_still_capped() {
        // Write an entry as stored, then shrink its sizes in both headers: the reader then
        // checks the CRC, or our own count catches the extra bytes.
        let body = vec![7u8; (MAX_ASSET + 10) as usize];
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        z.start_file(THEME_FILE, o).unwrap();
        z.write_all(THEME.as_bytes()).unwrap();
        z.start_file("images/a.png", o).unwrap();
        z.write_all(&body).unwrap();
        let mut bytes = z.finish().unwrap().into_inner();
        let want = (MAX_ASSET as u32 + 10).to_le_bytes();
        let lie = 100u32.to_le_bytes();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            if bytes[i..i + 4] == want {
                bytes[i..i + 4].copy_from_slice(&lie);
            }
            i += 1;
        }
        assert!(check("grain", &bytes).is_err());
    }

    #[test]
    fn paths_outside_the_archive_are_refused() {
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("../evil.png", PNG)]),
            "outside the archive",
        );
        refused(
            &zip_of(&[
                (THEME_FILE, THEME.as_bytes()),
                ("images/../../evil.png", PNG),
            ]),
            "outside the archive",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("/etc/evil.png", PNG)]),
            "absolute path",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("C:/evil.png", PNG)]),
            "absolute path",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images\\evil.png", PNG)]),
            "backslashes",
        );
    }

    #[test]
    fn symlinks_are_refused() {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        z.start_file(THEME_FILE, o).unwrap();
        z.write_all(THEME.as_bytes()).unwrap();
        z.add_symlink("images/grain.png", "/etc/passwd", o).unwrap();
        refused(&z.finish().unwrap().into_inner(), "is a symlink");
    }

    #[test]
    fn svg_and_other_types_are_refused() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images/logo.svg", svg)]),
            "SVG isn't allowed",
        );
        // An SVG wearing a .png name is caught by its first bytes.
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images/logo.png", svg)]),
            "isn't really a png",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("fonts/x.js", b"alert(1)")]),
            "takes woff2, woff, ttf, otf files only",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("scripts/a.png", PNG)]),
            "`fonts/` or `images/`",
        );
        refused(
            &zip_of(&[(THEME_FILE, THEME.as_bytes()), ("images/Grain.PNG", PNG)]),
            "lowercase",
        );
    }

    #[test]
    fn too_many_entries_are_refused() {
        let names: Vec<String> = (0..MAX_ENTRIES)
            .map(|i| format!("images/{i}.png"))
            .collect();
        let mut files: Vec<(&str, &[u8])> = vec![(THEME_FILE, THEME.as_bytes())];
        files.extend(names.iter().map(|n| (n.as_str(), PNG)));
        refused(&zip_of(&files), "entries; at most");
    }

    #[test]
    fn not_a_zip_or_no_theme_is_refused() {
        refused(b"name = \"x\"", "not a .cwtheme package");
        refused(
            &zip_of(&[("images/grain.png", PNG)]),
            "has no `theme.cwtheme.toml`",
        );
    }

    #[test]
    fn install_serves_and_exports_round_trip() {
        let dir = temp_dir("install");
        let t = install(&dir, "grain", &good(), false).unwrap();
        assert_eq!(t.assets, ["fonts/plex.woff2", "images/grain.png"]);
        assert_eq!(
            std::fs::read(dir.join("grain/images/grain.png")).unwrap(),
            PNG
        );
        let (path, ty) = asset_file(&dir, "grain", "fonts", "plex.woff2").unwrap();
        assert_eq!(ty, "font/woff2");
        assert_eq!(std::fs::read(path).unwrap(), WOFF2);
        assert!(asset_file(&dir, "grain", "fonts", "../grain.cwtheme.toml").is_none());
        assert!(asset_file(&dir, "grain", "images", "nope.png").is_none());

        // load sees the assets, so the theme is valid from the folder too.
        let entries = theme::load(Some(&dir));
        let e = entries.iter().find(|e| e.id == "grain").unwrap();
        assert!(e.theme.is_ok(), "{:?}", e.theme);
        assert_eq!(e.listing().assets, ["fonts/plex.woff2", "images/grain.png"]);

        // An edit to the theme file keeps the files it carries.
        let edited = THEME.replace("\"Grain\"", "\"Grain 2\"");
        theme::install(&dir, "grain", &edited, true).unwrap();
        assert_eq!(assets_in(&dir, "grain").len(), 2);

        // Export, then import the export elsewhere: the same theme comes back.
        let entries = theme::load(Some(&dir));
        let e = entries.iter().find(|e| e.id == "grain").unwrap();
        let bytes = export(Some(&dir), e).unwrap();
        let (t2, pack) = check("grain", &bytes).unwrap();
        assert_eq!(t2.meta.name, "Grain 2");
        assert_eq!(pack.files.len(), 2);

        // A package without files replaces the old ones; nothing temporary is left.
        let bare = zip_of(&[(
            THEME_FILE,
            THEME
                .replace(
                    "[[faces]]\nfamily = \"Plex\"\nsrc = \"fonts/plex.woff2\"\nweight = 400\n",
                    "",
                )
                .replace(" url(images/grain.png) repeat", " #000")
                .as_bytes(),
        )]);
        assert_eq!(
            install(&dir, "grain", &bare, false).unwrap_err(),
            InstallError::Exists("grain".into())
        );
        install(&dir, "grain", &bare, true).unwrap();
        assert!(!dir.join("grain").exists());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["grain.cwtheme.toml"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_package_writes_nothing() {
        let dir = temp_dir("refuse");
        let bytes = zip_of(&[(THEME_FILE, THEME.as_bytes()), ("../evil.png", PNG)]);
        assert!(matches!(
            install(&dir, "grain", &bytes, false).unwrap_err(),
            InstallError::Invalid(_)
        ));
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_the_folder_are_never_served() {
        let dir = temp_dir("links");
        install(&dir, "grain", &good(), false).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.join("grain/images/hosts.png")).unwrap();
        assert!(asset_file(&dir, "grain", "images", "hosts.png").is_none());
        assert!(!assets_in(&dir, "grain").contains(&"images/hosts.png".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
