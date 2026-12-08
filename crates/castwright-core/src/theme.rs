// SPDX-License-Identifier: AGPL-3.0-or-later
//! Themes (castwright/castwright#167): one `<id>.cwtheme.toml` file that restyles the control
//! page and, later, the desk. People share them, so a theme is data and never script: every
//! value is checked against a small grammar, and the optional CSS is sanitised so a theme
//! can't load anything from the network, run anything, or break out of its `<style>`.
//!
//! ```toml
//! name = "Midnight"
//! author = "Someone"
//! version = "1.0.0"
//! license = "CC-BY-4.0"
//! description = "Deep blue, easy on the eyes."
//! base = "dark"            # dark or light: tokens left out come from that built-in
//! css = """
//! .brand { letter-spacing: .1em; }
//! """
//!
//! [colors]
//! bg = "#0b1020"
//! accent = "rgb(120, 160, 255)"
//!
//! [fonts]
//! ui = ["IBM Plex Sans", "sans-serif"]
//!
//! [radii]
//! panel = "12px"
//!
//! [spacing]
//! gap = "1rem"
//! ```
//!
//! Each token becomes a `--cw-*` CSS variable on `:root` ([`token_var`]). `css` is a top-level
//! key, so it goes before the first `[table]`.
//!
//! **Fonts and images** (#177) ship in a `.cwtheme` package ([`crate::theme_pack`]): the theme
//! file plus `fonts/` and `images/`. A theme names its fonts in `[[faces]]` and the engine
//! writes the `@font-face` rules; its CSS may use `url(images/<file>)` for its own images.
//! Both are refused unless the file is really in the theme, so nothing is ever fetched from
//! elsewhere:
//!
//! ```toml
//! [[faces]]
//! family = "Plex"           # then use it: [fonts] ui = ["Plex", "sans-serif"]
//! src = "fonts/plex.woff2"
//! weight = 400              # optional: 1-1000, "normal" or "bold"
//! style = "normal"          # optional: normal or italic
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The colour tokens, each `--cw-<name>`.
pub const COLORS: &[&str] = &[
    "bg",
    "panel",
    "border",
    "fg",
    "muted",
    "control-bg",
    "control-border",
    "control-hover",
    "accent",
    "accent-soft",
    "danger",
    "danger-soft",
    "warning",
    "warning-soft",
    "warning-border",
    "ok",
    "ok-soft",
    "backdrop",
    "shadow",
    "track",
    "live",
    "live-deep",
    "on-live",
    "meter-ok",
    "meter-warn",
    "meter-hot",
    // Overlays (#221): what goes on stream, and the platform badges.
    "overlay-bg",
    "overlay-fg",
    "overlay-accent",
    "twitch",
    "youtube",
];
/// Font stacks: `ui` → `--cw-font`, `mono` → `--cw-font-mono`, `overlay` →
/// `--cw-font-overlay` (a theme that sets `ui` but not `overlay` gets its `ui` there).
pub const FONTS: &[&str] = &["ui", "mono", "overlay"];
/// Corner radii: `panel` → `--cw-radius`, `control` → `--cw-radius-control`.
pub const RADII: &[&str] = &["panel", "control"];
/// Spacing: `gap` → `--cw-gap` (between panels), `pad` → `--cw-pad` (inside them).
pub const SPACING: &[&str] = &["gap", "pad"];

/// The most CSS a theme may carry, in bytes.
pub const MAX_CSS: usize = 16 * 1024;
/// The biggest theme file read from disk, in bytes.
pub const MAX_FILE: u64 = 64 * 1024;
/// The most user themes loaded from one folder.
pub const MAX_USER_THEMES: usize = 200;
/// What a theme file's name ends with.
pub const EXTENSION: &str = ".cwtheme.toml";
/// Ids no theme may take: `active` is `GET /themes/active.css`, the active theme.
pub const RESERVED_IDS: &[&str] = &["active"];
/// The file in the themes folder that names the active theme (the one overlays wear).
pub const ACTIVE_FILE: &str = ".active";
/// The most `[[faces]]` a theme may declare.
pub const MAX_FACES: usize = 16;

const BUILTIN: &[(&str, &str)] = &[
    ("dark", include_str!("../../../themes/dark.cwtheme.toml")),
    ("light", include_str!("../../../themes/light.cwtheme.toml")),
];

/// Font families that are keywords, written without quotes.
const GENERIC_FONTS: &[&str] = &[
    "serif",
    "sans-serif",
    "monospace",
    "cursive",
    "fantasy",
    "system-ui",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
    "math",
    "emoji",
    "fangsong",
];

/// Which built-in a theme starts from, and the page's `color-scheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Base {
    Dark,
    Light,
}

impl Base {
    pub fn as_str(self) -> &'static str {
        match self {
            Base::Dark => "dark",
            Base::Light => "light",
        }
    }
}

/// A theme file, as written. Unknown top-level keys are refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    author: String,
    version: String,
    license: String,
    #[serde(default)]
    description: String,
    base: Base,
    #[serde(default)]
    css: Option<String>,
    #[serde(default)]
    colors: BTreeMap<String, String>,
    #[serde(default)]
    fonts: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    radii: BTreeMap<String, String>,
    #[serde(default)]
    spacing: BTreeMap<String, String>,
    #[serde(default)]
    faces: Vec<RawFace>,
}

/// One `[[faces]]` entry, as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFace {
    family: String,
    src: String,
    #[serde(default)]
    weight: Option<toml::Value>,
    #[serde(default)]
    style: Option<String>,
}

/// A font the theme carries, checked: the engine writes its `@font-face` rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Face {
    /// The family name, as written (unquoted).
    pub family: String,
    /// The font's path in the theme, `fonts/<file>`.
    pub src: String,
    pub weight: String,
    pub style: String,
}

/// Who made a theme and what it's for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Meta {
    pub name: String,
    pub author: String,
    pub version: String,
    pub license: String,
    pub description: String,
    pub base: Base,
}

/// A theme that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub id: String,
    pub meta: Meta,
    /// CSS variable (`--cw-…`) → its checked value, for the tokens the file sets.
    pub vars: BTreeMap<String, String>,
    /// The sanitised extra CSS, if any.
    pub css: Option<String>,
    /// The fonts it carries (`[[faces]]`).
    pub faces: Vec<Face>,
    /// The files it carries, `fonts/<file>` and `images/<file>`, sorted.
    pub assets: Vec<String>,
}

/// The CSS variable a token sets, or `None` for a token that doesn't exist.
pub fn token_var(table: &str, key: &str) -> Option<String> {
    let known = |list: &[&str]| list.contains(&key);
    match table {
        "colors" if known(COLORS) => Some(format!("--cw-{key}")),
        "fonts" if known(FONTS) => Some(match key {
            "ui" => "--cw-font".into(),
            _ => format!("--cw-font-{key}"),
        }),
        "radii" if known(RADII) => Some(match key {
            "panel" => "--cw-radius".into(),
            _ => format!("--cw-radius-{key}"),
        }),
        "spacing" if known(SPACING) => Some(format!("--cw-{key}")),
        _ => None,
    }
}

/// Is `id` usable as a theme id (and file name)? Lowercase letters, digits and `-`.
pub fn valid_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
}

/// Parse and check a theme file that carries no fonts or images. Every problem is reported,
/// not just the first.
pub fn parse(id: &str, text: &str) -> Result<Theme, Vec<String>> {
    parse_with(id, text, &[])
}

/// Parse and check a theme file whose package holds `assets` (`fonts/<file>` and
/// `images/<file>`): its `[[faces]]` and `url(images/…)` may name those, and nothing else.
pub fn parse_with(id: &str, text: &str, assets: &[String]) -> Result<Theme, Vec<String>> {
    let mut problems = Vec::new();
    if !valid_id(id) {
        problems.push(format!(
            "the file name `{id}{EXTENSION}` won't do: use lowercase letters, digits and `-`"
        ));
    }
    let raw: Raw = match toml::from_str(text) {
        Ok(r) => r,
        Err(e) => {
            problems.push(format!("not a valid theme file: {}", e.message()));
            return Err(problems);
        }
    };

    let mut text_field = |field: &str, value: &str, max: usize, required: bool| {
        if required && value.trim().is_empty() {
            problems.push(format!("`{field}` is empty"));
        } else if value.chars().count() > max {
            problems.push(format!("`{field}` is longer than {max} characters"));
        } else if value.chars().any(|c| c.is_control() && c != '\n') {
            problems.push(format!("`{field}` has control characters"));
        }
    };
    text_field("name", &raw.name, 60, true);
    text_field("author", &raw.author, 60, true);
    text_field("version", &raw.version, 20, true);
    text_field("license", &raw.license, 40, true);
    text_field("description", &raw.description, 280, false);

    let mut vars = BTreeMap::new();
    let mut token = |table: &str, key: &str, checked: Result<String, String>| {
        let Some(var) = token_var(table, key) else {
            let hint = if key == "css" {
                " (`css` is a top-level key: move it above the first [table])"
            } else {
                ""
            };
            let known = match table {
                "colors" => COLORS,
                "fonts" => FONTS,
                "radii" => RADII,
                _ => SPACING,
            };
            problems.push(format!(
                "unknown token `{table}.{key}`{hint}; known: {}",
                known.join(", ")
            ));
            return;
        };
        match checked {
            Ok(v) => {
                vars.insert(var, v);
            }
            Err(why) => problems.push(format!("`{table}.{key}`: {why}")),
        }
    };
    for (k, v) in &raw.colors {
        token("colors", k, check_color(v));
    }
    for (k, v) in &raw.fonts {
        token("fonts", k, check_fonts(v));
    }
    for (k, v) in &raw.radii {
        token("radii", k, check_length(v));
    }
    for (k, v) in &raw.spacing {
        token("spacing", k, check_length(v));
    }

    if raw.faces.len() > MAX_FACES {
        problems.push(format!("more than {MAX_FACES} `[[faces]]`"));
    }
    let mut faces = Vec::new();
    for (i, f) in raw.faces.iter().enumerate() {
        match check_face(f, assets) {
            Ok(face) => faces.push(face),
            Err(why) => problems.push(format!("`faces[{i}]`: {why}")),
        }
    }

    let css = match raw.css.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(css) => match check_css_with(css, assets) {
            Ok(()) => Some(css.to_string()),
            Err(why) => {
                problems.extend(why.into_iter().map(|w| format!("`css`: {w}")));
                None
            }
        },
    };

    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Theme {
        id: id.to_string(),
        meta: Meta {
            name: raw.name.trim().to_string(),
            author: raw.author.trim().to_string(),
            version: raw.version.trim().to_string(),
            license: raw.license.trim().to_string(),
            description: raw.description.trim().to_string(),
            base: raw.base,
        },
        vars,
        css,
        faces,
        assets: {
            let mut a = assets.to_vec();
            a.sort();
            a.dedup();
            a
        },
    })
}

/// Does `src` look like it points off the machine?
fn remote(src: &str) -> bool {
    let s = src.trim();
    s.contains(':') || s.starts_with("//")
}

fn check_face(f: &RawFace, assets: &[String]) -> Result<Face, String> {
    let family = f.family.trim();
    let quoted = check_fonts(&[family.to_string()])?;
    if !quoted.starts_with('"') {
        return Err(format!("`{family}` is a generic family: name the font"));
    }
    let src = f.src.trim();
    if remote(src) {
        return Err(format!(
            "`{src}` is remote: ship the font in the theme's `fonts/` folder"
        ));
    }
    if !src.starts_with("fonts/") || !assets.iter().any(|a| a == src) {
        return Err(format!(
            "`{src}` isn't one of the theme's fonts (`fonts/<file>`)"
        ));
    }
    let weight = match &f.weight {
        None => "normal".to_string(),
        Some(toml::Value::Integer(n)) if (1..=1000).contains(n) => n.to_string(),
        Some(toml::Value::String(w)) if matches!(w.trim(), "normal" | "bold") => {
            w.trim().to_string()
        }
        Some(toml::Value::String(w))
            if w.trim()
                .parse::<u16>()
                .is_ok_and(|n| (1..=1000).contains(&n)) =>
        {
            w.trim().to_string()
        }
        Some(w) => return Err(format!("weight `{w}` won't do: 1-1000, normal or bold")),
    };
    let style = match f.style.as_deref().map(str::trim) {
        None | Some("normal") => "normal",
        Some("italic") => "italic",
        Some(s) => return Err(format!("style `{s}` won't do: normal or italic")),
    };
    Ok(Face {
        family: family.to_string(),
        src: src.to_string(),
        weight,
        style: style.to_string(),
    })
}

/// A colour: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`/`rgba()`, `hsl()`/`hsla()` or
/// `transparent`. Returned as written, trimmed.
pub fn check_color(v: &str) -> Result<String, String> {
    let v = v.trim();
    let why = || format!("`{v}` isn't a colour: use #hex, rgb(), hsl() or transparent");
    if v.eq_ignore_ascii_case("transparent") {
        return Ok(v.to_string());
    }
    if let Some(hex) = v.strip_prefix('#') {
        return if matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(v.to_string())
        } else {
            Err(why())
        };
    }
    let lower = v.to_ascii_lowercase();
    for f in ["rgba(", "rgb(", "hsla(", "hsl("] {
        let Some(inner) = lower.strip_prefix(f).and_then(|s| s.strip_suffix(')')) else {
            continue;
        };
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        let hsl = f.starts_with('h');
        let ok = (3..=4).contains(&parts.len())
            && parts.iter().enumerate().all(|(i, p)| {
                let n = p
                    .strip_suffix('%')
                    .or_else(|| {
                        if hsl && i == 0 {
                            p.strip_suffix("deg")
                        } else {
                            None
                        }
                    })
                    .unwrap_or(p);
                number(n).is_some()
            });
        return if ok { Ok(v.to_string()) } else { Err(why()) };
    }
    Err(why())
}

/// A plain decimal number: digits, at most one `.`, an optional leading `-`.
fn number(s: &str) -> Option<f64> {
    let body = s.strip_prefix('-').unwrap_or(s);
    if body.is_empty()
        || !body.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || body.bytes().filter(|&b| b == b'.').count() > 1
        || body == "."
    {
        return None;
    }
    s.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// A length: `0`, or a non-negative number of `px` (up to 64), `rem` or `em` (up to 4).
pub fn check_length(v: &str) -> Result<String, String> {
    let v = v.trim();
    if v == "0" {
        return Ok(v.to_string());
    }
    let why = || format!("`{v}` isn't a length: use px (up to 64), rem or em (up to 4)");
    let (n, max) = if let Some(n) = v.strip_suffix("px") {
        (n, 64.0)
    } else if let Some(n) = v.strip_suffix("rem") {
        (n, 4.0)
    } else if let Some(n) = v.strip_suffix("em") {
        (n, 4.0)
    } else {
        return Err(why());
    };
    match number(n) {
        Some(x) if (0.0..=max).contains(&x) => Ok(v.to_string()),
        _ => Err(why()),
    }
}

/// A font stack: 1–10 family names of letters, digits, spaces, `-` and `_`. Named families
/// come out quoted, generic ones (`sans-serif`, `ui-monospace`, …) bare. Fonts must be
/// installed: a theme can't download one.
pub fn check_fonts(families: &[String]) -> Result<String, String> {
    if families.is_empty() || families.len() > 10 {
        return Err("list 1 to 10 font families".into());
    }
    let mut out = Vec::new();
    for f in families {
        let f = f.trim();
        if f.is_empty()
            || f.len() > 64
            || !f
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        {
            return Err(format!(
                "`{f}` isn't a font name: letters, digits, spaces, - and _ only"
            ));
        }
        if GENERIC_FONTS.contains(&f.to_ascii_lowercase().as_str()) {
            out.push(f.to_ascii_lowercase());
        } else {
            out.push(format!("\"{f}\""));
        }
    }
    Ok(out.join(", "))
}

/// Check a theme's extra CSS. It's styling only: nothing that fetches, runs or escapes.
pub fn check_css(css: &str) -> Result<(), Vec<String>> {
    check_css_with(css, &[])
}

/// What a `url(` at the start of `rest` holds: the text up to its `)`, without whitespace or
/// quotes, and how many bytes the whole `url(…)` takes. `None` without a closing `)`.
fn url_arg(rest: &str) -> Option<(&str, usize)> {
    let inner = &rest[4..];
    let close = inner.find(')')?;
    let arg = inner[..close].trim();
    let arg = arg
        .strip_prefix('"')
        .and_then(|a| a.strip_suffix('"'))
        .or_else(|| arg.strip_prefix('\'').and_then(|a| a.strip_suffix('\'')))
        .unwrap_or(arg);
    Some((arg, 4 + close + 1))
}

/// [`check_css`] for a theme that carries `assets`: `url(images/<file>)` may name its own
/// images too.
pub fn check_css_with(css: &str, assets: &[String]) -> Result<(), Vec<String>> {
    let mut why = Vec::new();
    if css.len() > MAX_CSS {
        why.push(format!("more than {} KiB", MAX_CSS / 1024));
    }
    if css.contains('\\') {
        why.push("backslash escapes aren't allowed".into());
    }
    if css.contains('<') {
        why.push("`<` isn't allowed (it could close the style element)".into());
    }
    if css
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        why.push("control characters aren't allowed".into());
    }
    // Check the text both as written and with comments taken out, so `@im/**/port` and
    // friends are caught either way.
    let lower = css.to_ascii_lowercase();
    let squashed = strip_comments(&lower);
    let banned: &[(&str, &str)] = &[
        ("@import", "`@import` isn't allowed"),
        ("expression(", "`expression(` isn't allowed"),
        ("javascript:", "`javascript:` isn't allowed"),
        ("vbscript:", "`vbscript:` isn't allowed"),
        ("behavior:", "`behavior:` isn't allowed"),
        ("-moz-binding", "`-moz-binding` isn't allowed"),
        (
            "image-set(",
            "`image-set(` isn't allowed: use url(data:image/…)",
        ),
        ("src(", "`src(` isn't allowed: use url(data:image/…)"),
    ];
    for (needle, msg) in banned {
        if lower.contains(needle) || squashed.contains(needle) {
            why.push((*msg).into());
        }
    }
    for text in [&lower, &squashed] {
        let mut rest = text.as_str();
        while let Some(at) = rest.find("url(") {
            let arg = rest[at + 4..].trim_start().trim_start_matches(['"', '\'']);
            let data = ["png", "jpeg", "jpg", "gif", "webp"].iter().any(|t| {
                arg.starts_with(&format!("data:image/{t};"))
                    || arg.starts_with(&format!("data:image/{t},"))
            });
            let own = url_arg(&rest[at..])
                .is_some_and(|(a, _)| a.starts_with("images/") && assets.iter().any(|x| x == a));
            if !data && !own {
                why.push(
                    "`url(` may only hold a data:image/png, jpeg, gif or webp, or one of the \
                     theme's own images (`images/<file>`)"
                        .into(),
                );
                break;
            }
            rest = &rest[at + 4..];
        }
    }
    why.dedup();
    if why.is_empty() { Ok(()) } else { Err(why) }
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// The built-in themes, `dark` and `light`. They always pass their own checks.
pub fn builtins() -> Vec<Theme> {
    BUILTIN
        .iter()
        .map(|(id, text)| parse(id, text).expect("built-in themes are valid"))
        .collect()
}

fn builtin(base: Base) -> Theme {
    builtins()
        .into_iter()
        .find(|t| t.id == base.as_str())
        .expect("both bases are built in")
}

impl Theme {
    /// Every `--cw-*` variable: the theme's own, and its base's for the rest.
    pub fn all_vars(&self) -> BTreeMap<String, String> {
        let mut vars = builtin(self.meta.base).vars;
        vars.extend(self.vars.clone());
        // The overlay font follows the theme's own `ui` font unless it sets one of its own.
        if !self.vars.contains_key("--cw-font-overlay")
            && let Some(ui) = self.vars.get("--cw-font")
        {
            vars.insert("--cw-font-overlay".into(), ui.clone());
        }
        vars
    }

    /// Where the engine serves one of this theme's files (`fonts/<file>`, `images/<file>`).
    pub fn asset_url(&self, asset: &str) -> String {
        format!("/themes/{}/{asset}", self.id)
    }

    /// The theme as a stylesheet: an `@font-face` rule per font it carries, every `--cw-*`
    /// variable on `:root` (tokens it leaves out come from its base), then its extra CSS with
    /// its own images pointed at where the engine serves them.
    pub fn to_css(&self) -> String {
        let vars = self.all_vars();
        let mut out = format!(
            "/* Castwright theme `{}` ({}) */\n",
            self.id,
            self.meta.base.as_str(),
        );
        for f in &self.faces {
            out.push_str(&format!(
                "@font-face {{ font-family: \"{}\"; src: url(\"{}\") format(\"{}\"); \
                 font-weight: {}; font-style: {}; font-display: swap; }}\n",
                f.family,
                self.asset_url(&f.src),
                crate::theme_pack::font_format(&f.src).unwrap_or("woff2"),
                f.weight,
                f.style
            ));
        }
        out.push_str(&format!(
            ":root {{\n  color-scheme: {};\n",
            self.meta.base.as_str()
        ));
        for (k, v) in &vars {
            out.push_str(&format!("  {k}: {v};\n"));
        }
        out.push_str("}\n");
        if let Some(css) = &self.css {
            out.push_str(&self.point_urls(css));
            out.push('\n');
        }
        out
    }

    /// `css` with each `url(images/<file>)` naming one of the theme's own images rewritten
    /// to where the engine serves it. Everything else is left as written.
    fn point_urls(&self, css: &str) -> String {
        if self.assets.is_empty() {
            return css.to_string();
        }
        // ASCII lowercasing keeps every byte where it was, so offsets carry over.
        let lower = css.to_ascii_lowercase();
        let mut out = String::with_capacity(css.len());
        let mut from = 0;
        let mut at = 0;
        while let Some(i) = lower[at..].find("url(") {
            let start = at + i;
            // Matched on the lowercased text, as the check does.
            match url_arg(&lower[start..]) {
                Some((arg, len)) if self.assets.iter().any(|a| a == arg) => {
                    out.push_str(&css[from..start]);
                    out.push_str(&format!("url(\"{}\")", self.asset_url(arg)));
                    from = start + len;
                    at = from;
                }
                _ => at = start + 4,
            }
        }
        out.push_str(&css[from..]);
        out
    }
}

/// One theme the engine knows of, good or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub builtin: bool,
    /// Where it was read from (user themes).
    pub path: Option<PathBuf>,
    pub theme: Result<Theme, Vec<String>>,
    /// What the file says about itself, read leniently so a broken theme can still be named.
    pub name: Option<String>,
    pub author: Option<String>,
    pub base: Option<String>,
    /// The file as written, for export and the desk's editor. `None` when it couldn't be read.
    pub source: Option<String>,
    /// The fonts and images installed with it, `fonts/<file>` and `images/<file>`.
    pub assets: Vec<String>,
}

/// What `GET /themes` lists for one theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listing {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub builtin: bool,
    pub valid: bool,
    /// Why it isn't valid; empty when it is.
    pub problems: Vec<String>,
    /// The fonts and images it carries (`fonts/<file>`, `images/<file>`). A theme with any
    /// exports as a `.cwtheme` package.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<String>,
}

impl Entry {
    fn from_text(
        id: &str,
        text: &str,
        builtin: bool,
        path: Option<PathBuf>,
        assets: Vec<String>,
    ) -> Self {
        let loose: Option<toml::Table> = toml::from_str(text).ok();
        let field = |k: &str| {
            loose
                .as_ref()
                .and_then(|t| t.get(k))
                .and_then(|v| v.as_str())
                .map(|s| s.chars().filter(|c| !c.is_control()).take(60).collect())
        };
        Self {
            id: id.to_string(),
            builtin,
            path,
            name: field("name"),
            author: field("author"),
            base: field("base"),
            theme: parse_with(id, text, &assets),
            source: Some(text.to_string()),
            assets,
        }
    }

    fn broken(id: &str, path: PathBuf, why: String) -> Self {
        Self {
            id: id.to_string(),
            builtin: false,
            path: Some(path),
            theme: Err(vec![why]),
            name: None,
            author: None,
            base: None,
            source: None,
            assets: Vec::new(),
        }
    }

    pub fn listing(&self) -> Listing {
        match &self.theme {
            Ok(t) => Listing {
                id: self.id.clone(),
                name: t.meta.name.clone(),
                author: Some(t.meta.author.clone()),
                version: Some(t.meta.version.clone()),
                license: Some(t.meta.license.clone()),
                description: Some(t.meta.description.clone()).filter(|d| !d.is_empty()),
                base: Some(t.meta.base.as_str().into()),
                builtin: self.builtin,
                valid: true,
                problems: Vec::new(),
                assets: self.assets.clone(),
            },
            Err(problems) => Listing {
                id: self.id.clone(),
                name: self.name.clone().unwrap_or_else(|| self.id.clone()),
                author: self.author.clone(),
                version: None,
                license: None,
                description: None,
                base: self.base.clone(),
                builtin: self.builtin,
                valid: false,
                problems: problems.clone(),
                assets: self.assets.clone(),
            },
        }
    }
}

/// Every theme: the built-ins, then the `*.cwtheme.toml` files in `user_dir` (if it exists)
/// sorted by id. A user theme can't take a built-in's id.
pub fn load(user_dir: Option<&Path>) -> Vec<Entry> {
    let mut out: Vec<Entry> = BUILTIN
        .iter()
        .map(|(id, text)| Entry::from_text(id, text, true, None, Vec::new()))
        .collect();
    let Some(dir) = user_dir else { return out };
    let Ok(read) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut files: Vec<(String, PathBuf)> = read
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(EXTENSION)?.to_string();
            Some((id, e.path()))
        })
        .collect();
    files.sort();
    for (id, path) in files.into_iter().take(MAX_USER_THEMES) {
        if BUILTIN.iter().any(|(b, _)| *b == id) {
            out.push(Entry::broken(
                &id,
                path,
                format!("`{id}` is a built-in theme's name: rename the file"),
            ));
            continue;
        }
        if RESERVED_IDS.contains(&id.as_str()) {
            out.push(Entry::broken(
                &id,
                path,
                format!("`{id}` is a reserved name: rename the file"),
            ));
            continue;
        }
        let entry = match std::fs::metadata(&path) {
            Ok(m) if !m.is_file() => continue,
            Ok(m) if m.len() > MAX_FILE => Entry::broken(
                &id,
                path,
                format!("the file is bigger than {} KiB", MAX_FILE / 1024),
            ),
            Ok(_) => match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let assets = crate::theme_pack::assets_in(dir, &id);
                    Entry::from_text(&id, &text, false, Some(path), assets)
                }
                Err(e) => Entry::broken(&id, path, format!("can't read it: {e}")),
            },
            Err(e) => Entry::broken(&id, path, format!("can't read it: {e}")),
        };
        out.push(entry);
    }
    out
}

/// Every token, in order: its table, its key and the CSS variable it sets. For editors.
pub fn tokens() -> Vec<(&'static str, &'static str, String)> {
    [
        ("colors", COLORS),
        ("fonts", FONTS),
        ("radii", RADII),
        ("spacing", SPACING),
    ]
    .into_iter()
    .flat_map(|(table, keys)| {
        keys.iter().map(move |k| {
            (
                table,
                *k,
                token_var(table, k).expect("listed tokens are known"),
            )
        })
    })
    .collect()
}

/// Is `id` one of the built-in themes?
pub fn is_builtin(id: &str) -> bool {
    BUILTIN.iter().any(|(b, _)| *b == id)
}

/// Check a theme someone wants to add (a dropped file, a URL, the desk's editor) by the same
/// rules [`load`] applies to the themes folder: the size cap, a free id, and [`parse`].
pub fn check_import(id: &str, text: &str) -> Result<Theme, Vec<String>> {
    check_import_with(id, text, &[])
}

/// [`check_import`] for a theme that carries `assets` (`fonts/<file>`, `images/<file>`).
pub fn check_import_with(id: &str, text: &str, assets: &[String]) -> Result<Theme, Vec<String>> {
    if text.len() as u64 > MAX_FILE {
        return Err(vec![format!(
            "the file is bigger than {} KiB",
            MAX_FILE / 1024
        )]);
    }
    let mut problems = Vec::new();
    if is_builtin(id) {
        problems.push(format!(
            "`{id}` is a built-in theme's name: pick another id"
        ));
    } else if RESERVED_IDS.contains(&id) {
        problems.push(format!("`{id}` is a reserved name: pick another id"));
    }
    match parse_with(id, text, assets) {
        Ok(t) if problems.is_empty() => Ok(t),
        Ok(_) => Err(problems),
        Err(p) => {
            problems.extend(p);
            Err(problems)
        }
    }
}

/// The active theme named in `dir`'s [`ACTIVE_FILE`], if there is one and it's a usable id.
/// Whether that theme exists and is valid is the caller's to check.
pub fn read_active(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(ACTIVE_FILE)).ok()?;
    let id = text.trim();
    (valid_id(id) && !RESERVED_IDS.contains(&id)).then(|| id.to_string())
}

/// Save `id` as `dir`'s active theme, written whole like [`install`].
pub fn write_active(dir: &Path, id: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{ACTIVE_FILE}.part"));
    std::fs::write(&tmp, format!("{id}\n"))?;
    std::fs::rename(&tmp, dir.join(ACTIVE_FILE)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The stylesheet for the active theme `id` out of `entries`: that theme's own when it's
/// there and valid; otherwise its base built-in's (or `dark`'s), headed by a comment saying
/// why, so an overlay never loses its look because a theme file broke.
pub fn active_css(entries: &[Entry], id: &str) -> String {
    let entry = entries.iter().find(|e| e.id == id);
    if let Some(Ok(t)) = entry.map(|e| &e.theme) {
        return t.to_css();
    }
    let base = match entry.and_then(|e| e.base.as_deref()) {
        Some("light") => Base::Light,
        _ => Base::Dark,
    };
    let why = if entry.is_some() {
        "isn't valid"
    } else {
        "isn't there"
    };
    format!(
        "/* the active theme `{id}` {why}: using `{}` */\n{}",
        base.as_str(),
        builtin(base).to_css()
    )
}

/// Why [`install`] didn't.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// The theme fails a check; every reason, in plain words.
    Invalid(Vec<String>),
    /// A user theme with this id is there already, and `replace` wasn't asked for.
    Exists(String),
    /// The folder already holds [`MAX_USER_THEMES`].
    Full,
    /// Writing the file failed.
    Io(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Invalid(why) => write!(f, "that theme can't be used: {}", why.join("; ")),
            InstallError::Exists(id) => write!(f, "there's already a theme called `{id}`"),
            InstallError::Full => write!(
                f,
                "the themes folder already has {MAX_USER_THEMES} themes: remove some first"
            ),
            InstallError::Io(e) => write!(f, "couldn't save the theme: {e}"),
        }
    }
}

/// Save a checked theme as `<dir>/<id>.cwtheme.toml`, written whole (a temporary file, then a
/// rename) so the folder never holds half a theme. The text is saved exactly as given, once
/// [`check_import`] passes it. Fonts and images already installed with that id stay, and the
/// theme is checked against them: this is how an edit to a packaged theme is saved.
pub fn install(dir: &Path, id: &str, text: &str, replace: bool) -> Result<Theme, InstallError> {
    let assets = crate::theme_pack::assets_in(dir, id);
    let theme = check_import_with(id, text, &assets).map_err(InstallError::Invalid)?;
    room_for(dir, id, replace)?;
    write_whole(dir, id, text)?;
    Ok(theme)
}

/// May a theme be saved as `id`? Not over one that's there unless `replace`, and not past
/// [`MAX_USER_THEMES`].
pub(crate) fn room_for(dir: &Path, id: &str, replace: bool) -> Result<(), InstallError> {
    let path = dir.join(format!("{id}{EXTENSION}"));
    let exists = path.exists();
    if exists && !replace {
        return Err(InstallError::Exists(id.to_string()));
    }
    if !exists {
        let count = std::fs::read_dir(dir)
            .map(|r| {
                r.filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().ends_with(EXTENSION))
                    .count()
            })
            .unwrap_or(0);
        if count >= MAX_USER_THEMES {
            return Err(InstallError::Full);
        }
    }
    Ok(())
}

/// Write `<dir>/<id>.cwtheme.toml` whole: a temporary file, then a rename.
pub(crate) fn write_whole(dir: &Path, id: &str, text: &str) -> Result<(), InstallError> {
    let path = dir.join(format!("{id}{EXTENSION}"));
    let io = |e: std::io::Error| InstallError::Io(e.to_string());
    std::fs::create_dir_all(dir).map_err(io)?;
    let tmp = dir.join(format!(".{id}{EXTENSION}.part"));
    std::fs::write(&tmp, text).map_err(io)?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io(e)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r##"
name = "Test"
author = "Me"
version = "1.0.0"
license = "CC0-1.0"
base = "dark"
"##;

    fn with(extra: &str) -> String {
        format!("{MINIMAL}{extra}")
    }

    fn problems(text: &str) -> Vec<String> {
        parse("test", text).expect_err("should be refused")
    }

    fn refused(text: &str, needle: &str) {
        let p = problems(text);
        assert!(
            p.iter().any(|w| w.contains(needle)),
            "expected a problem mentioning {needle:?}, got {p:?}"
        );
    }

    fn css_refused(css: &str, needle: &str) {
        let why = check_css(css).expect_err("css should be refused");
        assert!(
            why.iter().any(|w| w.contains(needle)),
            "expected {needle:?} in {why:?}"
        );
    }

    #[test]
    fn builtins_are_valid_and_set_every_token() {
        let all = builtins();
        assert_eq!(all.len(), 2);
        for t in all {
            let want = COLORS.len() + FONTS.len() + RADII.len() + SPACING.len();
            assert_eq!(t.vars.len(), want, "{} sets every token", t.id);
            assert_eq!(t.meta.base.as_str(), t.id);
        }
    }

    #[test]
    fn a_minimal_theme_takes_the_rest_from_its_base() {
        let t = parse("test", &with("[colors]\naccent = \"#ff00ff\"\n")).unwrap();
        let css = t.to_css();
        assert!(css.contains("--cw-accent: #ff00ff;"));
        assert!(css.contains("--cw-bg: #151517;"), "dark base's bg: {css}");
        assert!(css.contains("color-scheme: dark;"));
        assert!(css.contains("--cw-font: \"Inter\""));
    }

    #[test]
    fn extra_css_comes_after_the_variables() {
        let t = parse(
            "test",
            &format!("css = \".brand {{ letter-spacing: .1em; }}\"\n{MINIMAL}"),
        )
        .unwrap();
        let css = t.to_css();
        assert!(css.trim_end().ends_with(".brand { letter-spacing: .1em; }"));
    }

    #[test]
    fn colours_parse() {
        for ok in [
            "#abc",
            "#abcd",
            "#a1b2c3",
            "#a1b2c3d4",
            "rgb(1, 2, 3)",
            "rgba(0, 0, 0, .45)",
            "rgb(10% 20% 30% / 50%)",
            "hsl(210deg, 50%, 40%)",
            "transparent",
        ] {
            assert!(check_color(ok).is_ok(), "{ok}");
        }
        for bad in [
            "red",
            "#abcde",
            "#ggg",
            "rgb(1,2)",
            "rgb(1,2,3,4,5)",
            "rgb(1e9, 2, 3)",
            "rgb(var(--x), 2, 3)",
            "url(x)",
            "#fff; background: url(http://x)",
        ] {
            assert!(check_color(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_bad_colour_is_refused() {
        refused(&with("[colors]\nbg = \"red\"\n"), "`colors.bg`");
    }

    #[test]
    fn lengths_parse() {
        for ok in ["0", "8px", ".75rem", "1.5em", "64px"] {
            assert!(check_length(ok).is_ok(), "{ok}");
        }
        for bad in ["8", "-1px", "65px", "5rem", "10vh", "calc(1px)", "8px;"] {
            assert!(check_length(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_bad_length_is_refused() {
        refused(&with("[radii]\npanel = \"100px\"\n"), "`radii.panel`");
        refused(&with("[spacing]\ngap = \"1vw\"\n"), "`spacing.gap`");
    }

    #[test]
    fn fonts_are_quoted_unless_generic() {
        assert_eq!(
            check_fonts(&["IBM Plex Sans".into(), "Sans-Serif".into()]).unwrap(),
            "\"IBM Plex Sans\", sans-serif"
        );
    }

    #[test]
    fn a_bad_font_name_is_refused() {
        refused(
            &with("[fonts]\nui = [\"Evil\\\"; } * { color: red\"]\n"),
            "isn't a font name",
        );
        refused(&with("[fonts]\nui = []\n"), "1 to 10");
    }

    #[test]
    fn unknown_tokens_are_refused_by_name() {
        refused(
            &with("[colors]\nbackground = \"#000\"\n"),
            "unknown token `colors.background`",
        );
        refused(
            &with("[radii]\nhuge = \"1px\"\n"),
            "unknown token `radii.huge`",
        );
    }

    #[test]
    fn css_under_a_table_gets_a_hint() {
        refused(&with("[spacing]\ncss = \"x\"\n"), "top-level key");
    }

    #[test]
    fn unknown_top_level_keys_are_refused() {
        refused(&with("script = \"alert(1)\"\n"), "unknown field `script`");
    }

    #[test]
    fn metadata_is_required() {
        refused("base = \"dark\"\n", "missing field");
        refused(&MINIMAL.replace("\"Test\"", "\"  \""), "`name` is empty");
        refused(
            &MINIMAL.replace("\"dark\"", "\"blue\""),
            "not a valid theme file",
        );
    }

    #[test]
    fn bad_ids_are_refused() {
        assert!(parse("Has Space", MINIMAL).is_err());
        assert!(parse("../up", MINIMAL).is_err());
        assert!(parse("ok-id-2", MINIMAL).is_ok());
    }

    #[test]
    fn css_without_a_remote_url() {
        css_refused(
            "body { background: url(https://tracker.example/x.png) }",
            "url(",
        );
        css_refused(
            "body { background: url('//tracker.example/x.png') }",
            "url(",
        );
        css_refused(
            "body { background: url(data:image/svg+xml,<svg/>) }",
            "url(",
        );
        css_refused("body { background: url(data:text/html,hi) }", "url(");
        // The second url( is the remote one.
        css_refused(
            "a { background: url(data:image/png;base64,AAAA) } b { background: url(http://x) }",
            "url(",
        );
        assert!(check_css("body { background: url(data:image/png;base64,AAAA) }").is_ok());
        assert!(check_css("body { background: URL( \"data:image/webp;base64,AAAA\") }").is_ok());
    }

    #[test]
    fn css_without_import() {
        css_refused("@import 'https://x/y.css';", "@import");
        css_refused("@IMPORT url(x);", "@import");
        css_refused("@im/* */port 'x';", "@import");
    }

    #[test]
    fn css_without_expression() {
        css_refused("body { width: expression(alert(1)) }", "expression(");
    }

    #[test]
    fn css_without_javascript() {
        css_refused("a { behavior: url(javascript:alert(1)) }", "javascript:");
        css_refused("a { -moz-binding: x }", "-moz-binding");
    }

    #[test]
    fn css_cannot_close_its_style_element() {
        css_refused("</style><script>alert(1)</script>", "`<`");
        css_refused("</STYLE >", "`<`");
    }

    #[test]
    fn css_without_escapes() {
        css_refused("a { background: u\\72l(http://x) }", "backslash");
    }

    #[test]
    fn css_without_other_image_loaders() {
        css_refused("a { background: image-set('http://x' 1x) }", "image-set(");
        css_refused("a { background: src('http://x') }", "src(");
    }

    #[test]
    fn css_has_a_size_cap() {
        let big = "a{}".repeat(MAX_CSS);
        css_refused(&big, "KiB");
    }

    #[test]
    fn every_css_problem_is_reported_through_parse() {
        let p = problems(&format!(
            "css = \"\"\"@import 'x'; a {{ width: expression(1) }}\"\"\"\n{MINIMAL}"
        ));
        assert!(p.iter().any(|w| w.contains("@import")));
        assert!(p.iter().any(|w| w.contains("expression(")));
    }

    #[test]
    fn load_reads_user_themes_and_names_broken_ones() {
        let dir = std::env::temp_dir().join(format!("cw-themes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mine.cwtheme.toml"), MINIMAL).unwrap();
        std::fs::write(
            dir.join("bad.cwtheme.toml"),
            MINIMAL.replace("name = \"Test\"", "name = \"Bad\"\ncss = \"@import 'x';\""),
        )
        .unwrap();
        std::fs::write(dir.join("dark.cwtheme.toml"), MINIMAL).unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let all = load(Some(&dir));
        let ids: Vec<&str> = all.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["dark", "light", "bad", "dark", "mine"]);
        let bad = all[2].listing();
        assert!(!bad.valid);
        assert_eq!(bad.name, "Bad");
        assert!(bad.problems[0].contains("@import"));
        assert!(
            !all[3].listing().valid,
            "a user theme can't shadow a built-in"
        );
        assert!(all[4].listing().valid);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_without_a_folder_is_just_the_builtins() {
        assert_eq!(load(None).len(), 2);
        assert_eq!(
            load(Some(Path::new("/nonexistent/castwright/themes"))).len(),
            2
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cw-theme-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn an_import_is_checked_like_the_folder() {
        assert!(check_import("mine", MINIMAL).is_ok());
        let why = check_import("dark", MINIMAL).unwrap_err();
        assert!(why[0].contains("built-in"), "{why:?}");
        let why = check_import("Bad Id", &with("\n[colors]\nbg = \"nope\"\n")).unwrap_err();
        assert!(why.iter().any(|w| w.contains("file name")), "{why:?}");
        assert!(why.iter().any(|w| w.contains("isn't a colour")), "{why:?}");
        let big = with(&format!("# {}\n", "x".repeat(MAX_FILE as usize)));
        assert!(check_import("big", &big).unwrap_err()[0].contains("bigger than"));
        let remote = with_css("body { background: url(https://x.example/a.png) }");
        assert!(check_import("remote", &remote).is_err());
    }

    fn with_css(css: &str) -> String {
        format!("css = \"{css}\"\n{MINIMAL}")
    }

    #[test]
    fn install_writes_the_file_whole_and_load_sees_it() {
        let dir = temp_dir("install");
        let t = install(&dir, "mine", MINIMAL, false).unwrap();
        assert_eq!(t.meta.name, "Test");
        assert_eq!(
            std::fs::read_to_string(dir.join("mine.cwtheme.toml")).unwrap(),
            MINIMAL
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["mine.cwtheme.toml"], "no temporary file is left");
        let entries = load(Some(&dir));
        assert_eq!(entries[2].id, "mine");
        assert_eq!(entries[2].source.as_deref(), Some(MINIMAL));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_asks_before_replacing() {
        let dir = temp_dir("replace");
        install(&dir, "mine", MINIMAL, false).unwrap();
        let other = MINIMAL.replace("\"Test\"", "\"Other\"");
        assert_eq!(
            install(&dir, "mine", &other, false).unwrap_err(),
            InstallError::Exists("mine".into())
        );
        assert_eq!(
            install(&dir, "mine", &other, true).unwrap().meta.name,
            "Other"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_refuses_a_bad_theme_and_writes_nothing() {
        let dir = temp_dir("refuse");
        let err = install(
            &dir,
            "sneaky",
            &with_css("a { b: url(http://x/y.png) }"),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::Invalid(_)));
        assert!(
            err.to_string()
                .starts_with("that theme can't be used: `css`: `url(`"),
            "{err}"
        );
        assert!(!dir.exists());
        assert!(matches!(
            install(&dir, "light", MINIMAL, true).unwrap_err(),
            InstallError::Invalid(_)
        ));
    }

    #[test]
    fn install_stops_at_the_folder_cap() {
        let dir = temp_dir("full");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..MAX_USER_THEMES {
            std::fs::write(dir.join(format!("t{i}{EXTENSION}")), "").unwrap();
        }
        assert_eq!(
            install(&dir, "one-more", MINIMAL, false).unwrap_err(),
            InstallError::Full
        );
        // Replacing one that's there doesn't add to the count.
        assert!(install(&dir, "t0", MINIMAL, true).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtins_set_the_overlay_tokens() {
        for t in builtins() {
            for var in [
                "--cw-overlay-bg",
                "--cw-overlay-fg",
                "--cw-overlay-accent",
                "--cw-font-overlay",
            ] {
                assert!(t.vars.contains_key(var), "{} sets {var}", t.id);
            }
            assert_eq!(t.vars["--cw-twitch"], "#9146ff", "Twitch purple");
            assert_eq!(t.vars["--cw-youtube"], "#ff0000", "YouTube red");
            assert_eq!(t.vars["--cw-font-overlay"], t.vars["--cw-font"]);
        }
    }

    #[test]
    fn a_theme_can_set_the_overlay_tokens() {
        let t = parse(
            "test",
            &with(
                "[colors]\noverlay-bg = \"rgba(0, 0, 0, .5)\"\ntwitch = \"#123456\"\n\
                 [fonts]\noverlay = [\"Bebas Neue\", \"sans-serif\"]\n",
            ),
        )
        .unwrap();
        let css = t.to_css();
        assert!(css.contains("--cw-overlay-bg: rgba(0, 0, 0, .5);"), "{css}");
        assert!(css.contains("--cw-twitch: #123456;"));
        assert!(css.contains("--cw-font-overlay: \"Bebas Neue\", sans-serif;"));
        assert!(
            css.contains("--cw-youtube: #ff0000;"),
            "the rest from its base"
        );
        refused(&with("[colors]\ntwitch = \"purple\"\n"), "`colors.twitch`");
        refused(&with("[fonts]\noverlay = [\"x;y\"]\n"), "`fonts.overlay`");
    }

    /// A theme written before the overlay tokens existed still validates, and wears its
    /// base's overlay colours.
    #[test]
    fn an_old_theme_gets_the_overlay_tokens_from_its_base() {
        let old = with("[colors]\nbg = \"#0b1020\"\naccent = \"#7aa2ff\"\n");
        for base in ["dark", "light"] {
            let t = parse("old", &old.replace("\"dark\"", &format!("\"{base}\""))).unwrap();
            let builtin = builtins().into_iter().find(|b| b.id == base).unwrap();
            let vars = t.all_vars();
            for var in [
                "--cw-overlay-bg",
                "--cw-overlay-fg",
                "--cw-overlay-accent",
                "--cw-twitch",
                "--cw-youtube",
                "--cw-font-overlay",
            ] {
                assert_eq!(vars[var], builtin.vars[var], "{base}: {var}");
            }
        }
    }

    #[test]
    fn the_overlay_font_falls_back_to_the_themes_ui_font() {
        let t = parse("test", &with("[fonts]\nui = [\"IBM Plex Sans\"]\n")).unwrap();
        assert_eq!(t.all_vars()["--cw-font-overlay"], "\"IBM Plex Sans\"");
        let t = parse(
            "test",
            &with("[fonts]\nui = [\"IBM Plex Sans\"]\noverlay = [\"Oswald\"]\n"),
        )
        .unwrap();
        assert_eq!(t.all_vars()["--cw-font-overlay"], "\"Oswald\"");
    }

    #[test]
    fn active_is_a_reserved_id() {
        let why = check_import("active", MINIMAL).unwrap_err();
        assert!(why[0].contains("reserved"), "{why:?}");
        let dir = temp_dir("reserved");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("active.cwtheme.toml"), MINIMAL).unwrap();
        assert!(!load(Some(&dir))[2].listing().valid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_active_theme_is_kept_in_the_folder() {
        let dir = temp_dir("active");
        assert_eq!(read_active(&dir), None);
        write_active(&dir, "mine").unwrap();
        assert_eq!(read_active(&dir).as_deref(), Some("mine"));
        std::fs::write(dir.join(ACTIVE_FILE), "../etc/passwd").unwrap();
        assert_eq!(read_active(&dir), None, "a bad id is ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_css_falls_back_to_a_builtin() {
        let dir = temp_dir("active-css");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mine.cwtheme.toml"),
            with("[colors]\noverlay-fg = \"#abcdef\"\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("broke.cwtheme.toml"),
            MINIMAL.replace("\"dark\"", "\"light\"") + "[colors]\nbg = \"nope\"\n",
        )
        .unwrap();
        let entries = load(Some(&dir));
        assert!(active_css(&entries, "mine").contains("--cw-overlay-fg: #abcdef;"));
        let broke = active_css(&entries, "broke");
        assert!(broke.starts_with("/* the active theme `broke` isn't valid: using `light` */"));
        assert!(broke.contains("color-scheme: light;"));
        let gone = active_css(&entries, "gone");
        assert!(gone.starts_with("/* the active theme `gone` isn't there: using `dark` */"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_cover_every_table_and_match_the_css() {
        let all = tokens();
        assert_eq!(
            all.len(),
            COLORS.len() + FONTS.len() + RADII.len() + SPACING.len()
        );
        assert!(all.contains(&("fonts", "ui", "--cw-font".to_string())));
        let dark = builtins().remove(0);
        for (_, _, var) in &all {
            assert!(dark.all_vars().contains_key(var), "{var}");
        }
    }
}
