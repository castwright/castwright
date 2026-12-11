// SPDX-License-Identifier: AGPL-3.0-or-later
//! The control channel: TLS on port 38000. Each message is `"CMAN"`, a 4-byte big-endian
//! length, then JSON. A request carries `"command"`; its answer is `"<command>_result"` with
//! `result`, `error_code` and `error_description`. The camera also pushes
//! `settings_updated_notification`s, which [`Session::call`] skips.
//!
//! The camera's cert is self-signed and made at boot (`CN=localhost, O=Mevo Inc.`), so there's
//! nothing to verify it against: the session accepts any cert. That's what the Mevo app does.
//! It's a camera on the LAN, and what it gets is camera settings.
//!
//! One controller at a time: [`Session::open`] holds the camera until it's dropped.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::{Value, json};

/// The control port.
pub const PORT: u16 = 38000;
/// The magic at the start of every message.
pub const MAGIC: &[u8; 4] = b"CMAN";
/// The largest message read (the full settings list is about 14 KB).
pub const MAX_MESSAGE: usize = 1 << 20;
/// How long a connect or an answer may take.
pub const TIMEOUT: Duration = Duration::from_secs(4);

/// One message as sent on the wire.
pub fn frame(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("JSON values serialize");
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Reads one message.
pub fn read_frame(r: &mut impl Read) -> Result<Value, String> {
    let mut head = [0u8; 8];
    r.read_exact(&mut head)
        .map_err(|e| format!("reading from the camera: {e}"))?;
    if &head[..4] != MAGIC {
        return Err(format!("not a Mevo message (starts {:02x?})", &head[..4]));
    }
    let len = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if len > MAX_MESSAGE {
        return Err(format!("a {len}-byte message is more than a camera sends"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)
        .map_err(|e| format!("reading from the camera: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("the camera sent bad JSON: {e}"))
}

/// Who's asking, as the camera's `authorize` wants it.
#[derive(Debug, Clone)]
pub struct Client {
    /// A UUID-shaped id; the camera shows it as the crop's owner.
    pub id: String,
    pub app_name: String,
    pub app_version: String,
}

impl Client {
    /// Castwright, with an id for this process.
    pub fn castwright() -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
            ^ u128::from(std::process::id()) << 64;
        let h = format!("{n:032X}");
        Self {
            id: format!(
                "{}-{}-{}-{}-{}",
                &h[..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..32]
            ),
            app_name: format!("Castwright/{}", castwright_core::VERSION),
            app_version: castwright_core::VERSION.into(),
        }
    }
}

/// A connected, authorized controller.
pub struct Session<S: Read + Write = StreamOwned<ClientConnection, TcpStream>> {
    stream: S,
    /// What `authorize` said: `protocol_version` and the like.
    pub hello: Value,
    /// This end's address on the connection: where a preview session would go.
    pub local_ip: Option<std::net::IpAddr>,
    /// A preview session is open ([`Session::start`]).
    started: bool,
}

impl Session {
    /// Connects to `host` (an IP or a name, with or without a port) and authorizes.
    pub fn open(host: &str, client: &Client) -> Result<Self, String> {
        let addr = resolve(host)?;
        let tcp = TcpStream::connect_timeout(&addr, TIMEOUT)
            .map_err(|e| format!("can't reach the Mevo at {addr}: {e}"))?;
        tcp.set_read_timeout(Some(TIMEOUT)).ok();
        tcp.set_write_timeout(Some(TIMEOUT)).ok();
        tcp.set_nodelay(true).ok();
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCert))
                .with_no_client_auth();
        let name = ServerName::try_from("localhost").expect("a valid name");
        let conn = ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
        let local_ip = tcp.local_addr().ok().map(|a| a.ip());
        let mut s = Self::authorize(StreamOwned::new(conn, tcp), client)?;
        s.local_ip = local_ip;
        Ok(s)
    }
}

impl<S: Read + Write> Session<S> {
    /// Authorizes over an open stream: the camera answers `authorize_result`.
    pub fn authorize(stream: S, client: &Client) -> Result<Self, String> {
        let mut s = Session {
            stream,
            hello: Value::Null,
            local_ip: None,
            started: false,
        };
        let hello = s.call(json!({
            "command": "authorize",
            "client_id": client.id,
            "app_name": client.app_name,
            "app_version": client.app_version,
            "password": "",
            "features": 59,
        }))?;
        s.hello = hello;
        Ok(s)
    }

    /// Sends `msg` and returns its `_result`, skipping notifications that arrive between.
    /// A `"result": false` is an error with the camera's description.
    pub fn call(&mut self, msg: Value) -> Result<Value, String> {
        let command = msg["command"]
            .as_str()
            .ok_or("a message needs a command")?
            .to_string();
        self.stream
            .write_all(&frame(&msg))
            .and_then(|()| self.stream.flush())
            .map_err(|e| format!("sending `{command}` to the camera: {e}"))?;
        let want = format!("{command}_result");
        loop {
            let reply = read_frame(&mut self.stream)?;
            if reply["command"] != want.as_str() {
                continue;
            }
            if reply["result"] == false {
                let why = reply["error_description"].as_str().unwrap_or_default();
                let code = &reply["error_code"];
                return Err(format!(
                    "the camera refused `{command}` (error {code}){}",
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!(": {why}")
                    }
                ));
            }
            return Ok(reply);
        }
    }

    /// Opens a preview session, once per session: the camera takes crops only from a client
    /// with one ("Someone else is already blocking this camera", error 84, otherwise; seen
    /// 2026-12-11). It sends no video until the client asks over UDP, which Castwright never
    /// does, so this costs the camera nothing on the air: the smallest size, as the app's own
    /// `start` without its bitrate tables, which the camera doesn't need.
    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        let ip = self
            .local_ip
            .map_or_else(|| "0.0.0.0".to_string(), |ip| ip.to_string());
        self.call(json!({
            "command": "start",
            "socks_ip": ip,
            "socks_port": 9050,
            "width": 640,
            "height": 360,
            "enc_type": 2,
            "ping_interval": 10,
            "force": false,
        }))?;
        self.started = true;
        Ok(())
    }

    /// `get_settings` for `names` only: the full list carries the camera's saved platform
    /// tokens, so nothing asks for it.
    pub fn get_settings(&mut self, names: &[&str]) -> Result<Value, String> {
        self.call(json!({ "command": "get_settings", "settings": names }))
    }

    /// `set_settings`; returns the names the camera left `unapplied`.
    pub fn set_settings(
        &mut self,
        values: serde_json::Map<String, Value>,
    ) -> Result<Vec<String>, String> {
        let mut msg = values;
        msg.insert("command".into(), "set_settings".into());
        let r = self.call(Value::Object(msg))?;
        Ok(r["unapplied"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default())
    }
}

fn resolve(host: &str) -> Result<SocketAddr, String> {
    let with_port =
        if host.contains(':') && !host.starts_with('[') && host.matches(':').count() == 1 {
            host.to_string()
        } else {
            format!("{host}:{PORT}")
        };
    with_port
        .to_socket_addrs()
        .map_err(|e| format!("can't find the Mevo at {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("can't find the Mevo at {host}"))
}

/// Accepts the camera's cert, whatever it is (see the module notes); signatures are still
/// checked, so the session is encrypted to whoever holds that cert's key.
#[derive(Debug)]
struct AnyCert;

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let msg = json!({"command": "ping"});
        let bytes = frame(&msg);
        // As the app sent it: CMAN, then 26 bytes of JSON (theirs had no spaces either).
        assert_eq!(&bytes[..8], b"CMAN\0\0\0\x12");
        assert_eq!(read_frame(&mut &bytes[..]).unwrap(), msg);
    }

    #[test]
    fn a_stranger_or_a_giant_is_refused() {
        assert!(
            read_frame(&mut &b"HTTP/1.1 200 OK\r\n"[..])
                .unwrap_err()
                .contains("not a Mevo")
        );
        let mut huge = b"CMAN".to_vec();
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(
            read_frame(&mut &huge[..])
                .unwrap_err()
                .contains("more than")
        );
    }

    #[test]
    fn hosts_get_the_control_port() {
        assert_eq!(resolve("127.0.0.1").unwrap().port(), PORT);
        assert_eq!(resolve("127.0.0.1:9").unwrap().port(), 9);
    }

    #[test]
    fn a_client_id_is_uuid_shaped() {
        let id = Client::castwright().id;
        let parts: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12], "{id}");
    }
}
