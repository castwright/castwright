// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every active Patreon patron, by tier, for the credits (#689).
//!
//! The relay's webhook (#434) only hears about a pledge that starts or ends. For the credits
//! to thank every patron, the engine reads the campaign's members from Patreon's API v2:
//!
//! - **Sign-in:** a creator access token from the client page at
//!   patreon.com/portal/registration/register-clients, stored with `castwright-engine
//!   patreon-login` as `<service>/patreon` in the keyring. Its refresh token, client id and
//!   client secret are optional: with all three, a refused token is refreshed and the new pair
//!   stored. It follows `CASTWRIGHT_KEYRING_SERVICE`, and `CASTWRIGHT_PLATFORMS=off` leaves it
//!   unread.
//! - **Reads:** `GET /api/oauth2/v2/campaigns` for the campaign, then its members with their
//!   entitled tiers, 1000 a page, following `meta.pagination.cursors.next`. Once at start and
//!   every `[patreon] every_minutes` (30 by default). Only `active_patron` members count; a
//!   member's tier is the dearest one they're entitled to. A hidden or empty name is left out.
//! - **Kept:** names and tier titles only, in memory ([`castwright_core::credits::Roster`]). A
//!   failed read keeps the last roster. Nothing is written to disk, and no token or name is
//!   ever logged.
//! - **Status:** `platforms.patreon` in `/status`: `state` (`no-token`, `ok`, `refused`,
//!   `error`), patron and tier counts, when it last read, and what went wrong.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_core::credits::Roster;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

/// Where the credentials live under the sign-in service.
pub const KEYRING_ACCOUNT: &str = "patreon";

/// Patreon's API.
pub const API: &str = "https://www.patreon.com";

/// The most member pages read in one go (100 000 patrons): a loop guard, not a limit anyone
/// meets.
const MAX_PAGES: usize = 100;

/// The longest name and tier title kept.
const MAX_NAME: usize = 100;
const MAX_TIER: usize = 60;

/// A creator's Patreon sign-in. `Debug` never shows a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("refreshable", &self.refreshable())
            .finish_non_exhaustive()
    }
}

impl Credentials {
    /// Whether a refused token can be refreshed.
    pub fn refreshable(&self) -> bool {
        self.refresh_token.is_some() && self.client_id.is_some() && self.client_secret.is_some()
    }

    /// Checks pasted values: a token is one word, and the refresh trio comes whole or not at
    /// all. Errors never hold a value.
    pub fn new(
        access_token: &str,
        refresh_token: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<Self, String> {
        fn word(what: &str, v: &str) -> Result<Option<String>, String> {
            let v = v.trim();
            if v.is_empty() {
                return Ok(None);
            }
            if v.chars().any(char::is_whitespace) {
                return Err(format!(
                    "the {what} has spaces in it; paste only the {what}"
                ));
            }
            Ok(Some(v.to_owned()))
        }
        let access_token = word("access token", access_token)?.ok_or("no access token given")?;
        let c = Credentials {
            access_token,
            refresh_token: word("refresh token", refresh_token)?,
            client_id: word("client id", client_id)?,
            client_secret: word("client secret", client_secret)?,
        };
        let some = [&c.refresh_token, &c.client_id, &c.client_secret]
            .iter()
            .filter(|v| v.is_some())
            .count();
        if some != 0 && some != 3 {
            return Err(
                "to refresh, give the refresh token, client id and client secret together \
                 (or none of them)"
                    .into(),
            );
        }
        Ok(c)
    }
}

/// The stored sign-in: `Ok(None)` when there's none. A bare token (not JSON) is taken as the
/// access token alone.
pub fn stored() -> Result<Option<Credentials>, String> {
    let Some(raw) = crate::secrets::load_sign_in(KEYRING_ACCOUNT)? else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.starts_with('{') {
        return serde_json::from_str(raw).map(Some).map_err(|_| {
            "the stored Patreon sign-in can't be read; run patreon-login again".into()
        });
    }
    Ok(Some(Credentials {
        access_token: raw.to_owned(),
        refresh_token: None,
        client_id: None,
        client_secret: None,
    }))
}

/// Keeps the sign-in. Errors never hold it.
pub fn store(c: &Credentials) -> Result<(), String> {
    let json = serde_json::to_string(c).map_err(|_| "the sign-in couldn't be written")?;
    crate::secrets::store_sign_in(KEYRING_ACCOUNT, &json)
}

/// `[patreon]` in the config.
#[derive(Debug, Clone)]
pub struct Config {
    /// Patreon's API root; a test points it at a fake.
    pub base_url: String,
    /// How often the roster is read again.
    pub every: Duration,
    /// How soon a failed read is tried again.
    pub retry: Duration,
    /// How often the keyring is checked while there's no usable sign-in.
    pub recheck: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: API.into(),
            every: Duration::from_secs(30 * 60),
            retry: Duration::from_secs(5 * 60),
            recheck: Duration::from_secs(60),
        }
    }
}

impl Config {
    /// `[patreon] every_minutes = 5..=1440`.
    pub fn from_extra(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("patreon").and_then(|v| v.as_table()) else {
            return (c, problems);
        };
        for k in t.keys() {
            if k != "every_minutes" {
                problems.push(format!("[patreon] has no `{k}`"));
            }
        }
        if let Some(v) = t.get("every_minutes") {
            match v.as_integer() {
                Some(m @ 5..=1440) => c.every = Duration::from_secs(m as u64 * 60),
                _ => problems.push("[patreon] every_minutes is 5 to 1440".into()),
            }
        }
        (c, problems)
    }
}

/// Why a read failed.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchError {
    /// 401 or 403: the token is refused.
    Refused,
    /// 429: wait this many seconds (or a minute).
    Limited(Option<u64>),
    /// Anything else, for the status.
    Other(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Refused => f.write_str("Patreon refused the token"),
            FetchError::Limited(_) => f.write_str("Patreon is rate limiting; waiting"),
            FetchError::Other(e) => f.write_str(e),
        }
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .user_agent(concat!("castwright-engine/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// A GET with the token, as JSON.
fn get(agent: &ureq::Agent, url: &str, token: &str) -> Result<Value, FetchError> {
    let resp = agent
        .get(url)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| FetchError::Other(format!("can't reach Patreon: {}", short_error(&e))))?;
    reply(resp)
}

fn short_error(e: &ureq::Error) -> String {
    // ureq's errors carry no secrets, but keep them to one line.
    e.to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect()
}

fn reply(mut resp: ureq::http::Response<ureq::Body>) -> Result<Value, FetchError> {
    let status = resp.status().as_u16();
    match status {
        200..=299 => resp
            .body_mut()
            .read_json::<Value>()
            .map_err(|_| FetchError::Other("Patreon's answer isn't JSON".into())),
        401 | 403 => Err(FetchError::Refused),
        429 => {
            let wait = resp.body_mut().read_json::<Value>().ok().and_then(|v| {
                v["errors"][0]["retry_after_seconds"]
                    .as_u64()
                    .or_else(|| v["retry_after_seconds"].as_u64())
            });
            Err(FetchError::Limited(wait))
        }
        s => Err(FetchError::Other(format!("Patreon answered HTTP {s}"))),
    }
}

/// A short string attribute, trimmed, or nothing.
fn short(v: &Value, max: usize) -> Option<String> {
    let s = v.as_str()?.trim();
    (!s.is_empty()).then(|| s.chars().take(max).collect())
}

/// One active patron: name, tier title, tier cents.
pub type Patron = (String, Option<String>, u64);

/// One page of members: each active patron, and the cursor of the next page.
pub fn parse_members(doc: &Value) -> (Vec<Patron>, Option<String>) {
    let tiers: Vec<(&str, Option<String>, u64)> = doc["included"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|r| r["type"] == "tier")
                .filter_map(|r| {
                    Some((
                        r["id"].as_str()?,
                        short(&r["attributes"]["title"], MAX_TIER),
                        r["attributes"]["amount_cents"].as_u64().unwrap_or(0),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for m in doc["data"].as_array().into_iter().flatten() {
        if m["type"] != "member" || m["attributes"]["patron_status"] != "active_patron" {
            continue;
        }
        let Some(name) = short(&m["attributes"]["full_name"], MAX_NAME) else {
            continue;
        };
        let tier = m["relationships"]["currently_entitled_tiers"]["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let id = r["id"].as_str()?;
                tiers.iter().find(|t| t.0 == id)
            })
            .filter(|t| t.1.is_some())
            .max_by_key(|t| t.2);
        out.push(match tier {
            Some((_, title, cents)) => (name, title.clone(), *cents),
            None => (name, None, 0),
        });
    }
    let next = doc["meta"]["pagination"]["cursors"]["next"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    (out, next)
}

/// Reads every active patron of the token's campaign.
pub fn fetch_roster(base: &str, token: &str) -> Result<Roster, FetchError> {
    let agent = agent();
    let base = base.trim_end_matches('/');
    let campaigns = get(&agent, &format!("{base}/api/oauth2/v2/campaigns"), token)?;
    let id = campaigns["data"][0]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| FetchError::Other("this Patreon account has no campaign".into()))?
        .to_owned();
    let mut patrons = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut url = format!(
            "{base}/api/oauth2/v2/campaigns/{id}/members?include=currently_entitled_tiers\
             &fields%5Bmember%5D=full_name,patron_status&fields%5Btier%5D=title,amount_cents\
             &page%5Bcount%5D=1000"
        );
        if let Some(c) = &cursor {
            url.push_str("&page%5Bcursor%5D=");
            url.push_str(&crate::socketio::encode(c));
        }
        let page = get(&agent, &url, token)?;
        let (some, next) = parse_members(&page);
        patrons.extend(some);
        match next {
            Some(n) if Some(&n) != cursor.as_ref() => cursor = Some(n),
            _ => return Ok(Roster::from_patrons(patrons)),
        }
    }
    Err(FetchError::Other(
        "Patreon's member list never ended".into(),
    ))
}

/// Swaps the refresh token for a new pair.
pub fn refresh(base: &str, c: &Credentials) -> Result<Credentials, FetchError> {
    let (Some(rt), Some(id), Some(secret)) = (&c.refresh_token, &c.client_id, &c.client_secret)
    else {
        return Err(FetchError::Refused);
    };
    let url = format!("{}/api/oauth2/token", base.trim_end_matches('/'));
    let resp = agent()
        .post(&url)
        .send_form([
            ("grant_type", "refresh_token"),
            ("refresh_token", rt.as_str()),
            ("client_id", id.as_str()),
            ("client_secret", secret.as_str()),
        ])
        .map_err(|e| FetchError::Other(format!("can't reach Patreon: {}", short_error(&e))))?;
    let v = match reply(resp) {
        // A refused refresh is a refused sign-in.
        Err(FetchError::Other(_)) => return Err(FetchError::Refused),
        r => r?,
    };
    let access_token = short(&v["access_token"], 4096).ok_or(FetchError::Refused)?;
    Ok(Credentials {
        access_token,
        refresh_token: short(&v["refresh_token"], 4096).or_else(|| c.refresh_token.clone()),
        client_id: c.client_id.clone(),
        client_secret: c.client_secret.clone(),
    })
}

/// What `/status` shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub state: &'static str,
    pub patrons: usize,
    pub tiers: usize,
    /// Unix ms of the last good read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<u64>,
    pub fetches: u64,
    pub errors: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The status when the reader doesn't run.
pub fn off_json(why: &str) -> Value {
    json!({ "state": "off", "message": why })
}

/// Loads the stored sign-in.
pub type Load = Arc<dyn Fn() -> Result<Option<Credentials>, String> + Send + Sync>;
/// Keeps a refreshed sign-in.
pub type Save = Arc<dyn Fn(&Credentials) -> Result<(), String> + Send + Sync>;
/// Takes each new roster.
pub type OnRoster = Arc<dyn Fn(Roster) + Send + Sync>;

/// The reader's handle: its status.
#[derive(Clone, Default)]
pub struct PatreonRoster {
    status: Arc<Mutex<Status>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl PatreonRoster {
    pub fn new() -> Self {
        let s = Self::default();
        s.status.lock().unwrap().state = "starting";
        s
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        serde_json::to_value(self.status()).unwrap_or(Value::Null)
    }

    /// Runs the reader until the runtime stops; a panic is caught and it starts again.
    pub fn spawn(
        &self,
        cfg: Config,
        load: Load,
        save: Save,
        on_roster: OnRoster,
    ) -> tokio::task::JoinHandle<()> {
        let status = self.status.clone();
        tokio::spawn(async move {
            loop {
                let run = tokio::spawn(run(
                    cfg.clone(),
                    load.clone(),
                    save.clone(),
                    on_roster.clone(),
                    status.clone(),
                ));
                match run.await {
                    Err(e) if e.is_panic() => {
                        warn!("the Patreon roster reader crashed; starting it again");
                        status.lock().unwrap().message = Some("the roster reader crashed".into());
                        tokio::time::sleep(cfg.retry).await;
                    }
                    _ => return,
                }
            }
        })
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, FetchError> + Send + 'static,
) -> Result<T, FetchError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|_| Err(FetchError::Other("the Patreon call crashed".into())))
}

async fn run(cfg: Config, load: Load, save: Save, on_roster: OnRoster, status: Arc<Mutex<Status>>) {
    let set = |f: &dyn Fn(&mut Status)| f(&mut status.lock().unwrap());
    // The access token last refused, so a refused sign-in waits for a new one.
    let mut refused: Option<String> = None;
    loop {
        let creds = match load() {
            Ok(Some(c)) => c,
            Ok(None) => {
                set(&|s| {
                    s.state = "no-token";
                    s.message =
                        Some("no Patreon sign-in: run castwright-engine patreon-login".into());
                });
                tokio::time::sleep(cfg.recheck).await;
                continue;
            }
            Err(e) => {
                set(&|s| {
                    s.state = "error";
                    s.message = Some(e.clone());
                });
                tokio::time::sleep(cfg.recheck).await;
                continue;
            }
        };
        if refused.as_deref() == Some(creds.access_token.as_str()) {
            tokio::time::sleep(cfg.recheck).await;
            continue;
        }
        let base = cfg.base_url.clone();
        let token = creds.access_token.clone();
        let mut got = blocking(move || fetch_roster(&base, &token)).await;
        if got == Err(FetchError::Refused) && creds.refreshable() {
            let base = cfg.base_url.clone();
            let old = creds.clone();
            match blocking(move || refresh(&base, &old)).await {
                Ok(fresh) => {
                    if let Err(e) = save(&fresh) {
                        warn!("Patreon: the refreshed sign-in wasn't stored: {e}");
                    } else {
                        info!("Patreon: the token was refreshed");
                    }
                    let base = cfg.base_url.clone();
                    let token = fresh.access_token.clone();
                    got = blocking(move || fetch_roster(&base, &token)).await;
                }
                Err(e) => got = Err(e),
            }
        }
        let wait = match got {
            Ok(roster) => {
                let (patrons, tiers) = (roster.patrons(), roster.tiers.len());
                let first = status.lock().unwrap().fetched_at_ms.is_none();
                set(&|s| {
                    s.state = "ok";
                    s.patrons = patrons;
                    s.tiers = tiers;
                    s.fetched_at_ms = Some(now_ms());
                    s.fetches += 1;
                    s.message = None;
                });
                if first {
                    info!(patrons, tiers, "Patreon: roster read");
                }
                on_roster(roster);
                cfg.every
            }
            Err(FetchError::Refused) => {
                refused = Some(creds.access_token.clone());
                let msg =
                    "Patreon refused the token: run castwright-engine patreon-login with a new one";
                set(&|s| {
                    s.state = "refused";
                    s.errors += 1;
                    s.message = Some(msg.into());
                });
                warn!("{msg}");
                cfg.recheck
            }
            Err(e) => {
                let msg = e.to_string();
                let fresh = status.lock().unwrap().message.as_deref() != Some(msg.as_str());
                set(&|s| {
                    s.state = "error";
                    s.errors += 1;
                    s.message = Some(msg.clone());
                });
                if fresh {
                    warn!("Patreon roster: {msg}");
                }
                match e {
                    FetchError::Limited(secs) => {
                        Duration::from_secs(secs.unwrap_or(60).clamp(60, 3600))
                    }
                    _ => cfg.retry,
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_take_a_token_alone_or_the_whole_refresh_trio() {
        let c = Credentials::new(" tok ", "", "", "").unwrap();
        assert_eq!(c.access_token, "tok");
        assert!(!c.refreshable());
        assert!(
            Credentials::new("tok", "rt", "id", "secret")
                .unwrap()
                .refreshable()
        );
        let e = Credentials::new("tok", "rt", "", "").unwrap_err();
        assert!(e.contains("together"), "{e}");
        let e = Credentials::new("t o k", "", "", "").unwrap_err();
        assert!(!e.contains("t o k"), "errors never hold a value: {e}");
        assert!(Credentials::new("  ", "", "", "").is_err());
        let shown = format!("{:?}", Credentials::new("tok", "rt", "id", "sec").unwrap());
        for secret in ["tok", "rt", "\"id\"", "sec"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn every_minutes_is_checked() {
        let t: toml::Table = toml::from_str("[patreon]\nevery_minutes = 10").unwrap();
        let (c, p) = Config::from_extra(&t);
        assert!(p.is_empty());
        assert_eq!(c.every, Duration::from_secs(600));
        let t: toml::Table = toml::from_str("[patreon]\nevery_minutes = 1\ntoken = 'x'").unwrap();
        let (c, p) = Config::from_extra(&t);
        assert_eq!(p.len(), 2, "{p:?}");
        assert_eq!(c.every, Config::default().every);
    }

    #[test]
    fn a_page_keeps_active_patrons_with_their_dearest_tier() {
        let doc = json!({
            "data": [
                {"type": "member", "id": "a", "attributes": {"full_name": " Amy ", "patron_status": "active_patron"},
                 "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "1"}, {"type": "tier", "id": "2"}]}}},
                {"type": "member", "id": "b", "attributes": {"full_name": "Bo", "patron_status": "declined_patron"},
                 "relationships": {"currently_entitled_tiers": {"data": [{"type": "tier", "id": "1"}]}}},
                {"type": "member", "id": "c", "attributes": {"full_name": "Cy", "patron_status": "former_patron"}},
                {"type": "member", "id": "d", "attributes": {"full_name": null, "patron_status": "active_patron"}},
                {"type": "member", "id": "e", "attributes": {"full_name": "Eli", "patron_status": "active_patron"},
                 "relationships": {"currently_entitled_tiers": {"data": []}}},
                {"type": "member", "id": "f", "attributes": {"full_name": "Fay", "patron_status": null}}
            ],
            "included": [
                {"type": "tier", "id": "1", "attributes": {"title": "Bench Buddy", "amount_cents": 500}},
                {"type": "tier", "id": "2", "attributes": {"title": "Solder Sponsor", "amount_cents": 2500}}
            ],
            "meta": {"pagination": {"cursors": {"next": "abc=="}, "total": 6}}
        });
        let (got, next) = parse_members(&doc);
        assert_eq!(
            got,
            [
                ("Amy".to_owned(), Some("Solder Sponsor".to_owned()), 2500),
                ("Eli".to_owned(), None, 0),
            ]
        );
        assert_eq!(next.as_deref(), Some("abc=="));
        let (_, next) = parse_members(
            &json!({"data": [], "meta": {"pagination": {"cursors": {"next": null}}}}),
        );
        assert_eq!(next, None);
    }
}
