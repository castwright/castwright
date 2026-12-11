// SPDX-License-Identifier: AGPL-3.0-or-later
//! Engine.IO and socket.io, spoken by hand over the same WebSocket stack the Twitch client
//! uses. Shared by the tip sources that connect out to a socket.io server: StreamElements
//! (#227) and Streamlabs (#433).
//!
//! Only what a read-only client needs: the open packet's ping timings, pings and pongs, the
//! default namespace's connect and connect error, and events with their first argument.
//! `who` names the service in every error, so a status line says whose socket dropped.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use crate::streamelements::clip;

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One Engine.IO packet, as far as the client cares.
#[derive(Debug, PartialEq)]
pub(crate) enum Packet {
    Open {
        ping_interval: Duration,
        ping_timeout: Duration,
    },
    Close,
    Ping(String),
    Pong,
    /// A socket.io `CONNECT` on the default namespace.
    Connected,
    /// A socket.io `CONNECT_ERROR` (v3+) or `ERROR` (v2), or `DISCONNECT`.
    Refused(String),
    /// A socket.io `EVENT`: its name and first argument.
    Event(String, Value),
    Other,
}

/// Reads one text frame. `who` names the service in a disconnect.
pub(crate) fn packet(t: &str, who: &str) -> Packet {
    let mut chars = t.chars();
    match chars.next() {
        Some('0') => {
            let v: Value = serde_json::from_str(chars.as_str()).unwrap_or(Value::Null);
            let ms = |k: &str, d: u64| Duration::from_millis(v[k].as_u64().unwrap_or(d));
            Packet::Open {
                ping_interval: ms("pingInterval", 25_000),
                ping_timeout: ms("pingTimeout", 20_000),
            }
        }
        Some('1') => Packet::Close,
        Some('2') => Packet::Ping(chars.as_str().to_string()),
        Some('3') => Packet::Pong,
        Some('4') => {
            let rest = chars.as_str();
            let mut sio = rest.chars();
            let ty = sio.next();
            let body = sio.as_str();
            // A namespace other than `/` (`/nsp,…`) isn't ours.
            if body.starts_with('/') {
                return Packet::Other;
            }
            // An event may carry an ack id before its array.
            let body = body.trim_start_matches(|c: char| c.is_ascii_digit());
            match ty {
                Some('0') => Packet::Connected,
                Some('1') => Packet::Refused(format!("{who} disconnected the socket")),
                Some('4') => {
                    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    let why = v["message"]
                        .as_str()
                        .or(v.as_str())
                        .map(|s| clip(s, 200))
                        .unwrap_or_else(|| "socket.io error".into());
                    Packet::Refused(why)
                }
                Some('2') => match serde_json::from_str::<Value>(body) {
                    Ok(Value::Array(mut a)) if !a.is_empty() => match a.remove(0) {
                        Value::String(name) => {
                            let arg = if a.is_empty() {
                                Value::Null
                            } else {
                                a.remove(0)
                            };
                            Packet::Event(name, arg)
                        }
                        _ => Packet::Other,
                    },
                    _ => Packet::Other,
                },
                _ => Packet::Other,
            }
        }
        _ => Packet::Other,
    }
}

/// The next packet, waiting until `deadline`.
pub(crate) async fn next(
    ws: &mut Ws,
    deadline: tokio::time::Instant,
    who: &str,
) -> Result<Packet, String> {
    loop {
        let msg = match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => return Err(format!("{who} went quiet (no ping)")),
            Ok(None) => return Err("the socket ended".into()),
            Ok(Some(Err(e))) => return Err(format!("{who} socket: {e}")),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Text(t) => return Ok(packet(&t, who)),
            Message::Close(c) => {
                return Err(c.map_or_else(
                    || format!("{who} closed the socket"),
                    |c| format!("{who} closed the socket ({})", u16::from(c.code)),
                ));
            }
            _ => {}
        }
    }
}

pub(crate) async fn send(ws: &mut Ws, t: String, who: &str) -> Result<(), String> {
    ws.send(Message::Text(t.into()))
        .await
        .map_err(|e| format!("{who} socket: {e}"))
}

/// The socket URL for Engine.IO `eio` under `base_url`, with `query` (already encoded) added.
pub(crate) fn url(base_url: &str, eio: u8, query: &str) -> String {
    format!(
        "{}/socket.io/?EIO={eio}&transport=websocket{query}",
        base_url.trim_end_matches('/'),
    )
}

/// Percent-encodes a query value: everything but unreserved characters.
pub(crate) fn encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn engine_io_packets_parse() {
        assert_eq!(
            packet(r#"0{"sid":"s","pingInterval":100,"pingTimeout":50}"#, "X"),
            Packet::Open {
                ping_interval: Duration::from_millis(100),
                ping_timeout: Duration::from_millis(50)
            }
        );
        assert_eq!(packet("2", "X"), Packet::Ping(String::new()));
        assert_eq!(packet("2probe", "X"), Packet::Ping("probe".into()));
        assert_eq!(packet("40", "X"), Packet::Connected);
        assert_eq!(packet(r#"40{"sid":"x"}"#, "X"), Packet::Connected);
        assert_eq!(packet("40/admin,", "X"), Packet::Other);
        assert_eq!(
            packet(r#"42["event",{"type":"tip"}]"#, "X"),
            Packet::Event("event".into(), json!({"type": "tip"}))
        );
        assert_eq!(
            packet(r#"4212["authenticated"]"#, "X"),
            Packet::Event("authenticated".into(), Value::Null)
        );
        assert_eq!(
            packet(r#"44{"message":"nope"}"#, "X"),
            Packet::Refused("nope".into())
        );
        // socket.io 2's error is a bare string.
        assert_eq!(
            packet(r#"44"Authentication error""#, "X"),
            Packet::Refused("Authentication error".into())
        );
        assert_eq!(
            packet("41", "Streamlabs"),
            Packet::Refused("Streamlabs disconnected the socket".into())
        );
        assert_eq!(packet("1", "X"), Packet::Close);
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(encode("eyJ.a-b_c~"), "eyJ.a-b_c~");
        assert_eq!(encode("a b&c=d/+"), "a%20b%26c%3Dd%2F%2B");
        assert_eq!(
            url("ws://h/", 3, "&token=x"),
            "ws://h/socket.io/?EIO=3&transport=websocket&token=x"
        );
    }
}
