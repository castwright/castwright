// SPDX-License-Identifier: MIT OR Apache-2.0
//! The suite against scripted plugins over attach mode: one that behaves, and ones that each
//! break one rule. The suite has to catch every one.

use std::path::PathBuf;
use std::time::Duration;

use castwright_plugin_fake::report::Report;
use castwright_plugin_fake::{Fake, Options};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const MANIFEST: &str = r#"
id = "mock"
name = "Mock"
version = "1.0.0"
api = "1"
permissions = ["chat:publish", "events:publish:external", "data:write:own", "actions:provide"]

[provides]
actions = [{ id = "ping", name = "Ping" }]
"#;

/// A fresh `<tmp>/<n>/mock/` holding `manifest`, one per call. A counter, not the clock: on
/// Windows two tests can read the same 100 ns tick, share a folder, and one reads the other's
/// manifest mid-write (empty).
fn plugin_dir(manifest: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("cw-fake-test-{}-{n}", std::process::id()))
        .join("mock");
    // Left over from an earlier run that had this pid.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("castwright-plugin.toml"), manifest).unwrap();
    dir
}

fn options(dir: PathBuf) -> Options {
    let mut o = Options::new(dir);
    o.attach = true;
    o.quiet = true;
    o.observe = Duration::from_millis(200);
    o.hello_timeout = Duration::from_secs(3);
    o
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(api: &str, token: &str) -> Ws {
    let mut req = format!("{}/ws", api.replacen("http", "ws", 1))
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

async fn send(ws: &mut Ws, frame: Value) {
    ws.send(Message::text(frame.to_string())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> Option<Value> {
    loop {
        match ws.next().await? {
            Ok(Message::Text(t)) => return serde_json::from_str(t.as_str()).ok(),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

fn hello() -> Value {
    json!({ "id": 1, "method": "plugin.hello",
            "params": { "id": "mock", "version": "1.0.0", "api": "1", "provides": { "actions": ["ping"] } } })
}

/// The well-behaved loop after hello: answer actions, leave on shutdown.
async fn serve(mut ws: Ws) {
    while let Some(f) = recv(&mut ws).await {
        match f["event"].as_str() {
            Some("plugin.action") => {
                let call_id = f["data"]["call_id"].clone();
                send(&mut ws, json!({ "id": 99, "method": "plugin.action.result",
                                      "params": { "call_id": call_id, "result": { "pong": true } } }))
                    .await;
            }
            Some("plugin.shutdown") => {
                let _ = ws.close(None).await;
                return;
            }
            _ => {}
        }
    }
}

/// Starts the fake, runs `plugin` against it, and returns the report.
async fn suite<F, Fut>(o: Options, plugin: F) -> Report
where
    F: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let fake = Fake::start(o)
        .await
        .unwrap_or_else(|r| panic!("{}", r.failures()));
    tokio::spawn(plugin(fake.api_url(), fake.token().to_owned()));
    fake.run().await
}

fn has_failure(r: &Report, step: &str, needle: &str) -> bool {
    r.checks.iter().any(|c| {
        c.outcome == castwright_plugin_fake::report::Outcome::Fail
            && c.step == step
            && c.detail.contains(needle)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_good_plugin_passes() {
    let mut o = options(plugin_dir(MANIFEST));
    o.expect = vec![("chat.publish".into(), 1), ("data.set".into(), 1)];
    let r = suite(o, |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, hello()).await;
        let answer = recv(&mut ws).await.unwrap();
        assert_eq!(answer["result"]["granted"].as_array().unwrap().len(), 4);
        send(&mut ws, json!({ "id": 2, "method": "chat.publish", "params": { "event": "chat.message", "data": {
            "id": "m1", "at": "2026-12-07T20:16:03Z", "platform": "twitch", "channel": "mock",
            "user": { "id": "u1", "display": "U1" }, "parts": [{ "type": "text", "text": "hi" }], "kind": "chat" } } }))
            .await;
        send(&mut ws, json!({ "id": 3, "method": "data.set", "params": { "key": "plugin.mock.n", "value": 1 } })).await;
        serve(ws).await;
    })
    .await;
    assert!(!r.failed(), "{}", r.failures());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_before_hello_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(
            &mut ws,
            json!({ "id": 1, "method": "chat.get", "params": {} }),
        )
        .await;
        let answer = recv(&mut ws).await.unwrap();
        assert_eq!(answer["error"]["code"], 403);
        send(&mut ws, hello()).await;
        serve(ws).await;
    })
    .await;
    assert!(has_failure(&r, "hello", "before plugin.hello"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_chat_message_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, hello()).await;
        recv(&mut ws).await;
        // No user, and an http emote.
        send(&mut ws, json!({ "id": 2, "method": "chat.publish", "params": { "event": "chat.message", "data": {
            "id": "m1", "at": "2026-12-07T20:16:03Z", "platform": "twitch", "channel": "mock",
            "parts": [{ "type": "emote", "url": "http://x/1.png", "alt": "x" }], "kind": "chat" } } }))
            .await;
        let answer = recv(&mut ws).await.unwrap();
        assert_eq!(answer["error"]["code"], 400);
        serve(ws).await;
    })
    .await;
    assert!(
        has_failure(&r, "chat.publish", "chat-event.schema.json"),
        "{r:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_outside_the_grant_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, hello()).await;
        recv(&mut ws).await;
        send(&mut ws, json!({ "id": 2, "method": "stream-events.publish", "params": {
            "at": "2026-12-07T20:16:03Z", "platform": "twitch", "kind": "follow" } }))
            .await;
        send(&mut ws, json!({ "id": 3, "method": "data.set", "params": { "key": "scene.title", "value": "x" } })).await;
        send(&mut ws, json!({ "id": 4, "method": "live.set", "params": { "live": true } })).await;
        serve(ws).await;
    })
    .await;
    assert!(
        has_failure(&r, "stream-events.publish", "events:publish:twitch"),
        "{r:?}"
    );
    assert!(has_failure(&r, "data.set", "plugin.mock."), "{r:?}");
    assert!(has_failure(&r, "live.set", "live:control"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hello_that_doesnt_match_the_manifest_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, json!({ "id": 1, "method": "plugin.hello",
            "params": { "id": "mock", "version": "2.0.0", "api": "1", "provides": { "actions": ["pong"] } } }))
            .await;
        let answer = recv(&mut ws).await.unwrap();
        assert_eq!(answer["error"]["code"], 409);
    })
    .await;
    assert!(has_failure(&r, "hello", "manifest says `1.0.0`"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_action_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, hello()).await;
        // Never answers plugin.action, and ignores shutdown.
        while recv(&mut ws).await.is_some() {}
    })
    .await;
    assert!(
        has_failure(&r, "actions", "no plugin.action.result"),
        "{r:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wrong_token_never_connects() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, _token| async move {
        let mut req = format!("{}/ws", api.replacen("http", "ws", 1))
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("Authorization", "Bearer nope".parse().unwrap());
        assert!(tokio_tungstenite::connect_async(req).await.is_err());
    })
    .await;
    assert!(has_failure(&r, "connect", "wrong token"), "{r:?}");
    assert!(has_failure(&r, "hello", "no plugin.hello"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_on_an_unknown_event_fails() {
    let r = suite(options(plugin_dir(MANIFEST)), |api, token| async move {
        let mut ws = connect(&api, &token).await;
        send(&mut ws, hello()).await;
        recv(&mut ws).await;
        while let Some(f) = recv(&mut ws).await {
            if f["event"] == "fake.unknown-event" {
                let _ = ws.close(None).await;
                return;
            }
        }
    })
    .await;
    assert!(has_failure(&r, "forward-compat", "unknown event"), "{r:?}");
}

#[tokio::test]
async fn a_bad_manifest_never_starts() {
    // Wrong folder name is reported, and a schema failure stops the run.
    let dir = plugin_dir(&MANIFEST.replace("api = \"1\"", "api = \"2\""));
    let Err(r) = Fake::start(options(dir)).await else {
        panic!("a manifest with api = 2 started");
    };
    assert!(has_failure(&r, "manifest", "manifest.schema.json"), "{r:?}");
}

#[test]
fn every_schema_file_is_built_in() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/plugin/v1");
    let mut on_disk: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".schema.json"))
        .collect();
    on_disk.sort();
    let built_in: Vec<String> = castwright_plugin_fake::schema::FILES
        .iter()
        .map(|(n, _)| (*n).to_owned())
        .collect();
    assert_eq!(on_disk, built_in, "add new schema files to schema::FILES");
}
