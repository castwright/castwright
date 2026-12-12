// SPDX-License-Identifier: AGPL-3.0-or-later
//! R19 (castwright/castwright#213): how YouTube bills `liveChatMessages.streamList`.
//!
//! Runs where the engine's YouTube sign-in lives (the keyring entry `castwright/youtube-oauth`)
//! and never prints it. Commands:
//!
//! - `create` — schedule one **unlisted** test broadcast (no stream bound, no video) and print
//!   its id and live chat id. Nothing else on the channel changes.
//! - `opens <n> <broadcast-id>` — open `streamList` n times in a row, each until the server
//!   closes it, carrying `nextPageToken`. Prints per open: how long it stayed open, how many
//!   responses and items arrived, and the item types. Costs 5 units per open if billed per call.
//! - `post <broadcast-id> <text>` — post one chat line as the channel (20 units). Only into the
//!   test broadcast's chat.
//! - `project` — the Cloud project number (from the client id), to find the quota page.
//!
//! Deleting the test broadcast is left to Studio, by hand.

use serde_json::{Value, json};
use std::io::Read;
use std::time::{Duration, Instant};

const API: &str = "https://www.googleapis.com/youtube/v3";
const STREAM: &str = "https://youtube.googleapis.com/youtube/v3/liveChat/messages/stream";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

#[derive(serde::Deserialize)]
struct Credentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

fn creds() -> Credentials {
    let raw = keyring::Entry::new("castwright", "youtube-oauth")
        .and_then(|e| e.get_password())
        .unwrap_or_else(|_| fail("no YouTube sign-in in the keyring (castwright/youtube-oauth)"));
    serde_json::from_str(&raw).unwrap_or_else(|_| fail("the stored YouTube sign-in is unreadable"))
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn agent(timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn access_token(c: &Credentials) -> String {
    let mut r = agent(15)
        .post(TOKEN_URL)
        .send_form([
            ("client_id", c.client_id.as_str()),
            ("client_secret", c.client_secret.as_str()),
            ("refresh_token", c.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .unwrap_or_else(|_| fail("token refresh failed"));
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    v["access_token"].as_str().map(str::to_string).unwrap_or_else(|| fail("token refresh refused"))
}

/// YouTube's error, without anything from the request.
fn error_of(v: &Value, status: u16) -> Value {
    json!({"status": status, "reason": v["error"]["errors"][0]["reason"], "message": v["error"]["message"]})
}

fn create(token: &str) {
    let start = (std::time::SystemTime::now() + Duration::from_secs(3 * 3600))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let body = json!({
        "snippet": {"title": "Castwright R19 quota probe (test, safe to delete)",
                     "scheduledStartTime": rfc3339(start)},
        "status": {"privacyStatus": "unlisted", "selfDeclaredMadeForKids": false},
        "contentDetails": {"enableAutoStart": false, "enableAutoStop": true}
    });
    let mut r = agent(15)
        .post(&format!("{API}/liveBroadcasts?part=snippet,status,contentDetails"))
        .header("Authorization", &format!("Bearer {token}"))
        .send_json(&body)
        .unwrap_or_else(|_| fail("liveBroadcasts.insert failed to send"));
    let status = r.status().as_u16();
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    if status != 200 {
        println!("{}", error_of(&v, status));
        std::process::exit(1);
    }
    println!("{}", json!({"broadcast": v["id"], "live_chat_id": v["snippet"]["liveChatId"],
        "life_cycle": v["status"]["lifeCycleStatus"], "privacy": v["status"]["privacyStatus"]}));
}

fn chat_id(token: &str, id: &str) -> String {
    let mut r = agent(15)
        .get(&format!("{API}/liveBroadcasts?part=snippet,status&id={id}"))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap_or_else(|_| fail("liveBroadcasts.list failed"));
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    eprintln!("{}", json!({"life_cycle": v["items"][0]["status"]["lifeCycleStatus"]}));
    v["items"][0]["snippet"]["liveChatId"].as_str().map(str::to_string)
        .unwrap_or_else(|| fail("that broadcast has no live chat id"))
}

/// Split a streamed JSON array (or concatenated objects) into top-level objects.
fn objects(buf: &str) -> Vec<Value> {
    let (mut depth, mut start, mut out, mut in_str, mut esc) = (0i32, None, Vec::new(), false, false);
    for (i, c) in buf.char_indices() {
        if in_str {
            if esc { esc = false } else if c == '\\' { esc = true } else if c == '"' { in_str = false }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => { if depth == 0 { start = Some(i) } depth += 1 }
            '}' => { depth -= 1; if depth == 0 { if let Some(s) = start.take() {
                if let Ok(v) = serde_json::from_str(&buf[s..=i]) { out.push(v) } } } }
            _ => {}
        }
    }
    out
}

fn opens(token: &str, n: u32, id: &str) {
    let chat = chat_id(token, id);
    let mut page: Option<String> = None;
    let gap = std::env::var("R19_GAP_S").ok().and_then(|s| s.parse().ok()).unwrap_or(0u64);
    for i in 1..=n {
        if i > 1 && gap > 0 { std::thread::sleep(Duration::from_secs(gap)); }
        let mut url = format!("{STREAM}?liveChatId={chat}&part=snippet&part=authorDetails");
        if let Some(p) = &page { url.push_str(&format!("&pageToken={p}")); }
        let t = Instant::now();
        let r = agent(60).get(&url).header("Authorization", &format!("Bearer {token}")).call();
        let mut resp = match r { Ok(r) => r, Err(e) => { println!("{}", json!({"open": i, "transport_error": e.to_string()})); continue } };
        let status = resp.status().as_u16();
        let mut body = String::new();
        let _ = resp.body_mut().as_reader().read_to_string(&mut body);
        let held_ms = t.elapsed().as_millis() as u64;
        let objs = objects(&body);
        if status != 200 {
            let v = objs.first().cloned().unwrap_or(Value::Null);
            println!("{}", json!({"open": i, "held_ms": held_ms, "error": error_of(&v, status)}));
            if status == 403 || status == 404 { break }
            continue;
        }
        let responses: Vec<&Value> = objs.iter().filter(|o| o.get("kind").is_some() || o.get("items").is_some() || o.get("nextPageToken").is_some()).collect();
        let mut types = std::collections::BTreeMap::new();
        let mut items = 0;
        for r in &responses {
            for it in r["items"].as_array().into_iter().flatten() {
                items += 1;
                *types.entry(it["snippet"]["type"].as_str().unwrap_or("?").to_string()).or_insert(0) += 1;
            }
            if let Some(p) = r["nextPageToken"].as_str() { page = Some(p.to_string()) }
        }
        println!("{}", json!({"open": i, "held_ms": held_ms, "bytes": body.len(), "responses": responses.len(),
            "items": items, "types": types, "has_page_token": page.is_some()}));
    }
}

fn post(token: &str, id: &str, text: &str) {
    let chat = chat_id(token, id);
    let body = json!({"snippet": {"liveChatId": chat, "type": "textMessageEvent",
                                   "textMessageDetails": {"messageText": text}}});
    let mut r = agent(15)
        .post(&format!("{API}/liveChat/messages?part=snippet"))
        .header("Authorization", &format!("Bearer {token}"))
        .send_json(&body)
        .unwrap_or_else(|_| fail("liveChatMessages.insert failed to send"));
    let status = r.status().as_u16();
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    if status == 200 { println!("{}", json!({"posted": text, "id": v["id"]})) } else { println!("{}", error_of(&v, status)) }
}

fn rfc3339(secs: u64) -> String {
    // Civil-from-days (Howard Hinnant), UTC.
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let c = creds();
    match args.first().map(String::as_str) {
        Some("project") => println!("{}", c.client_id.split('-').next().unwrap_or("?")),
        Some("create") => create(&access_token(&c)),
        Some("opens") => {
            let n = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            let id = args.get(2).unwrap_or_else(|| fail("opens <n> <broadcast-id>"));
            opens(&access_token(&c), n, id)
        }
        Some("post") => {
            let id = args.get(1).unwrap_or_else(|| fail("post <broadcast-id> <text>"));
            let text = args.get(2).unwrap_or_else(|| fail("post <broadcast-id> <text>"));
            post(&access_token(&c), id, text)
        }
        _ => fail("usage: yt_probe project | create | opens <n> <broadcast-id> | post <broadcast-id> <text>"),
    }
}
