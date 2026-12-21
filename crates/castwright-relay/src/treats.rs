// SPDX-License-Identifier: AGPL-3.0-or-later
//! The public treat menu (#442): what viewers can send Aaron as a delivery-app gift card.
//!
//! There's no payment here. A viewer buys an e-gift card on the delivery app's own site and
//! sends it to the treats inbox, with their name and the treat in the message (#470). This
//! page only says what's on the menu, which app's card to buy and where to send it.
//!
//! - **In:** the engine sends the menu over its socket as `{"type":"menu","menu":{…}}`, from
//!   the booth's menu editor. The relay checks it ([`Menu::check`]), keeps it in `menu.json`
//!   (replaced atomically) and answers `{"type":"menu_saved"}` or
//!   `{"type":"menu_refused","why":…}`. Nothing else ever changes the menu.
//! - **Out:** `GET /treats` is the page, `GET /treats/img/{id}` an item's picture.
//! - The page never shows the delivery address, the account or any balance: the menu can't
//!   hold them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// The most items on the menu.
pub const MAX_ITEMS: usize = 60;
/// The largest picture, decoded.
pub const MAX_IMAGE: usize = 512 * 1024;
/// The largest menu message the engine may send, pictures included.
pub const MAX_MENU_BYTES: usize = 16 * 1024 * 1024;

/// The delivery apps a treat can come from (#470 parses their gift cards).
pub const APPS: &[(&str, &str)] = &[
    ("doordash", "DoorDash"),
    ("ubereats", "Uber Eats"),
    ("grubhub", "Grubhub"),
];

fn app_name(app: &str) -> Option<&'static str> {
    APPS.iter().find(|(id, _)| *id == app).map(|(_, n)| *n)
}

/// A delivery app's gift card page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct App {
    /// `doordash`, `ubereats` or `grubhub`.
    pub app: String,
    /// Where a viewer buys that app's e-gift card (https).
    pub gift_card_url: String,
}

/// An item's picture, as the engine sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`, `image/jpeg` or `image/webp`.
    #[serde(rename = "type")]
    pub mime: String,
    /// Base64 (standard alphabet).
    pub data: String,
}

/// One treat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// `a-z`, `0-9` and `-`, up to 40 characters. Unique on the menu.
    pub id: String,
    pub app: String,
    pub restaurant: String,
    pub name: String,
    /// The rough price with delivery, in US cents. Shown as "about $12".
    #[serde(default)]
    pub price_cents: Option<u32>,
    #[serde(default)]
    pub image: Option<Image>,
}

/// The whole menu.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Menu {
    /// The page's heading, e.g. "Treats for IamMrCupp".
    pub title: String,
    /// The treats inbox gift cards go to.
    pub inbox: String,
    /// Each app the items use, with its gift card page.
    pub apps: Vec<App>,
    pub items: Vec<Item>,
}

fn text(field: &str, s: &str, max: usize) -> Result<(), String> {
    if s.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    if s.chars().count() > max {
        return Err(format!("{field} is longer than {max} characters"));
    }
    if s.chars().any(char::is_control) {
        return Err(format!("{field} has control characters"));
    }
    Ok(())
}

impl Menu {
    /// Checks a menu from the engine. The reason never quotes the menu back.
    pub fn check(&self) -> Result<(), String> {
        text("title", &self.title, 80)?;
        text("inbox", &self.inbox, 254)?;
        let at = self.inbox.find('@');
        if at.is_none_or(|i| i == 0 || i + 1 == self.inbox.len()) || self.inbox.contains(' ') {
            return Err("inbox isn't an email address".into());
        }
        let mut apps = HashMap::new();
        for a in &self.apps {
            if app_name(&a.app).is_none() {
                return Err("an app isn't doordash, ubereats or grubhub".into());
            }
            text("gift_card_url", &a.gift_card_url, 300)?;
            if !a.gift_card_url.starts_with("https://") || a.gift_card_url.contains(['"', '<', '>'])
            {
                return Err("a gift_card_url isn't a plain https link".into());
            }
            if apps.insert(a.app.as_str(), ()).is_some() {
                return Err("an app is listed twice".into());
            }
        }
        if self.items.len() > MAX_ITEMS {
            return Err(format!("more than {MAX_ITEMS} items"));
        }
        let mut ids = HashMap::new();
        for it in &self.items {
            if it.id.is_empty()
                || it.id.len() > 40
                || !it
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err("an item id isn't a-z, 0-9 and - (up to 40)".into());
            }
            if ids.insert(it.id.as_str(), ()).is_some() {
                return Err("an item id is used twice".into());
            }
            if !apps.contains_key(it.app.as_str()) {
                return Err("an item's app has no gift card link".into());
            }
            text("restaurant", &it.restaurant, 80)?;
            text("name", &it.name, 80)?;
            if it.price_cents.is_some_and(|c| c > 100_000) {
                return Err("an item's price is over $1000".into());
            }
            if let Some(img) = &it.image {
                decode(img)?;
            }
        }
        Ok(())
    }
}

/// An item picture's bytes, checked.
fn decode(img: &Image) -> Result<Vec<u8>, String> {
    let magic: &[u8] = match img.mime.as_str() {
        "image/png" => b"\x89PNG",
        "image/jpeg" => b"\xFF\xD8\xFF",
        "image/webp" => b"RIFF",
        _ => return Err("a picture isn't png, jpeg or webp".into()),
    };
    if img.data.len() > MAX_IMAGE * 4 / 3 + 4 {
        return Err(format!("a picture is over {} KiB", MAX_IMAGE / 1024));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&img.data)
        .map_err(|_| "a picture isn't base64".to_string())?;
    if bytes.len() > MAX_IMAGE {
        return Err(format!("a picture is over {} KiB", MAX_IMAGE / 1024));
    }
    if !bytes.starts_with(magic) || (img.mime == "image/webp" && bytes.get(8..12) != Some(b"WEBP"))
    {
        return Err("a picture isn't the type it says".into());
    }
    Ok(bytes)
}

/// The menu as served: the page, and each picture by item id.
#[derive(Debug, Default)]
pub struct Served {
    pub page: String,
    pub images: HashMap<String, (String, Vec<u8>)>,
    path: Option<PathBuf>,
}

impl Served {
    /// Loads `menu.json` from `dir`. A missing file is an empty menu; a damaged one is set
    /// aside as `menu.json.bad`.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("menu.json");
        let menu = match std::fs::read(&path) {
            Ok(b) => match serde_json::from_slice::<Menu>(&b) {
                Ok(m) if m.check().is_ok() => Some(m),
                _ => {
                    std::fs::rename(&path, dir.join("menu.json.bad"))?;
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut s = Self::build(menu.as_ref());
        s.path = Some(path);
        Ok(s)
    }

    fn build(menu: Option<&Menu>) -> Self {
        let mut images = HashMap::new();
        if let Some(m) = menu {
            for it in &m.items {
                if let Some(img) = &it.image
                    && let Ok(b) = decode(img)
                {
                    images.insert(it.id.clone(), (img.mime.clone(), b));
                }
            }
        }
        Self {
            page: page(menu, &images),
            images,
            path: None,
        }
    }

    /// Checks and keeps a new menu, then serves it.
    pub fn replace(&mut self, menu: Menu) -> Result<(), String> {
        menu.check()?;
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let bytes = serde_json::to_vec(&menu).map_err(|e| e.to_string())?;
            std::fs::write(&tmp, bytes)
                .and_then(|_| std::fs::rename(&tmp, path))
                .map_err(|e| format!("couldn't save the menu: {e}"))?;
        }
        let path = self.path.take();
        *self = Self::build(Some(&menu));
        self.path = path;
        Ok(())
    }
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// "a DoorDash", "an Uber Eats".
fn article(name: &str) -> &'static str {
    if name.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    }
}

fn dollars(cents: u32) -> String {
    if cents.is_multiple_of(100) {
        format!("${}", cents / 100)
    } else {
        format!("${}.{:02}", cents / 100, cents % 100)
    }
}

const STYLE: &str = "body{font:16px/1.5 system-ui,sans-serif;max-width:900px;margin:0 auto;padding:1.5rem;background:#101114;color:#e6e6e6}\
h1{margin:.2rem 0 1rem}h2{margin-top:2rem}a{color:#7cc4ff}\
.how{background:#1a1c21;border:1px solid #2a2d34;border-radius:10px;padding:1rem 1.2rem}\
.how code{background:#26292f;padding:.1rem .35rem;border-radius:4px}\
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(200px,1fr));gap:1rem}\
.item{background:#1a1c21;border:1px solid #2a2d34;border-radius:10px;overflow:hidden}\
.item img{width:100%;aspect-ratio:4/3;object-fit:cover;display:block;background:#26292f}\
.item div{padding:.6rem .8rem}.item b{display:block}.muted{color:#9aa0aa;font-size:.92em}";

fn page(menu: Option<&Menu>, images: &HashMap<String, (String, Vec<u8>)>) -> String {
    let mut o = String::from(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\">",
    );
    let Some(m) = menu.filter(|m| !m.items.is_empty()) else {
        o.push_str(&format!(
            "<title>Treats</title><style>{STYLE}</style></head><body><h1>Treats</h1>\
             <p>No treats on the menu right now.</p></body></html>"
        ));
        return o;
    };
    let inbox = esc(&m.inbox);
    o.push_str(&format!(
        "<title>{t}</title><style>{STYLE}</style></head><body><h1>{t}</h1>\
         <div class=\"how\"><p><b>How to send a treat:</b></p><ol>\
         <li>Pick a treat below and note which app it's on.</li>\
         <li>Buy an e-gift card for that app on the app's own site.</li>\
         <li>Send it to <code>{inbox}</code>. In the gift card message, put your name and the treat.</li></ol>\
         <p class=\"muted\">Nothing is bought on this page, and it never sees your payment. \
         If a treat can't be ordered (the place is closed or it's sold out), the gift card stays as credit and counts as a tip.</p></div>",
        t = esc(&m.title),
    ));
    for a in &m.apps {
        let items: Vec<&Item> = m.items.iter().filter(|i| i.app == a.app).collect();
        if items.is_empty() {
            continue;
        }
        let name = app_name(&a.app).unwrap_or("");
        o.push_str(&format!(
            "<h2>{name}</h2><p><a href=\"{u}\" rel=\"noopener noreferrer\" target=\"_blank\">Buy {article} {name} gift card</a></p><div class=\"grid\">",
            u = esc(&a.gift_card_url),
            article = article(name),
        ));
        for it in items {
            o.push_str("<div class=\"item\">");
            if images.contains_key(&it.id) {
                o.push_str(&format!("<img src=\"/treats/img/{}\" alt=\"\">", it.id));
            }
            o.push_str(&format!(
                "<div><b>{}</b><span class=\"muted\">{}</span>",
                esc(&it.name),
                esc(&it.restaurant)
            ));
            if let Some(c) = it.price_cents {
                o.push_str(&format!(
                    "<br><span class=\"muted\">about {} with delivery</span>",
                    dollars(c)
                ));
            }
            o.push_str("</div></div>");
        }
        o.push_str("</div>");
    }
    o.push_str("</body></html>");
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake";

    fn menu() -> Menu {
        Menu {
            title: "Treats for IamMrCupp".into(),
            inbox: "treats@example.com".into(),
            apps: vec![App {
                app: "doordash".into(),
                gift_card_url: "https://example.com/gift".into(),
            }],
            items: vec![Item {
                id: "iced-latte".into(),
                app: "doordash".into(),
                restaurant: "Corner Coffee".into(),
                name: "Iced latte <large>".into(),
                price_cents: Some(1250),
                image: Some(Image {
                    mime: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(PNG),
                }),
            }],
        }
    }

    #[test]
    fn a_good_menu_passes_and_bad_ones_say_why() {
        assert_eq!(menu().check(), Ok(()));
        let bad = |f: fn(&mut Menu)| {
            let mut m = menu();
            f(&mut m);
            m.check().unwrap_err()
        };
        assert!(bad(|m| m.inbox = "nope".into()).contains("email"));
        assert!(bad(|m| m.apps[0].app = "postmates".into()).contains("doordash"));
        assert!(bad(|m| m.apps[0].gift_card_url = "http://x".into()).contains("https"));
        assert!(bad(|m| m.items[0].id = "Bad Id".into()).contains("id"));
        assert!(bad(|m| m.items.push(m.items[0].clone())).contains("twice"));
        assert!(bad(|m| m.items[0].app = "grubhub".into()).contains("gift card link"));
        assert!(bad(|m| m.items[0].name = " ".into()).contains("empty"));
        assert!(
            bad(|m| m.items[0].image.as_mut().unwrap().mime = "image/jpeg".into())
                .contains("type it says")
        );
        assert!(bad(|m| m.items[0].image.as_mut().unwrap().data = "%%%".into()).contains("base64"));
    }

    #[test]
    fn the_page_escapes_and_shows_how_to_send() {
        let mut s = Served::default();
        s.replace(menu()).unwrap();
        assert!(s.page.contains("Iced latte &lt;large&gt;"), "escaped");
        assert!(!s.page.contains("<large>"));
        assert!(s.page.contains("treats@example.com"));
        assert!(s.page.contains("Buy a DoorDash gift card"));
        assert_eq!(article("Uber Eats"), "an");
        assert_eq!(article("Grubhub"), "a");
        assert!(s.page.contains("about $12.50 with delivery"));
        assert!(s.page.contains("counts as a tip"));
        assert!(s.page.contains("/treats/img/iced-latte"));
        assert_eq!(s.images["iced-latte"], ("image/png".into(), PNG.to_vec()));
    }

    #[test]
    fn an_empty_menu_says_so() {
        let s = Served::default();
        assert!(Served::build(None).page.contains("No treats"));
        assert!(s.images.is_empty());
        let mut m = menu();
        m.items.clear();
        assert!(Served::build(Some(&m)).page.contains("No treats"));
    }

    #[test]
    fn the_menu_survives_a_restart_and_a_damaged_one_is_set_aside() {
        let d = std::env::temp_dir().join(format!("cw-treats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut s = Served::open(&d).unwrap();
        assert!(s.page.contains("No treats"));
        s.replace(menu()).unwrap();
        let again = Served::open(&d).unwrap();
        assert!(again.page.contains("Corner Coffee"));
        assert!(again.images.contains_key("iced-latte"));
        // A refused menu leaves the old one in place.
        let mut bad = menu();
        bad.inbox = "x".into();
        let mut s = Served::open(&d).unwrap();
        assert!(s.replace(bad).is_err());
        assert!(s.page.contains("Corner Coffee"));
        std::fs::write(d.join("menu.json"), "{not json").unwrap();
        let s = Served::open(&d).unwrap();
        assert!(s.page.contains("No treats"));
        assert!(d.join("menu.json.bad").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
