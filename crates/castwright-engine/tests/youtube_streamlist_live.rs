// SPDX-License-Identifier: AGPL-3.0-or-later
//! `liveChatMessages.streamList` read live (#539): each message the server pushes reaches the
//! reader while the stream is still open, before the next one is sent, not in a batch when
//! the server closes it. Nothing here talks to googleapis.com.
//!
//! The fake is a server-streaming answer: a JSON array whose objects go out one at a time,
//! each one waiting until the reader has handed the last one on. If the client asks for gzip
//! it gets it, from an encoder that only flushes at the end, the way a buffering compressor
//! in front of a stream holds bytes back.

mod common;

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use castwright_engine::youtube::Api as YouTube;
use serde_json::{Value, json};

/// How long the fake waits for the reader to hand a message on before sending the next.
const HAND_ON: Duration = Duration::from_secs(3);

fn message(id: &str) -> String {
    json!({"kind": "youtube#liveChatMessageListResponse", "nextPageToken": format!("after-{id}"),
           "items": [{"kind": "youtube#liveChatMessage", "id": id,
                      "snippet": {"type": "textMessageEvent", "liveChatId": "CHAT",
                                  "publishedAt": "2026-12-15T21:00:00+00:00",
                                  "displayMessage": id,
                                  "textMessageDetails": {"messageText": id}},
                      "authorDetails": {"channelId": "UCviewer", "displayName": "viewer"}}]})
    .to_string()
}

/// What the fake saw: the request's head, and for each message whether the reader had it
/// before the fake moved on.
struct Seen {
    head: String,
    handed_on: Vec<bool>,
}

/// One chunk of a chunked body.
fn chunk(c: &mut TcpStream, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let _ = write!(c, "{:x}\r\n", bytes.len());
    let _ = c.write_all(bytes);
    let _ = c.write_all(b"\r\n");
    let _ = c.flush();
}

/// A `streamList` stand-in for one open: `[`, then each message, waiting up to [`HAND_ON`]
/// for the reader to say it has it, then a pause with the stream still open, then `]` and
/// the close.
fn fake(
    ids: &'static [&'static str],
    got: mpsc::Receiver<String>,
) -> (String, mpsc::Receiver<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (tx, seen) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let (head, _) = common::read_request(&mut c);
        let gzip = head.lines().any(|l| {
            let l = l.to_ascii_lowercase();
            l.starts_with("accept-encoding:") && l.contains("gzip")
        });
        let _ = write!(
            c,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=UTF-8\r\n{}Transfer-Encoding: chunked\r\n\r\n",
            if gzip {
                "Content-Encoding: gzip\r\n"
            } else {
                ""
            }
        );
        let mut enc =
            gzip.then(|| flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
        let mut send = |c: &mut TcpStream, s: &str| match &mut enc {
            // Compressed, and whatever the encoder lets out (nothing much until it finishes).
            Some(e) => {
                e.write_all(s.as_bytes()).unwrap();
                let out = std::mem::take(e.get_mut());
                chunk(c, &out);
            }
            None => chunk(c, s.as_bytes()),
        };
        let mut handed_on = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let sep = if i == 0 { "[" } else { "\n," };
            send(&mut c, &format!("{sep}{}", message(id)));
            handed_on.push(got.recv_timeout(HAND_ON).as_deref() == Ok(*id));
        }
        // Still open: the reader must not be waiting on the close to see what it has.
        std::thread::sleep(Duration::from_millis(300));
        send(&mut c, "\n]");
        if let Some(e) = enc.take() {
            chunk(&mut c, &e.finish().unwrap());
        }
        common::respond(&mut c, "0\r\n\r\n");
        let _ = tx.send(Seen { head, handed_on });
    });
    (base, seen)
}

/// Reads one open of the fake, handing each message's id back as it arrives. Returns what
/// the fake saw, and when the open ended against when the last message arrived.
fn read_one_open(ids: &'static [&'static str]) -> (Seen, Vec<String>) {
    let (to_fake, got) = mpsc::channel();
    let (base, seen) = fake(ids, got);
    let api = YouTube::at(&base, "test-token", None);
    let mut arrived = Vec::new();
    let mut last = Instant::now();
    api.stream_chat("CHAT", None, &mut |v: Value| {
        for item in v["items"].as_array().into_iter().flatten() {
            let id = item["id"].as_str().unwrap().to_string();
            arrived.push(id.clone());
            last = Instant::now();
            let _ = to_fake.send(id);
        }
    })
    .expect("the open reads to its end");
    let ended = Instant::now();
    assert!(
        ended.duration_since(last) >= Duration::from_millis(250),
        "the last message came in the open, not with the close"
    );
    (seen.recv_timeout(Duration::from_secs(5)).unwrap(), arrived)
}

#[test]
fn each_message_reaches_the_reader_before_the_next_is_sent() {
    let (seen, arrived) = read_one_open(&["M1", "M2", "M3"]);
    assert_eq!(arrived, ["M1", "M2", "M3"], "in order, each once");
    assert_eq!(
        seen.handed_on,
        [true, true, true],
        "each message was handed on while the stream was open, before the next was sent"
    );
}

#[test]
fn the_stream_is_asked_for_uncompressed() {
    let (seen, _) = read_one_open(&["M1"]);
    let head = seen.head.to_ascii_lowercase();
    assert!(
        head.lines().any(|l| l == "accept-encoding: identity"),
        "a compressor in front of the stream can hold messages back: {head}"
    );
    assert!(!head.contains("gzip"), "{head}");
}
