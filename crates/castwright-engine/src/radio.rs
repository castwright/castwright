// SPDX-License-Identifier: AGPL-3.0-or-later
//! Radio outputs (#857): Program's audio, encoded by the media layer, sent to an Icecast 2 or
//! SHOUTcast v1 server by a small source client of our own. The config is
//! [`castwright_core::radio`].
//!
//! **Why not `shout2send`:** libshout's TLS mode defaults to "auto", which quietly falls back
//! to plain text, and GStreamer's `shout2send` has no property to change that. Here TLS on
//! means TLS (rustls, checked against the bundled webpki roots, so a self-signed or
//! private-CA certificate is refused) or an error, never a fallback.
//!
//! - **Icecast 2:** `PUT /mount HTTP/1.1` with Basic auth, `Content-Type`, the `Ice-*`
//!   headers and `Expect: 100-continue`; a `100` or `200` answer, then the stream's bytes.
//!   Now Playing is `GET /admin/metadata?mount=…&mode=updinfo&charset=UTF-8&song=…` with the same auth;
//!   listeners come from `/status-json.xsl`.
//! - **Now Playing on Ogg (Opus, Vorbis):** the encode ends its Ogg chain and starts a new one
//!   whose comment header carries `TITLE`, on the same connection — what BUTT and other Ogg
//!   source clients do, and the only way an Opus mount takes a title (Icecast answers 200 to
//!   the admin endpoint for one and changes nothing). Vorbis also gets the admin call, which
//!   Icecast honours for it, so the server's status page and its listeners agree straight
//!   away; Opus skips it.
//! - **SHOUTcast v1:** on the source port (the listener port + 1), the password and a line
//!   break; an `OK2` answer, then `icy-*` headers, a blank line and the bytes. Now Playing is
//!   `GET /admin.cgi?pass=…&mode=updinfo&song=…` and listeners come from `/7.html`, both on the
//!   listener port. SHOUTcast v1 reads no titles from inside a stream, so `admin.cgi` is sent
//!   for every codec; an Ogg stream gets its new chain as well, for players that read it.
//!
//! **States:** Disconnected → Connecting → Live; a drop goes to Reconnecting, and after
//! `reconnect_delay_s` back to Connecting. `retry_limit` failed tries in a row (0: no limit)
//! end in Error, which keeps the last error. Problems no retry can fix (no password) go to
//! Error at once.
//!
//! **Now Playing from the CDJs** (#685): with `now_playing = "cdj"` (the default), each new
//! track the DJ listener hears goes out as `Artist - Title` while the radio is live
//! ([`Radios::dj_track`]), on a pusher thread of its own so the listener never waits on a
//! server. A song already on the server isn't sent again, and a reconnect sends the track
//! playing now. Pushes by hand work too; the next track change replaces them. While such an
//! output runs ([`Radios::follows_cdj`]) the DJ listener runs for it, video stream or not, so
//! a radio-only DJ show gets Now Playing too.
//!
//! Each output runs on its own thread, so a radio that can't connect never holds up going
//! live or the video outputs. The source password is read from the keyring on that thread,
//! kept in memory only while it runs, and never logged.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine as _;
use castwright_core::radio::{NowPlayingFrom, Protocol, Radio};
use serde_json::{Value, json};
use tracing::{info, warn};

/// What a radio output says to servers it talks to.
const USER_AGENT: &str = concat!("Castwright/", env!("CARGO_PKG_VERSION"));
/// SHOUTcast v1 answers `/7.html` only to a browser-looking agent.
const SHOUTCAST_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; Castwright/",
    env!("CARGO_PKG_VERSION"),
    ")"
);

/// The longest HTTP answer head or status page read.
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;

/// A source password. Its `Debug` never shows it.
#[derive(Clone)]
pub struct Password(String);

impl Password {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(…)")
    }
}

/// Where `r`'s password is: its `password_ref`, else `keyring:<sign-in service>/radio-<id>`.
pub fn password_ref(r: &Radio) -> String {
    r.password_ref
        .clone()
        .unwrap_or_else(|| crate::secrets::sign_in_ref(&r.default_password_account()))
}

/// Read `r`'s password. The error says where to store it, never what it is.
pub fn resolve_password(r: &Radio) -> Result<Password, String> {
    let reference = password_ref(r);
    match crate::secrets::lookup(&reference)? {
        Some(p) if !p.is_empty() => Ok(Password(p)),
        _ if r.password_ref.is_some() => Err(format!(
            "no source password at `{reference}` (the radio's password_ref)"
        )),
        _ => Err(format!(
            "no source password in the keyring at `{reference}`: store it with `castwright-engine set-radio-password {}`",
            r.id
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// The connection

/// Timeouts and intervals. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub connect: Duration,
    /// How long a write or an answer may take before the server counts as gone.
    pub io: Duration,
    /// How often listeners are read while live.
    pub poll: Duration,
    /// How long to wait for the encoder's next chunk before checking for a stop.
    pub feed: Duration,
    /// The reconnect delay, when it isn't the config's (tests).
    pub reconnect: Option<Duration>,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            io: Duration::from_secs(15),
            poll: Duration::from_secs(15),
            feed: Duration::from_millis(500),
            reconnect: None,
        }
    }
}

/// A connection to the server: plain TCP, or TLS over it.
pub enum Transport {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// Connect to `host:port`, over TLS when `tls`. With TLS on, the handshake has to finish
/// (certificate checked against the bundled webpki roots) before anything is sent: a server that
/// doesn't speak TLS is an error, never a plain-text connection. A handle on the socket goes
/// in `slot` as soon as it's open, so a stop can shut it from another thread mid-handshake.
pub fn connect(
    host: &str,
    port: u16,
    tls: bool,
    t: &Timing,
    slot: Option<&Mutex<Option<TcpStream>>>,
) -> Result<Transport, String> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("can't find {host}: {e}"))?
        .collect();
    let mut last = format!("can't find {host}");
    let mut sock = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, t.connect) {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(e) => last = format!("can't connect to {host}:{port}: {e}"),
        }
    }
    let sock = sock.ok_or(last)?;
    sock.set_read_timeout(Some(t.io))
        .map_err(|e| e.to_string())?;
    sock.set_write_timeout(Some(t.io))
        .map_err(|e| e.to_string())?;
    let _ = sock.set_nodelay(true);
    if let Some(slot) = slot {
        *slot.lock().unwrap() = Some(sock.try_clone().map_err(|e| e.to_string())?);
    }
    if !tls {
        return Ok(Transport::Plain(sock));
    }
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| format!("`{host}` isn't a name TLS can check"))?;
    let conn = rustls::ClientConnection::new(tls_config(), name)
        .map_err(|e| format!("TLS to {host}: {e}"))?;
    let mut stream = rustls::StreamOwned::new(conn, sock);
    // Finish the handshake now: until it has, nothing of ours may go out.
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|e| format!("TLS to {host}:{port} failed: {e}"))?;
    }
    Ok(Transport::Tls(Box::new(stream)))
}

fn basic_auth(user: &str, password: &Password) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{}", password.expose()))
}

/// `Host:` for `host:port`, with an IPv6 address in brackets.
fn host_header(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Icecast's `PUT` that opens the mount. Holds the password: never log it.
pub fn icecast_request(r: &Radio, password: &Password) -> String {
    let mut h = format!(
        "PUT {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\nUser-Agent: {USER_AGENT}\r\nContent-Type: {}\r\n",
        r.mount,
        host_header(&r.host, r.port),
        basic_auth(r.username(), password),
        r.codec.content_type(),
    );
    h.push_str(&format!("Ice-Public: {}\r\n", u8::from(r.public)));
    h.push_str(&format!("Ice-Name: {}\r\n", r.stream_name()));
    for (name, value) in [
        ("Ice-Description", &r.description),
        ("Ice-Genre", &r.genre),
        ("Ice-Url", &r.url),
    ] {
        if let Some(v) = value {
            h.push_str(&format!("{name}: {v}\r\n"));
        }
    }
    h.push_str(&format!(
        "Ice-Audio-Info: ice-samplerate={};ice-bitrate={};ice-channels={}\r\n",
        r.sample_rate(),
        r.bitrate_kbps,
        r.channels
    ));
    h.push_str("Expect: 100-continue\r\n\r\n");
    h
}

/// SHOUTcast v1's headers, sent after the server took the password.
pub fn shoutcast_headers(r: &Radio) -> String {
    let mut h = format!("icy-name:{}\r\n", r.stream_name());
    if let Some(g) = &r.genre {
        h.push_str(&format!("icy-genre:{g}\r\n"));
    }
    if let Some(u) = &r.url {
        h.push_str(&format!("icy-url:{u}\r\n"));
    }
    h.push_str(&format!("icy-pub:{}\r\n", u8::from(r.public)));
    h.push_str(&format!("icy-br:{}\r\n", r.bitrate_kbps));
    h.push_str(&format!("content-type:{}\r\n\r\n", r.codec.content_type()));
    h
}

/// Percent-encode everything but RFC 3986's unreserved characters.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The path that sets Now Playing. SHOUTcast's holds the password: never log it.
///
/// Icecast reads `song` as Latin-1 on an MP3 mount unless told otherwise, so "Ü" showed as
/// "Ãœ" on the bench's Icecast 2.5; `charset=UTF-8` says what the bytes are.
pub fn metadata_path(r: &Radio, song: &str, password: &Password) -> String {
    match r.protocol {
        Protocol::Icecast => format!(
            "/admin/metadata?mount={}&mode=updinfo&charset=UTF-8&song={}",
            url_encode(&r.mount),
            url_encode(song)
        ),
        Protocol::Shoutcast => format!(
            "/admin.cgi?pass={}&mode=updinfo&song={}",
            url_encode(password.expose()),
            url_encode(song)
        ),
    }
}

/// The path listeners are read from.
pub fn listeners_path(r: &Radio) -> &'static str {
    match r.protocol {
        Protocol::Icecast => "/status-json.xsl",
        Protocol::Shoutcast => "/7.html",
    }
}

/// The port the source connects to: Icecast's own, SHOUTcast v1's listener port + 1.
pub fn source_port(r: &Radio) -> u16 {
    match r.protocol {
        Protocol::Icecast => r.port,
        Protocol::Shoutcast => r.port.saturating_add(1),
    }
}

/// The listeners on `mount` in Icecast's `status-json.xsl`. `icestats.source` is an object
/// for one mount and an array for more; a source is matched on its `listenurl`'s path.
pub fn parse_status_json(body: &str, mount: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(body).ok()?;
    let sources = &v["icestats"]["source"];
    let list: Vec<&Value> = match sources {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![sources],
        _ => return None,
    };
    list.into_iter()
        .find(|s| {
            s["listenurl"].as_str().is_some_and(|u| {
                let path = u
                    .split_once("://")
                    .map_or(u, |(_, rest)| rest)
                    .split_once('/')
                    .map_or("", |(_, p)| p);
                path.trim_start_matches('/') == mount.trim_start_matches('/')
            })
        })
        .and_then(|s| s["listeners"].as_u64())
}

/// The listeners in SHOUTcast v1's `/7.html`: `<body>CURRENTLISTENERS,STREAMSTATUS,PEAK,MAX,
/// UNIQUE,BITRATE,SONGTITLE</body>`. The first field is the listeners connected now.
pub fn parse_7html(body: &str) -> Option<u64> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<body>").map_or(0, |i| i + "<body>".len());
    let rest = &body[start..];
    let end = rest
        .to_ascii_lowercase()
        .find("</body>")
        .unwrap_or(rest.len());
    rest[..end].split(',').next()?.trim().parse().ok()
}

/// Read up to the blank line after an HTTP head. Returns the head and whatever came after it.
fn read_head(io: &mut impl Read) -> Result<(String, Vec<u8>), String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(i + 4);
            return Ok((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > MAX_HEAD {
            return Err("the server's answer is too long".into());
        }
        let n = io.read(&mut chunk).map_err(|e| read_error(&e))?;
        if n == 0 {
            return Err(if buf.is_empty() {
                "the server closed the connection without answering".into()
            } else {
                format!(
                    "the server answered `{}` and closed the connection",
                    first_line(&String::from_utf8_lossy(&buf))
                )
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn read_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            "the server didn't answer in time".into()
        }
        _ => format!("reading from the server: {e}"),
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

fn status_code(head: &str) -> Option<u16> {
    first_line(head).split_whitespace().nth(1)?.parse().ok()
}

/// Why a connection ended. A refused password is `fatal`: trying it again can't fix it, and
/// with `retry_limit = 0` it would knock on the server with a bad password until stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub error: String,
    pub fatal: bool,
}

impl Failure {
    fn fatal(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            fatal: true,
        }
    }
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self {
            error,
            fatal: false,
        }
    }
}

const REFUSED_401: &str = "the server refused the source user or password (401)";

/// What Icecast's answer to the `PUT` means: `Ok` to start sending.
pub fn icecast_answer(head: &str) -> Result<(), String> {
    match status_code(head) {
        Some(100 | 200..=299) => Ok(()),
        Some(401) => Err(REFUSED_401.into()),
        Some(403) => Err(
            "the server refused the mount (403): it may be in use, or not allowed for this user"
                .into(),
        ),
        Some(404) => Err("the server has no such mount (404)".into()),
        Some(405) => {
            Err("the server doesn't take PUT (405): it may be older than Icecast 2.4".into())
        }
        _ => Err(format!("the server answered `{}`", first_line(head))),
    }
}

/// Open the stream: connect and say hello. Errors never hold the password.
fn handshake(
    r: &Radio,
    password: &Password,
    t: &Timing,
    slot: &Mutex<Option<TcpStream>>,
) -> Result<Transport, Failure> {
    let port = source_port(r);
    let mut io = connect(&r.host, port, r.tls, t, Some(slot))?;
    match r.protocol {
        Protocol::Icecast => {
            io.write_all(icecast_request(r, password).as_bytes())
                .and_then(|()| io.flush())
                .map_err(|e| format!("sending to the server: {e}"))?;
            let (head, _) = read_head(&mut io)?;
            icecast_answer(&head).map_err(|e| {
                if e == REFUSED_401 {
                    Failure::fatal(e)
                } else {
                    Failure::from(e)
                }
            })?;
        }
        Protocol::Shoutcast => {
            io.write_all(format!("{}\r\n", password.expose()).as_bytes())
                .and_then(|()| io.flush())
                .map_err(|e| format!("sending to the server: {e}"))?;
            let line = read_line(&mut io)?;
            if !line.trim().starts_with("OK") {
                return Err(if line.to_ascii_lowercase().contains("invalid password") {
                    Failure::fatal("the server refused the password")
                } else {
                    Failure::from(format!("the server answered `{}`", line.trim()))
                });
            }
            io.write_all(shoutcast_headers(r).as_bytes())
                .and_then(|()| io.flush())
                .map_err(|e| format!("sending to the server: {e}"))?;
        }
    }
    Ok(io)
}

fn read_line(io: &mut impl Read) -> Result<String, String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < MAX_HEAD {
        match io.read(&mut b).map_err(|e| read_error(&e))? {
            0 if line.is_empty() => {
                return Err("the server closed the connection without answering".into());
            }
            0 => break,
            _ if b[0] == b'\n' => break,
            _ => line.push(b[0]),
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// A one-shot `GET` on the listener port, over TLS when the radio uses it. Returns the status
/// code and the body.
fn http_get(
    r: &Radio,
    path: &str,
    auth: Option<&Password>,
    t: &Timing,
) -> Result<(u16, String), String> {
    let mut io = connect(&r.host, r.port, r.tls, t, None)?;
    let agent = match r.protocol {
        Protocol::Icecast => USER_AGENT,
        Protocol::Shoutcast => SHOUTCAST_AGENT,
    };
    let mut req = format!(
        "GET {path} HTTP/1.0\r\nHost: {}\r\nUser-Agent: {agent}\r\nConnection: close\r\n",
        host_header(&r.host, r.port)
    );
    if let Some(p) = auth {
        req.push_str(&format!(
            "Authorization: Basic {}\r\n",
            basic_auth(r.username(), p)
        ));
    }
    req.push_str("\r\n");
    io.write_all(req.as_bytes())
        .and_then(|()| io.flush())
        .map_err(|e| format!("sending to the server: {e}"))?;
    let (head, mut body) = read_head(&mut io)?;
    let mut chunk = [0u8; 4096];
    while body.len() < MAX_BODY {
        match io.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            // A TLS server that closes without close_notify: the body is what came.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(read_error(&e)),
        }
    }
    let code =
        status_code(&head).ok_or_else(|| format!("the server answered `{}`", first_line(&head)))?;
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

/// Set Now Playing on the server.
pub fn push_metadata(r: &Radio, song: &str, password: &Password, t: &Timing) -> Result<(), String> {
    let path = metadata_path(r, song, password);
    let auth = (r.protocol == Protocol::Icecast).then_some(password);
    let (code, body) = http_get(r, &path, auth, t)?;
    if !(200..300).contains(&code) {
        return Err(match code {
            401 | 403 => format!("the server refused the metadata update ({code})"),
            _ => format!("the server answered {code} to the metadata update"),
        });
    }
    // Icecast says `<return>0</return>` with a message when it didn't take it.
    if r.protocol == Protocol::Icecast && body.contains("<return>0</return>") {
        let why = body
            .split_once("<message>")
            .and_then(|(_, m)| m.split_once("</message>"))
            .map_or("no reason given", |(m, _)| m.trim());
        return Err(format!("the server didn't take the metadata: {why}"));
    }
    Ok(())
}

/// Read the listener count now.
pub fn fetch_listeners(r: &Radio, t: &Timing) -> Result<u64, String> {
    let (code, body) = http_get(r, listeners_path(r), None, t)?;
    if code != 200 {
        return Err(format!(
            "the server answered {code} for {}",
            listeners_path(r)
        ));
    }
    match r.protocol {
        Protocol::Icecast => parse_status_json(&body, &r.mount)
            .ok_or_else(|| format!("{} doesn't list {}", listeners_path(r), r.mount)),
        Protocol::Shoutcast => parse_7html(&body).ok_or_else(|| "/7.html didn't say".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// The state machine

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Disconnected,
    Connecting,
    Live,
    Reconnecting,
    Error,
}

/// What to do after a failed try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Retry(Duration),
    GiveUp,
}

/// The connection's states, with the retry count. No clocks or sockets: the worker drives it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Machine {
    pub state: State,
    pub error: Option<String>,
    /// Failed tries in a row since the last time it was live.
    pub failures: u32,
    delay: Duration,
    limit: u32,
}

impl Machine {
    pub fn new(delay: Duration, limit: u32) -> Self {
        Self {
            delay,
            limit,
            ..Self::default()
        }
    }

    /// Start (or try again after a delay): Connecting.
    pub fn connecting(&mut self) {
        if self.state != State::Reconnecting {
            self.failures = 0;
            self.error = None;
        }
        self.state = State::Connecting;
    }

    /// The server took the stream.
    pub fn live(&mut self) {
        self.state = State::Live;
        self.failures = 0;
        self.error = None;
    }

    /// A try failed or a live stream dropped: try again after the delay, or give up past the
    /// retry limit (0: none).
    pub fn failed(&mut self, error: String) -> Next {
        self.failures += 1;
        self.error = Some(error);
        if self.limit > 0 && self.failures > self.limit {
            self.state = State::Error;
            Next::GiveUp
        } else {
            self.state = State::Reconnecting;
            Next::Retry(self.delay)
        }
    }

    /// Something no retry fixes (no password): Error now.
    pub fn fatal(&mut self, error: String) {
        self.error = Some(error);
        self.state = State::Error;
    }

    /// Stopped on purpose.
    pub fn stopped(&mut self) {
        self.state = State::Disconnected;
        self.error = None;
        self.failures = 0;
    }
}

// ---------------------------------------------------------------------------------------------
// Running one output

/// Where the encoded audio comes from: the media layer's encode of Program in the engine, a
/// fake in tests.
pub trait Feed: Send + Sync {
    /// Start a fresh encode for `r` (each connection gets one, so Ogg's headers come first),
    /// with Now Playing's `title` in an Ogg stream's first comment header.
    fn open(&self, r: &Radio, title: Option<&str>) -> Result<Box<dyn FeedStream>, String>;
}

pub trait FeedStream: Send {
    /// The next chunk, or `Ok(None)` when none came within `timeout`.
    fn next(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String>;

    /// Now Playing changed: an Ogg encode starts a new chain carrying `title`.
    fn set_title(&mut self, _title: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Whether Now Playing goes to the server's admin endpoint. Not for Opus on Icecast: the
/// title goes inside the stream, and the admin call there is answered and ignored.
pub fn titles_to_server(r: &Radio) -> bool {
    r.protocol == Protocol::Shoutcast || r.codec != castwright_core::radio::RadioCodec::Opus
}

/// Reads a radio's password: the keyring in the engine, a fixed one in tests.
pub type PasswordSource = Arc<dyn Fn(&Radio) -> Result<Password, String> + Send + Sync>;

/// Told the output's status each time it changes.
pub type Notify = Arc<dyn Fn(Value) + Send + Sync>;

/// Who started it, so off air stops only what Go Live started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StartedBy {
    Api,
    Live,
}

#[derive(Debug, Default)]
struct Status {
    machine: Machine,
    listeners: Option<u64>,
    bytes_sent: u64,
    live_since: Option<Instant>,
    now_playing: Option<String>,
    /// Counts Now Playing changes, so the sender knows when to start a new Ogg chain.
    title_seq: u64,
    started_by: Option<StartedBy>,
}

struct Shared {
    radio: Mutex<Radio>,
    status: Mutex<Status>,
    notify: Mutex<Option<Notify>>,
    passwords: PasswordSource,
    timing: Timing,
    /// The running session's password, for metadata pushes while live.
    password: Mutex<Option<Password>>,
    /// The CDJs' track now, as `Artist - Title`: shared by every output of a [`Radios`].
    cdj: Arc<Mutex<Option<String>>>,
}

impl Shared {
    fn json(&self) -> Value {
        let r = self.radio.lock().unwrap().clone();
        let s = self.status.lock().unwrap();
        json!({
            "id": r.id.as_str(),
            "name": r.name,
            "protocol": r.protocol,
            "host": r.host,
            "port": r.port,
            "mount": r.mount,
            "server": match r.protocol {
                Protocol::Icecast => format!("{}{}", host_header(&r.host, r.port), r.mount),
                Protocol::Shoutcast => host_header(&r.host, r.port),
            },
            "tls": r.tls,
            "codec": r.codec,
            "bitrate_kbps": r.bitrate_kbps,
            "with_go_live": r.with_go_live,
            "state": s.machine.state,
            "error": s.machine.error,
            "retries": s.machine.failures,
            "listeners": s.listeners,
            "bytes_sent": s.bytes_sent,
            "uptime_s": s.live_since.map(|t| t.elapsed().as_secs()),
            "now_playing": s.now_playing,
            "now_playing_from": r.now_playing,
            "started_by": s.started_by,
        })
    }

    /// What to send as Now Playing once connected (a server forgets it with the source): the
    /// CDJs' track when this radio follows them and one is playing, else the last one set.
    /// `true` with it when it's the CDJs'.
    fn song_on_connect(&self, radio: &Radio) -> Option<(String, bool)> {
        if radio.now_playing == NowPlayingFrom::Cdj
            && let Some(line) = self.cdj.lock().unwrap().clone()
        {
            return Some((line, true));
        }
        let song = self.status.lock().unwrap().now_playing.clone();
        song.map(|s| (s, false))
    }

    fn changed(&self) {
        let n = self.notify.lock().unwrap().clone();
        if let Some(n) = n {
            n(self.json());
        }
    }

    fn update(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
        self.changed();
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<TcpStream>>>,
    handle: JoinHandle<()>,
}

/// One radio output: started and stopped on its own, reconnecting on its own thread.
pub struct RadioOutput {
    shared: Arc<Shared>,
    feed: Arc<dyn Feed>,
    worker: Option<Worker>,
}

impl RadioOutput {
    pub fn new(
        radio: Radio,
        feed: Arc<dyn Feed>,
        passwords: PasswordSource,
        timing: Timing,
    ) -> Self {
        Self::following(radio, feed, passwords, timing, Arc::default())
    }

    /// As [`Self::new`], reading the CDJs' track from `cdj`.
    fn following(
        radio: Radio,
        feed: Arc<dyn Feed>,
        passwords: PasswordSource,
        timing: Timing,
        cdj: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                radio: Mutex::new(radio),
                status: Mutex::default(),
                notify: Mutex::default(),
                passwords,
                timing,
                password: Mutex::default(),
                cdj,
            }),
            feed,
            worker: None,
        }
    }

    pub fn on_change(&self, n: Notify) {
        *self.shared.notify.lock().unwrap() = Some(n);
    }

    /// Use `radio`'s settings from the next start.
    pub fn set_config(&self, radio: Radio) {
        *self.shared.radio.lock().unwrap() = radio;
    }

    pub fn config(&self) -> Radio {
        self.shared.radio.lock().unwrap().clone()
    }

    pub fn running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| !w.handle.is_finished())
    }

    pub fn started_by(&self) -> Option<StartedBy> {
        self.shared.status.lock().unwrap().started_by
    }

    pub fn state(&self) -> State {
        self.shared.status.lock().unwrap().machine.state
    }

    pub fn status(&self) -> Value {
        self.shared.json()
    }

    /// Start, unless it's running. Returns at once: connecting happens on its own thread.
    pub fn start(&mut self, by: StartedBy) {
        if self.running() {
            return;
        }
        if let Some(w) = self.worker.take() {
            let _ = w.handle.join();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let socket = Arc::new(Mutex::new(None));
        let (shared, feed) = (self.shared.clone(), self.feed.clone());
        {
            let mut s = shared.status.lock().unwrap();
            let delay = shared.timing.reconnect.unwrap_or_else(|| {
                Duration::from_secs(shared.radio.lock().unwrap().reconnect_delay_s.into())
            });
            let limit = shared.radio.lock().unwrap().retry_limit;
            s.machine = Machine::new(delay, limit);
            s.started_by = Some(by);
            s.bytes_sent = 0;
            s.listeners = None;
            s.live_since = None;
        }
        let (st, so) = (stop.clone(), socket.clone());
        let id = shared.radio.lock().unwrap().id.to_string();
        let handle = std::thread::Builder::new()
            .name(format!("radio-{id}"))
            .spawn(move || run(&shared, feed.as_ref(), &st, &so))
            .expect("spawn a radio thread");
        self.worker = Some(Worker {
            stop,
            socket,
            handle,
        });
    }

    /// Stop and wait for its thread: the socket is shut, so that's quick.
    pub fn stop(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop.store(true, Ordering::SeqCst);
            if let Some(s) = w.socket.lock().unwrap().take() {
                let _ = s.shutdown(Shutdown::Both);
            }
            let _ = w.handle.join();
        }
        self.shared.password.lock().unwrap().take();
        self.shared.update(|s| {
            s.machine.stopped();
            s.started_by = None;
            s.live_since = None;
            s.listeners = None;
        });
    }
}

impl Drop for RadioOutput {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.stop();
        }
    }
}

/// Sleep for `d`, waking early for a stop. `false` when stopped.
fn nap(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(50)));
    }
    !stop.load(Ordering::SeqCst)
}

/// The worker: connect, send, and on a drop wait and connect again, until stopped or out of
/// retries.
fn run(
    shared: &Arc<Shared>,
    feed: &dyn Feed,
    stop: &AtomicBool,
    socket: &Mutex<Option<TcpStream>>,
) {
    let radio = shared.radio.lock().unwrap().clone();
    let password = match (shared.passwords)(&radio) {
        Ok(p) => p,
        Err(e) => {
            warn!(radio = %radio.id, "radio can't start: {e}");
            shared.update(|s| s.machine.fatal(e));
            return;
        }
    };
    *shared.password.lock().unwrap() = Some(password.clone());
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        shared.update(|s| s.machine.connecting());
        let result = session(shared, &radio, &password, feed, stop, socket);
        socket.lock().unwrap().take();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let failure = result
            .err()
            .unwrap_or_else(|| Failure::from("the stream ended".to_string()));
        let e = failure.error;
        if failure.fatal {
            shared.password.lock().unwrap().take();
            warn!(radio = %radio.id, "radio stopped: {e}");
            shared.update(|s| {
                s.machine.fatal(e);
                s.live_since = None;
                s.listeners = None;
            });
            return;
        }
        let mut next = Next::GiveUp;
        shared.update(|s| {
            next = s.machine.failed(e.clone());
            s.live_since = None;
            s.listeners = None;
        });
        match next {
            Next::Retry(d) => {
                warn!(radio = %radio.id, "radio dropped: {e}; trying again in {}s", d.as_secs());
                if !nap(d, stop) {
                    return;
                }
            }
            Next::GiveUp => {
                shared.password.lock().unwrap().take();
                warn!(radio = %radio.id, "radio gave up after {} tries: {e}", radio.retry_limit);
                return;
            }
        }
    }
}

/// One connection, from hello to drop. `Ok` only when stopped.
fn session(
    shared: &Arc<Shared>,
    radio: &Radio,
    password: &Password,
    feed: &dyn Feed,
    stop: &AtomicBool,
    socket: &Mutex<Option<TcpStream>>,
) -> Result<(), Failure> {
    let t = shared.timing;
    let mut io = handshake(radio, password, &t, socket)?;
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    // The CDJs' track for an output that follows them, else the last one set. An Ogg stream's
    // first chain carries it; the server is told it too, unless it's Opus on Icecast.
    let seq = shared.status.lock().unwrap().title_seq;
    let song = shared.song_on_connect(radio);
    let mut encode = feed.open(radio, song.as_ref().map(|(s, _)| s.as_str()))?;
    info!(radio = %radio.id, host = %radio.host, tls = radio.tls, "radio live");
    shared.update(|s| {
        s.machine.live();
        s.live_since = Some(Instant::now());
    });
    // Listeners, and Now Playing again (a server forgets it with the source), off to the side.
    let done = Arc::new(AtomicBool::new(false));
    let (tx, listeners) = std::sync::mpsc::channel::<Option<u64>>();
    let poller = {
        let done = done.clone();
        let radio = radio.clone();
        let password = password.clone();
        let to_server = titles_to_server(&radio);
        let song = song.clone();
        let shared = shared.clone();
        std::thread::Builder::new()
            .name(format!("radio-{}-poll", radio.id))
            .spawn(move || {
                if let Some((song, cdj)) = song {
                    let sent = if to_server {
                        push_metadata(&radio, &song, &password, &t)
                    } else {
                        Ok(())
                    };
                    match sent {
                        Ok(()) if cdj => shared.update(|s| s.now_playing = Some(song)),
                        Ok(()) => {}
                        Err(e) => {
                            warn!(radio = %radio.id, "now playing wasn't set after connecting: {e}");
                        }
                    }
                }
                while !done.load(Ordering::SeqCst) {
                    let n = fetch_listeners(&radio, &t).ok();
                    if tx.send(n).is_err() || !nap(t.poll, &done) {
                        break;
                    }
                }
            })
            .ok()
    };
    // MP3 carries no title in the stream: only Ogg follows Now Playing's changes.
    let seq = castwright_media::radio::titles_in_stream(radio.codec).then_some(seq);
    let result = pump(shared, &mut io, encode.as_mut(), stop, &listeners, seq);
    // Not joined: it may be waiting on the server, and a stop shouldn't. It ends on its own.
    done.store(true, Ordering::SeqCst);
    drop(poller);
    drop(encode);
    result.map_err(Failure::from)
}

/// Send the encode's chunks until a stop or a drop.
fn pump(
    shared: &Shared,
    io: &mut Transport,
    encode: &mut dyn FeedStream,
    stop: &AtomicBool,
    listeners: &std::sync::mpsc::Receiver<Option<u64>>,
    mut title_seq: Option<u64>,
) -> Result<(), String> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(applied) = title_seq.as_mut() {
            let title = {
                let s = shared.status.lock().unwrap();
                (s.title_seq != *applied).then(|| (s.title_seq, s.now_playing.clone()))
            };
            if let Some((seq, song)) = title {
                *applied = seq;
                if let Some(song) = song {
                    encode.set_title(&song)?;
                }
            }
        }
        while let Ok(n) = listeners.try_recv() {
            let mut status = shared.status.lock().unwrap();
            if status.listeners != n {
                status.listeners = n;
                drop(status);
                shared.changed();
            }
        }
        let Some(chunk) = encode.next(shared.timing.feed)? else {
            continue;
        };
        if let Err(e) = io.write_all(&chunk).and_then(|()| io.flush()) {
            return Err(match e.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    "the server stopped taking the stream".into()
                }
                _ => format!("the server dropped the stream: {e}"),
            });
        }
        shared.status.lock().unwrap().bytes_sent += chunk.len() as u64;
    }
}

// ---------------------------------------------------------------------------------------------
// Every output

/// A Now Playing push from the CDJs: the output and the song.
type AutoPush = (Arc<Shared>, String);

/// The config's `[[radio]]` outputs: started, stopped and followed by id.
pub struct Radios {
    config: Arc<dyn Fn() -> Vec<Radio> + Send + Sync>,
    feed: Arc<dyn Feed>,
    passwords: PasswordSource,
    timing: Timing,
    outputs: Mutex<BTreeMap<String, RadioOutput>>,
    notify: Mutex<Option<Notify>>,
    /// Go Live's ons and offs, in order, for the thread that follows them.
    follower: Mutex<Option<std::sync::mpsc::Sender<bool>>>,
    /// The CDJs' track now, as `Artist - Title`; every output reads it.
    cdj: Arc<Mutex<Option<String>>>,
    /// Now Playing pushes from the CDJs, for the thread that sends them.
    pusher: Mutex<Option<std::sync::mpsc::Sender<AutoPush>>>,
}

impl Radios {
    /// `config` reads the running config's radios each time one starts, so edits apply at the
    /// next start.
    pub fn new(
        config: Arc<dyn Fn() -> Vec<Radio> + Send + Sync>,
        feed: Arc<dyn Feed>,
        passwords: PasswordSource,
        timing: Timing,
    ) -> Self {
        Self {
            config,
            feed,
            passwords,
            timing,
            outputs: Mutex::default(),
            notify: Mutex::default(),
            follower: Mutex::default(),
            cdj: Arc::default(),
            pusher: Mutex::default(),
        }
    }

    /// The engine's: passwords from the keyring, the default timing.
    pub fn with_keyring(
        config: Arc<dyn Fn() -> Vec<Radio> + Send + Sync>,
        feed: Arc<dyn Feed>,
    ) -> Self {
        Self::new(config, feed, Arc::new(resolve_password), Timing::default())
    }

    /// Hear every output's status when it changes (the API's `radio` event).
    pub fn on_change(&self, n: Notify) {
        for o in self.outputs.lock().unwrap().values() {
            o.on_change(n.clone());
        }
        *self.notify.lock().unwrap() = Some(n);
    }

    fn configured(&self, id: &str) -> Option<Radio> {
        (self.config)().into_iter().find(|r| r.id.as_str() == id)
    }

    /// Run `f` on `id`'s output, made from the config if it's new.
    fn with<T>(&self, id: &str, f: impl FnOnce(&mut RadioOutput) -> T) -> Result<T, String> {
        let radio = self.configured(id);
        let mut outputs = self.outputs.lock().unwrap();
        if !outputs.contains_key(id) {
            let radio = radio
                .clone()
                .ok_or_else(|| format!("no radio output `{id}`"))?;
            let o = RadioOutput::following(
                radio,
                self.feed.clone(),
                self.passwords.clone(),
                self.timing,
                self.cdj.clone(),
            );
            if let Some(n) = self.notify.lock().unwrap().clone() {
                o.on_change(n);
            }
            outputs.insert(id.to_string(), o);
        }
        let o = outputs.get_mut(id).expect("just made");
        // Not running: take the config's settings as they are now.
        if let Some(r) = radio
            && !o.running()
        {
            o.set_config(r);
        }
        Ok(f(o))
    }

    pub fn ids(&self) -> Vec<String> {
        (self.config)()
            .into_iter()
            .map(|r| r.id.to_string())
            .collect()
    }

    pub fn list(&self) -> Vec<Value> {
        self.ids()
            .iter()
            .filter_map(|id| self.status(id).ok())
            .collect()
    }

    pub fn status(&self, id: &str) -> Result<Value, String> {
        self.with(id, |o| o.status())
    }

    pub fn start(&self, id: &str) -> Result<Value, String> {
        self.with(id, |o| {
            o.start(StartedBy::Api);
            o.status()
        })
    }

    pub fn stop(&self, id: &str) -> Result<Value, String> {
        self.with(id, |o| {
            o.stop();
            o.status()
        })
    }

    pub fn state(&self, id: &str) -> Result<State, String> {
        self.with(id, |o| o.state())
    }

    /// Set Now Playing: through the server's admin endpoint (blocking on it) unless it's an
    /// Opus stream on Icecast, and inside an Ogg stream as a new chain, which the sender
    /// starts on its own thread. Not running, an Ogg stream's first chain carries it.
    pub fn push_metadata(&self, id: &str, song: &str) -> Result<Value, String> {
        // Not under the lock: the server may take a while.
        let (radio, password, live) = self.with(id, |o| {
            (
                o.config(),
                o.shared.password.lock().unwrap().clone(),
                o.state() == State::Live,
            )
        })?;
        // Only a live mount takes a title: Icecast answers 404 for one nobody is sending to.
        // Otherwise it's kept, and the session sends it once it connects.
        if live && titles_to_server(&radio) {
            let password = match password {
                Some(p) => p,
                None => (self.passwords)(&radio)?,
            };
            push_metadata(&radio, song, &password, &self.timing)?;
        }
        self.with(id, |o| {
            o.shared.update(|s| {
                s.now_playing = Some(song.to_string());
                s.title_seq += 1;
            });
            o.status()
        })
    }

    /// Blocks on the server.
    pub fn listeners(&self, id: &str) -> Result<Value, String> {
        let radio = self.with(id, |o| o.config())?;
        let n = fetch_listeners(&radio, &self.timing)?;
        self.with(id, |o| {
            o.shared.update(|s| s.listeners = Some(n));
            json!({ "id": id, "listeners": n })
        })
    }

    /// Go Live went on or off: start the `with_go_live` outputs, or stop the ones it started.
    /// Never fails and never waits on a server.
    pub fn follow_live(&self, live: bool) {
        for r in (self.config)().into_iter().filter(|r| r.with_go_live) {
            let id = r.id.to_string();
            let _ = self.with(&id, |o| {
                if live && !o.running() {
                    o.start(StartedBy::Live);
                } else if !live && o.started_by() == Some(StartedBy::Live) {
                    o.stop();
                }
            });
        }
    }

    /// [`Self::follow_live`] on a thread of its own, in the order called: going live or off air
    /// never waits on a radio, even one stuck mid-connect.
    pub fn follow_live_later(self: &Arc<Self>, live: bool) {
        let mut f = self.follower.lock().unwrap();
        if f.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            let me = Arc::downgrade(self);
            let spawned = std::thread::Builder::new()
                .name("radio-follow-live".into())
                .spawn(move || {
                    for live in rx {
                        let Some(radios) = me.upgrade() else { return };
                        radios.follow_live(live);
                    }
                });
            if spawned.is_err() {
                warn!("radio outputs can't follow Go Live: no thread");
                return;
            }
            *f = Some(tx);
        }
        if let Some(tx) = f.as_ref() {
            let _ = tx.send(live);
        }
    }

    /// The CDJs' track changed: `Artist - Title`, or `None` when nothing (or nothing known) is
    /// playing. Every live output with `now_playing = "cdj"` that doesn't already show it gets
    /// it, sent on the pusher thread: this never waits on a server. Outputs that connect later
    /// send it once they're live.
    pub fn dj_track(&self, line: Option<String>) {
        *self.cdj.lock().unwrap() = line.clone();
        let Some(line) = line else { return };
        let due: Vec<Arc<Shared>> = self
            .outputs
            .lock()
            .unwrap()
            .values()
            .filter(|o| auto_push_due(&o.shared, &line))
            .map(|o| o.shared.clone())
            .collect();
        if due.is_empty() {
            return;
        }
        let mut p = self.pusher.lock().unwrap();
        if p.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<AutoPush>();
            let spawned = std::thread::Builder::new()
                .name("radio-now-playing".into())
                .spawn(move || {
                    for (shared, line) in rx {
                        auto_push(&shared, &line);
                    }
                });
            if spawned.is_err() {
                warn!("radio Now Playing can't follow the CDJs: no thread");
                return;
            }
            *p = Some(tx);
        }
        if let Some(tx) = p.as_ref() {
            for shared in due {
                let _ = tx.send((shared, line.clone()));
            }
        }
    }

    /// Whether an output that follows the CDJs is connecting, live or reconnecting: the DJ
    /// listener runs for it, with or without a stream (#857).
    pub fn follows_cdj(&self) -> bool {
        self.outputs.lock().unwrap().values().any(|o| {
            let cdj = o.shared.radio.lock().unwrap().now_playing == NowPlayingFrom::Cdj;
            let state = o.shared.status.lock().unwrap().machine.state;
            cdj && matches!(state, State::Connecting | State::Live | State::Reconnecting)
        })
    }

    /// Stop every output.
    pub fn stop_all(&self) {
        for o in self.outputs.lock().unwrap().values_mut() {
            o.stop();
        }
    }
}

/// Whether an output should be sent the CDJs' `line`: it follows them, it's live, and the
/// server doesn't have that song already.
fn auto_push_due(shared: &Shared, line: &str) -> bool {
    if shared.radio.lock().unwrap().now_playing != NowPlayingFrom::Cdj {
        return false;
    }
    let s = shared.status.lock().unwrap();
    s.machine.state == State::Live && s.now_playing.as_deref() != Some(line)
}

/// One Now Playing push from the CDJs, on the pusher thread. Skipped when a newer track came
/// meanwhile, or the output stopped or already shows it.
fn auto_push(shared: &Shared, line: &str) {
    if shared.cdj.lock().unwrap().as_deref() != Some(line) || !auto_push_due(shared, line) {
        return;
    }
    let radio = shared.radio.lock().unwrap().clone();
    // Through the server's admin endpoint unless it's Opus on Icecast, which ignores it; an
    // Ogg stream also carries it as a new chain (the title sequence moving starts one).
    if titles_to_server(&radio) {
        let Some(password) = shared.password.lock().unwrap().clone() else {
            return;
        };
        if let Err(e) = push_metadata(&radio, line, &password, &shared.timing) {
            warn!(radio = %radio.id, "now playing from the CDJs wasn't set: {e}");
            return;
        }
    }
    info!(radio = %radio.id, song = %line, "radio now playing, from the CDJs");
    shared.update(|s| {
        s.now_playing = Some(line.to_string());
        s.title_seq += 1;
    });
}

impl castwright_api::radio::Radio for Radios {
    fn list(&self) -> Vec<Value> {
        Radios::list(self)
    }
    fn status(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.known(id)?;
        Radios::status(self, id).map_err(castwright_api::radio::RadioError::Failed)
    }
    fn start(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.known(id)?;
        Radios::start(self, id).map_err(castwright_api::radio::RadioError::Failed)
    }
    fn stop(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.known(id)?;
        Radios::stop(self, id).map_err(castwright_api::radio::RadioError::Failed)
    }
    fn push_metadata(
        &self,
        id: &str,
        song: &str,
    ) -> Result<Value, castwright_api::radio::RadioError> {
        self.known(id)?;
        Radios::push_metadata(self, id, song).map_err(castwright_api::radio::RadioError::Failed)
    }
    fn listeners(&self, id: &str) -> Result<Value, castwright_api::radio::RadioError> {
        self.known(id)?;
        Radios::listeners(self, id).map_err(castwright_api::radio::RadioError::Failed)
    }
    fn watch(&self, notify: castwright_api::radio::Notify) {
        self.on_change(notify);
    }
    fn dj_track(&self, line: Option<&str>) {
        Radios::dj_track(self, line.map(str::to_string));
    }
    fn follows_cdj(&self) -> bool {
        Radios::follows_cdj(self)
    }
}

impl Radios {
    fn known(&self, id: &str) -> Result<(), castwright_api::radio::RadioError> {
        match self.configured(id) {
            Some(_) => Ok(()),
            None => Err(castwright_api::radio::RadioError::NotFound(format!(
                "no radio output `{id}`"
            ))),
        }
    }
}

/// Program's encode from the media layer: the engine's [`Feed`].
#[cfg(media)]
pub struct ProgramFeed;

#[cfg(media)]
impl Feed for ProgramFeed {
    fn open(&self, r: &Radio, title: Option<&str>) -> Result<Box<dyn FeedStream>, String> {
        // `audio` is Program for now; a bus (#486) would pick another tap here.
        let castwright_core::radio::RadioAudio::Program = r.audio;
        let spec = castwright_media::radio::RadioSpec::of(r);
        Ok(Box::new(castwright_media::radio::RadioEncoder::start(
            &spec, title,
        )?))
    }
}

#[cfg(media)]
impl FeedStream for castwright_media::radio::RadioEncoder {
    fn next(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        castwright_media::radio::RadioEncoder::next(self, timeout)
    }

    fn set_title(&mut self, title: &str) -> Result<(), String> {
        castwright_media::radio::RadioEncoder::set_title(self, title)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, Sender, channel};

    use super::*;

    fn radio(extra: &str) -> Radio {
        let port = if extra.contains("port =") {
            ""
        } else {
            "port = 8000\n"
        };
        toml::from_str(&format!(
            "id = \"night\"\nname = \"Night\"\nhost = \"127.0.0.1\"\n{port}mount = \"/live\"\n{extra}"
        ))
        .unwrap()
    }

    fn pw() -> Password {
        Password::new("hackme")
    }

    #[test]
    fn a_password_never_shows_in_debug() {
        assert_eq!(format!("{:?}", pw()), "Password(…)");
    }

    #[test]
    fn the_icecast_put_carries_auth_type_and_ice_headers() {
        let r = radio(
            "genre = \"Bass\"\ndescription = \"Late\"\nurl = \"https://example.net\"\npublic = true\nusername = \"dj\"",
        );
        let req = icecast_request(&r, &pw());
        let lines: Vec<&str> = req.split("\r\n").collect();
        assert_eq!(lines[0], "PUT /live HTTP/1.1");
        assert!(lines.contains(&"Host: 127.0.0.1:8000"));
        // base64("dj:hackme")
        assert!(
            lines.contains(&"Authorization: Basic ZGo6aGFja21l"),
            "{req}"
        );
        assert!(lines.contains(&"Content-Type: audio/mpeg"));
        assert!(lines.contains(&"Ice-Public: 1"));
        assert!(lines.contains(&"Ice-Name: Night"));
        assert!(lines.contains(&"Ice-Description: Late"));
        assert!(lines.contains(&"Ice-Genre: Bass"));
        assert!(lines.contains(&"Ice-Url: https://example.net"));
        assert!(
            lines.contains(&"Ice-Audio-Info: ice-samplerate=44100;ice-bitrate=128;ice-channels=2")
        );
        assert!(lines.contains(&"Expect: 100-continue"));
        assert!(req.ends_with("\r\n\r\n"));
        assert!(
            !req.contains("hackme"),
            "the password only goes out encoded"
        );

        let r = radio("codec = \"opus\"");
        let req = icecast_request(&r, &pw());
        assert!(req.contains("Content-Type: audio/ogg\r\n"));
        assert!(req.contains("Ice-Public: 0\r\n"));
        assert!(
            req.contains("Authorization: Basic c291cmNlOmhhY2ttZQ==\r\n"),
            "source:hackme"
        );
        assert!(!req.contains("Ice-Genre"));
    }

    #[test]
    fn shoutcast_sends_icy_headers_on_the_port_above() {
        let r = radio("protocol = \"shoutcast\"\ngenre = \"Bass\"\nbitrate_kbps = 192");
        assert_eq!(source_port(&r), 8001);
        assert_eq!(
            shoutcast_headers(&r),
            "icy-name:Night\r\nicy-genre:Bass\r\nicy-pub:0\r\nicy-br:192\r\ncontent-type:audio/mpeg\r\n\r\n"
        );
        assert_eq!(source_port(&radio("")), 8000);
    }

    #[test]
    fn metadata_paths_encode_the_song_and_mount() {
        let r = radio("");
        assert_eq!(
            metadata_path(&r, "Artist – Title & Co/2?", &pw()),
            "/admin/metadata?mount=%2Flive&mode=updinfo&charset=UTF-8&song=Artist%20%E2%80%93%20Title%20%26%20Co%2F2%3F"
        );
        let r = radio("protocol = \"shoutcast\"");
        assert_eq!(
            metadata_path(&r, "a b", &Password::new("p&w")),
            "/admin.cgi?pass=p%26w&mode=updinfo&song=a%20b"
        );
        assert_eq!(url_encode("AZaz09-_.~"), "AZaz09-_.~");
    }

    #[test]
    fn icecast_status_json_is_read_for_the_matching_mount() {
        let one = r#"{"icestats":{"source":{"listenurl":"http://radio:8000/live","listeners":4}}}"#;
        assert_eq!(parse_status_json(one, "/live"), Some(4));
        assert_eq!(parse_status_json(one, "/other"), None);
        let many = r#"{"icestats":{"source":[
            {"listenurl":"https://radio:8443/live.ogg","listeners":1},
            {"listenurl":"https://radio:8443/live","listeners":7}]}}"#;
        assert_eq!(parse_status_json(many, "/live"), Some(7));
        assert_eq!(parse_status_json(r#"{"icestats":{}}"#, "/live"), None);
        assert_eq!(parse_status_json("<html>", "/live"), None);
    }

    #[test]
    fn shoutcast_7html_gives_the_current_listeners() {
        assert_eq!(
            parse_7html(
                "<HTML><meta http-equiv=\"Pragma\" content=\"no-cache\"></head><body>12,1,30,100,9,128,Artist - Title</body></html>"
            ),
            Some(12)
        );
        assert_eq!(
            parse_7html("<html><body>0,0,0,32,0,128,</body></html>"),
            Some(0)
        );
        assert_eq!(parse_7html("<html><body>nope</body></html>"), None);
    }

    #[test]
    fn icecast_answers_mean_go_or_say_why_not() {
        assert!(icecast_answer("HTTP/1.1 100 Continue\r\n\r\n").is_ok());
        assert!(icecast_answer("HTTP/1.0 200 OK\r\n\r\n").is_ok());
        assert!(
            icecast_answer("HTTP/1.1 401 Unauthorized\r\n")
                .unwrap_err()
                .contains("password")
        );
        assert!(
            icecast_answer("HTTP/1.1 403 Forbidden\r\n")
                .unwrap_err()
                .contains("in use")
        );
        assert!(icecast_answer("garbage").unwrap_err().contains("garbage"));
    }

    #[test]
    fn the_machine_retries_to_the_limit_then_errors() {
        let d = Duration::from_secs(5);
        let mut m = Machine::new(d, 2);
        assert_eq!(m.state, State::Disconnected);
        m.connecting();
        assert_eq!(m.state, State::Connecting);
        assert_eq!(m.failed("refused".into()), Next::Retry(d));
        assert_eq!((m.state, m.failures), (State::Reconnecting, 1));
        m.connecting();
        assert_eq!(m.failures, 1, "a retry keeps counting");
        assert_eq!(m.failed("refused".into()), Next::Retry(d));
        m.connecting();
        assert_eq!(m.failed("refused again".into()), Next::GiveUp);
        assert_eq!(m.state, State::Error);
        assert_eq!(m.error.as_deref(), Some("refused again"));
        // Live clears the count: a drop after a good run gets the whole limit again.
        let mut m = Machine::new(d, 1);
        m.connecting();
        m.failed("x".into());
        m.connecting();
        m.live();
        assert_eq!(
            (m.state, m.failures, m.error.clone()),
            (State::Live, 0, None)
        );
        assert_eq!(m.failed("dropped".into()), Next::Retry(d));
        // No limit: it never gives up.
        let mut m = Machine::new(d, 0);
        for _ in 0..1000 {
            m.connecting();
            assert_eq!(m.failed("x".into()), Next::Retry(d));
        }
        m.fatal("no password".into());
        assert_eq!(m.state, State::Error);
        m.stopped();
        assert_eq!((m.state, m.error.clone()), (State::Disconnected, None));
    }

    /// Chunks of a counting byte, every few milliseconds. Notes the title each encode
    /// opened with, and each title change it was told of.
    #[derive(Default)]
    struct FakeFeed {
        opened: Mutex<u32>,
        titles: Arc<Mutex<Vec<String>>>,
    }

    struct FakeStream(u8, Arc<Mutex<Vec<String>>>);

    impl Feed for FakeFeed {
        fn open(&self, _: &Radio, title: Option<&str>) -> Result<Box<dyn FeedStream>, String> {
            *self.opened.lock().unwrap() += 1;
            if let Some(t) = title {
                self.titles.lock().unwrap().push(format!("open {t}"));
            }
            Ok(Box::new(FakeStream(0, self.titles.clone())))
        }
    }

    impl FeedStream for FakeStream {
        fn next(&mut self, _: Duration) -> Result<Option<Vec<u8>>, String> {
            std::thread::sleep(Duration::from_millis(5));
            self.0 = self.0.wrapping_add(1);
            Ok(Some(vec![self.0; 1024]))
        }

        fn set_title(&mut self, title: &str) -> Result<(), String> {
            self.1.lock().unwrap().push(format!("chain {title}"));
            Ok(())
        }
    }

    /// What the fake server saw.
    #[derive(Debug)]
    enum Seen {
        /// A source connection: its head, and how many stream bytes it read before closing.
        Source {
            head: String,
            bytes: usize,
            /// The stream's bytes as sent.
            #[cfg_attr(not(media), allow(dead_code))]
            data: Vec<u8>,
        },
        Get {
            head: String,
        },
    }

    /// A fake Icecast on 127.0.0.1: takes `PUT`s, reads `bytes_per_source` stream bytes from
    /// each and then closes, to force a reconnect; answers metadata and status `GET`s.
    fn fake_icecast(bytes_per_source: usize, listeners: u64) -> (u16, Receiver<Seen>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(conn) = conn else { return };
                let tx: Sender<Seen> = tx.clone();
                std::thread::spawn(move || serve(conn, &tx, bytes_per_source, listeners));
            }
        });
        (port, rx)
    }

    fn serve(mut conn: TcpStream, tx: &Sender<Seen>, limit: usize, listeners: u64) {
        // Long enough for a real encode's first bytes on a busy CI runner.
        conn.set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        if head.starts_with("PUT ") {
            conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            let mut data = reader.buffer().to_vec();
            reader.consume(data.len());
            let mut buf = [0u8; 4096];
            while data.len() < limit {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            }
            let _ = conn.shutdown(Shutdown::Both);
            let bytes = data.len();
            let _ = tx.send(Seen::Source { head, bytes, data });
        } else if head.starts_with("GET /admin/metadata") {
            let ok = head.contains("Authorization: Basic c291cmNlOmhhY2ttZQ==");
            let body = if ok {
                "<?xml version=\"1.0\"?><iceresponse><message>Metadata update successful</message><return>1</return></iceresponse>"
            } else {
                ""
            };
            let status = if ok { "200 OK" } else { "401 Unauthorized" };
            let _ = write!(
                conn,
                "HTTP/1.0 {status}\r\nContent-Type: text/xml\r\n\r\n{body}"
            );
            let _ = tx.send(Seen::Get { head });
        } else if head.starts_with("GET /status-json.xsl") {
            let body = format!(
                r#"{{"icestats":{{"source":{{"listenurl":"http://127.0.0.1/live","listeners":{listeners}}}}}}}"#
            );
            let _ = write!(
                conn,
                "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{body}"
            );
            let _ = tx.send(Seen::Get { head });
        }
    }

    fn fast() -> Timing {
        Timing {
            connect: Duration::from_secs(2),
            io: Duration::from_secs(2),
            poll: Duration::from_millis(100),
            feed: Duration::from_millis(50),
            reconnect: Some(Duration::from_millis(100)),
        }
    }

    fn radios(r: Radio) -> (Arc<Radios>, Arc<FakeFeed>) {
        let feed = Arc::new(FakeFeed::default());
        let config = Arc::new(move || vec![r.clone()]);
        let radios = Radios::new(config, feed.clone(), Arc::new(|_| Ok(pw())), fast());
        (Arc::new(radios), feed)
    }

    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn sources(rx: &Receiver<Seen>, n: usize) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let until = Instant::now() + Duration::from_secs(10);
        while out.len() < n {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left).expect("the source connections") {
                Seen::Source { head, bytes, .. } => out.push((head, bytes)),
                Seen::Get { .. } => {}
            }
        }
        out
    }

    #[test]
    fn it_streams_to_a_fake_icecast_and_reconnects_when_the_server_drops_it() {
        let (port, rx) = fake_icecast(20_000, 3);
        let r = radio(&format!("port = {port}\nretry_limit = 0"));
        let (radios, feed) = radios(r);
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let e = events.clone();
        radios.on_change(Arc::new(move |v| {
            e.lock()
                .unwrap()
                .push(v["state"].as_str().unwrap_or("").to_string());
        }));
        let s = radios.start("night").unwrap();
        assert_eq!(s["started_by"], "api");

        let seen = sources(&rx, 2);
        for (head, bytes) in &seen {
            assert!(head.starts_with("PUT /live HTTP/1.1\r\n"), "{head}");
            assert!(head.contains("Authorization: Basic c291cmNlOmhhY2ttZQ=="));
            assert!(
                head.contains(
                    "Ice-Audio-Info: ice-samplerate=44100;ice-bitrate=128;ice-channels=2"
                )
            );
            assert!(*bytes >= 20_000, "read {bytes} stream bytes");
        }
        wait_for("live again", || {
            radios.state("night").unwrap() == State::Live
        });
        assert!(
            *feed.opened.lock().unwrap() >= 2,
            "a fresh encode per connection"
        );
        let states = events.lock().unwrap().clone();
        for want in ["connecting", "live", "reconnecting"] {
            assert!(states.iter().any(|s| s == want), "{want} in {states:?}");
        }
        wait_for("listeners", || {
            radios.status("night").unwrap()["listeners"] == 3
        });
        let status = radios.status("night").unwrap();
        assert!(status["bytes_sent"].as_u64().unwrap() > 0);

        // Now Playing goes to the admin endpoint with the source's auth.
        let s = radios.push_metadata("night", "Artist – Title").unwrap();
        assert_eq!(s["now_playing"], "Artist – Title");
        let mut saw_metadata = false;
        while let Ok(seen) = rx.recv_timeout(Duration::from_secs(2)) {
            if let Seen::Get { head } = seen
                && head.starts_with("GET /admin/metadata?mount=%2Flive&mode=updinfo&charset=UTF-8&song=Artist%20%E2%80%93%20Title HTTP/1.0\r\n")
            {
                assert!(head.contains("Authorization: Basic c291cmNlOmhhY2ttZQ=="));
                saw_metadata = true;
                break;
            }
        }
        assert!(saw_metadata);
        assert!(
            !feed
                .titles
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.starts_with("chain")),
            "MP3 starts no new chain for a title"
        );
        assert_eq!(radios.listeners("night").unwrap()["listeners"], 3);

        let s = radios.stop("night").unwrap();
        assert_eq!(s["state"], "disconnected");
        assert_eq!(s["started_by"], Value::Null);
        assert!(!radios.status("night").unwrap()["error"].is_string());
    }

    /// A title set while the radio is stopped isn't sent to the server (a real Icecast answers
    /// 404 for a mount nobody is sending to): it's kept, and sent once the radio connects.
    #[test]
    fn a_title_set_before_the_start_waits_for_the_connection() {
        let (port, rx) = fake_icecast(usize::MAX, 0);
        let (radios, _) = radios(radio(&format!("port = {port}\nretry_limit = 0")));
        let s = radios.push_metadata("night", "Before").unwrap();
        assert_eq!(s["now_playing"], "Before");
        assert_eq!(
            songs_within(&rx, Duration::from_millis(300)),
            Vec::<String>::new(),
            "nothing sent while stopped"
        );
        radios.start("night").unwrap();
        wait_for("live", || radios.state("night").unwrap() == State::Live);
        assert_eq!(songs_within(&rx, Duration::from_secs(2)), ["Before"]);
        radios.stop_all();
    }

    /// Now Playing on Ogg goes inside the stream: a title set before the start is in the
    /// first chain, and a change while live starts a new chain on the same connection. Opus
    /// never calls the admin endpoint (Icecast answers it and ignores it for Opus); Vorbis
    /// calls it as well.
    #[test]
    fn ogg_now_playing_goes_inside_the_stream() {
        for (codec, admin) in [("opus", false), ("vorbis", true)] {
            let (port, rx) = fake_icecast(usize::MAX, 0);
            let r = radio(&format!(
                "port = {port}\nretry_limit = 0\ncodec = \"{codec}\""
            ));
            let (radios, feed) = radios(r);
            radios.push_metadata("night", "Before").unwrap();
            radios.start("night").unwrap();
            wait_for("live", || radios.state("night").unwrap() == State::Live);
            let s = radios.push_metadata("night", "Artist – After").unwrap();
            assert_eq!(s["now_playing"], "Artist – After");
            wait_for("the new chain", || feed.titles.lock().unwrap().len() == 2);
            assert_eq!(
                *feed.titles.lock().unwrap(),
                ["open Before", "chain Artist – After"],
                "{codec}"
            );
            assert_eq!(
                *feed.opened.lock().unwrap(),
                1,
                "{codec}: no reconnect for a title"
            );
            radios.stop_all();
            std::thread::sleep(Duration::from_millis(300));
            let songs: Vec<String> = rx
                .try_iter()
                .filter_map(|s| match s {
                    Seen::Get { head } if head.starts_with("GET /admin/metadata") => Some(head),
                    _ => None,
                })
                .collect();
            if admin {
                assert!(
                    songs
                        .iter()
                        .any(|h| h.contains("song=Artist%20%E2%80%93%20After ")),
                    "{codec}: {songs:?}"
                );
            } else {
                assert!(songs.is_empty(), "{codec}: {songs:?}");
            }
        }
    }

    /// The CDJs' track on an Opus stream that follows them: the track playing at the start is
    /// in the first chain, the next one starts a new chain, and Icecast's admin endpoint is
    /// never called (it ignores titles for Opus).
    #[test]
    fn the_cdjs_track_goes_inside_an_opus_stream() {
        let (port, rx) = fake_icecast(usize::MAX, 0);
        let (radios, feed) = radios(radio(&format!(
            "port = {port}\nretry_limit = 0\ncodec = \"opus\""
        )));
        radios.dj_track(Some("Early - Bird".into()));
        radios.start("night").unwrap();
        wait_for("live", || radios.state("night").unwrap() == State::Live);
        wait_for("the first title recorded", || {
            radios.status("night").unwrap()["now_playing"] == "Early - Bird"
        });
        radios.dj_track(Some("Next - One".into()));
        wait_for("the new chain", || feed.titles.lock().unwrap().len() == 2);
        assert_eq!(
            *feed.titles.lock().unwrap(),
            ["open Early - Bird", "chain Next - One"]
        );
        assert_eq!(radios.status("night").unwrap()["now_playing"], "Next - One");
        assert_eq!(*feed.opened.lock().unwrap(), 1, "no reconnect for a title");
        radios.stop_all();
        assert!(songs_within(&rx, Duration::from_millis(300)).is_empty());
    }

    #[test]
    fn it_gives_up_after_the_retry_limit_with_the_last_error() {
        // A port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (radios, feed) = radios(radio(&format!("port = {port}\nretry_limit = 2")));
        radios.start("night").unwrap();
        wait_for("error", || radios.state("night").unwrap() == State::Error);
        let s = radios.status("night").unwrap();
        assert!(
            s["error"].as_str().unwrap().contains("can't connect"),
            "{s}"
        );
        assert_eq!(s["retries"], 3);
        assert_eq!(
            *feed.opened.lock().unwrap(),
            0,
            "no encode without a server"
        );
    }

    /// A server that answers every source `PUT` with 401, counting them.
    fn refusing_icecast() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = puts.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 && line.starts_with("PUT ") {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                let _ = conn.write_all(b"HTTP/1.1 401 Unauthorized\r\n\r\n");
                let _ = conn.shutdown(Shutdown::Both);
            }
        });
        (port, puts)
    }

    #[test]
    fn a_refused_password_stops_at_once_instead_of_retrying() {
        let (port, puts) = refusing_icecast();
        // retry_limit = 0 would otherwise keep trying the bad password until stopped.
        let (radios, feed) = radios(radio(&format!("port = {port}\nretry_limit = 0")));
        radios.start("night").unwrap();
        wait_for("error", || radios.state("night").unwrap() == State::Error);
        let s = radios.status("night").unwrap();
        assert!(s["error"].as_str().unwrap().contains("(401)"), "{s}");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(puts.load(Ordering::SeqCst), 1, "one try, no retries");
        assert_eq!(*feed.opened.lock().unwrap(), 0);
    }

    #[test]
    fn a_missing_password_is_an_error_at_once() {
        let feed = Arc::new(FakeFeed::default());
        let r = radio("");
        let radios = Radios::new(
            Arc::new(move || vec![r.clone()]),
            feed,
            Arc::new(|_| Err("no source password".into())),
            fast(),
        );
        radios.start("night").unwrap();
        wait_for("error", || radios.state("night").unwrap() == State::Error);
        assert_eq!(radios.status("night").unwrap()["retries"], 0);
        assert!(
            radios
                .start("nope")
                .unwrap_err()
                .contains("no radio output `nope`")
        );
    }

    /// Against the empty in-memory keyring unit tests get, and the default sign-in service.
    #[test]
    #[allow(unsafe_code)]
    fn the_password_comes_from_its_ref_or_the_sign_in_service() {
        let r = radio("");
        let reference = password_ref(&r);
        assert!(
            reference.starts_with("keyring:") && reference.ends_with("/radio-night"),
            "{reference}"
        );
        let e = resolve_password(&r).unwrap_err();
        assert!(
            e.contains("set-radio-password night") && e.contains(&reference),
            "{e}"
        );
        // SAFETY: single-threaded set-up of a variable no other test reads.
        unsafe { std::env::set_var("CW_TEST_RADIO_PASSWORD", "hackme") };
        let r = radio("password_ref = \"env:CW_TEST_RADIO_PASSWORD\"");
        assert_eq!(resolve_password(&r).unwrap().expose(), "hackme");
        let r = radio("password_ref = \"env:CW_TEST_RADIO_PASSWORD_MISSING\"");
        let e = resolve_password(&r).unwrap_err();
        assert!(e.contains("password_ref") && !e.contains("hackme"), "{e}");
    }

    #[test]
    fn tls_to_a_plain_text_server_fails_and_never_sends_in_the_clear() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { return };
                conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut buf = vec![0u8; 4096];
                let n = conn.read(&mut buf).unwrap_or(0);
                buf.truncate(n);
                // A plain-text Icecast answers whatever it got as HTTP.
                let _ = conn.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n");
                let _ = tx.send(buf);
            }
        });
        let r = radio(&format!("port = {port}\ntls = true\nretry_limit = 1"));
        let e = match connect(&r.host, port, true, &fast(), None) {
            Ok(_) => panic!("TLS to a plain-text server connected"),
            Err(e) => e,
        };
        assert!(e.contains("TLS"), "{e}");
        // And a whole run: it errors out, and no request ever went out in plain text.
        let (radios, feed) = radios(r);
        radios.start("night").unwrap();
        wait_for("error", || radios.state("night").unwrap() == State::Error);
        assert!(
            radios.status("night").unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("TLS")
        );
        assert_eq!(*feed.opened.lock().unwrap(), 0);
        let mut first = Vec::new();
        while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) {
            first.push(b);
        }
        assert!(first.len() >= 2, "every try reached the server");
        for b in first {
            assert_eq!(
                b.first(),
                Some(&0x16),
                "a TLS handshake record, not a request"
            );
            assert!(!String::from_utf8_lossy(&b).contains("PUT"));
            assert!(!String::from_utf8_lossy(&b).contains("hackme"));
        }
    }

    #[test]
    fn go_live_starts_and_stops_only_its_own() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let feed = Arc::new(FakeFeed::default());
        let mut follow: Radio = radio(&format!(
            "port = {port}\nretry_limit = 0\nwith_go_live = true"
        ));
        follow.id = castwright_core::model::Id::new("follow");
        let own = radio(&format!("port = {port}\nretry_limit = 0"));
        let radios = Radios::new(
            Arc::new(move || vec![follow.clone(), own.clone()]),
            feed,
            Arc::new(|_| Ok(pw())),
            fast(),
        );
        radios.follow_live(true);
        assert_eq!(radios.status("follow").unwrap()["started_by"], "live");
        assert_eq!(
            radios.status("night").unwrap()["started_by"],
            Value::Null,
            "not with_go_live"
        );
        radios.follow_live(false);
        assert_eq!(radios.state("follow").unwrap(), State::Disconnected);
        // Started on its own, it stays on through off air.
        radios.start("follow").unwrap();
        radios.follow_live(false);
        assert_eq!(radios.status("follow").unwrap()["started_by"], "api");
        radios.stop_all();
    }

    /// The songs of the metadata `GET`s the fake server got within `d`, URL-encoded.
    fn songs_within(rx: &Receiver<Seen>, d: Duration) -> Vec<String> {
        let until = Instant::now() + d;
        let mut out = Vec::new();
        while let Ok(seen) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            if let Seen::Get { head } = seen
                && let Some(rest) = head.strip_prefix("GET /admin/metadata?")
                && let Some(song) = rest.split(' ').next().and_then(|q| q.split("song=").nth(1))
            {
                out.push(song.to_string());
            }
        }
        out
    }

    /// Two radios on one fake server, one following the CDJs and one set by hand.
    fn cdj_and_manual(port: u16) -> Arc<Radios> {
        let cdj = radio(&format!("port = {port}\nretry_limit = 0"));
        let mut manual = radio(&format!(
            "port = {port}\nretry_limit = 0\nnow_playing = \"manual\""
        ));
        manual.id = castwright_core::model::Id::new("manual");
        let feed = Arc::new(FakeFeed {
            opened: Mutex::new(0),
            titles: Arc::default(),
        });
        Arc::new(Radios::new(
            Arc::new(move || vec![cdj.clone(), manual.clone()]),
            feed,
            Arc::new(|_| Ok(pw())),
            fast(),
        ))
    }

    #[test]
    fn the_cdjs_track_goes_out_once_to_live_radios_that_follow_them() {
        // Takes the stream without dropping it, so nothing reconnects mid-test.
        let (port, rx) = fake_icecast(usize::MAX, 0);
        let radios = cdj_and_manual(port);
        // Not live yet: nothing to push to.
        radios.dj_track(Some("Early - Bird".into()));
        radios.dj_track(None);
        radios.start("night").unwrap();
        radios.start("manual").unwrap();
        wait_for("both live", || {
            radios.state("night").unwrap() == State::Live
                && radios.state("manual").unwrap() == State::Live
        });
        assert_eq!(radios.status("night").unwrap()["now_playing_from"], "cdj");
        assert_eq!(
            radios.status("manual").unwrap()["now_playing_from"],
            "manual"
        );
        assert!(songs_within(&rx, Duration::from_millis(300)).is_empty());

        radios.dj_track(Some("Señora Bassline - Drum Machine Ballet".into()));
        wait_for("now playing from the CDJs", || {
            radios.status("night").unwrap()["now_playing"]
                == "Señora Bassline - Drum Machine Ballet"
        });
        // The same song again (another deck, the same track): no second push.
        radios.dj_track(Some("Señora Bassline - Drum Machine Ballet".into()));
        assert_eq!(
            songs_within(&rx, Duration::from_millis(500)),
            ["Se%C3%B1ora%20Bassline%20-%20Drum%20Machine%20Ballet"],
            "one push, to the radio that follows the CDJs"
        );
        assert_eq!(radios.status("manual").unwrap()["now_playing"], Value::Null);

        // A push by hand still works, on either, and the next track replaces it on `cdj`.
        radios.push_metadata("night", "Live - Edit").unwrap();
        radios.push_metadata("manual", "By - Hand").unwrap();
        radios.dj_track(Some("The Subs - Low End Theory".into()));
        wait_for("the next track", || {
            radios.status("night").unwrap()["now_playing"] == "The Subs - Low End Theory"
        });
        radios.dj_track(None);
        assert_eq!(
            songs_within(&rx, Duration::from_millis(500)),
            [
                "Live%20-%20Edit",
                "By%20-%20Hand",
                "The%20Subs%20-%20Low%20End%20Theory"
            ]
        );
        assert_eq!(
            radios.status("night").unwrap()["now_playing"],
            "The Subs - Low End Theory",
            "nothing playing keeps the last song up"
        );
        assert_eq!(radios.status("manual").unwrap()["now_playing"], "By - Hand");
        radios.stop_all();
    }

    #[test]
    fn a_radio_that_connects_mid_track_sends_the_track_playing_now() {
        let (port, rx) = fake_icecast(usize::MAX, 0);
        let radios = cdj_and_manual(port);
        radios.dj_track(Some("Artist - Title".into()));
        radios.start("night").unwrap();
        radios.start("manual").unwrap();
        wait_for("now playing once live", || {
            radios.status("night").unwrap()["now_playing"] == "Artist - Title"
        });
        assert_eq!(
            songs_within(&rx, Duration::from_millis(500)),
            ["Artist%20-%20Title"]
        );
        assert_eq!(radios.status("manual").unwrap()["now_playing"], Value::Null);
        radios.stop_all();
    }

    #[test]
    fn a_track_change_never_waits_on_a_slow_server() {
        // Takes connections and never answers: a metadata push would hang to the timeout.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Vec::new()));
        let h = held.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                h.lock().unwrap().push(c);
            }
        });
        let radios = cdj_and_manual(port);
        // Pretend it's live with a password, without a server that takes the stream.
        radios
            .with("night", |o| {
                *o.shared.password.lock().unwrap() = Some(pw());
                o.shared.update(|s| s.machine.live());
            })
            .unwrap();
        let t = Instant::now();
        for n in 0..20 {
            radios.dj_track(Some(format!("Artist - Track {n}")));
        }
        assert!(
            t.elapsed() < Duration::from_millis(200),
            "dj_track waited {:?}",
            t.elapsed()
        );
        wait_for("the push reached the server", || {
            !held.lock().unwrap().is_empty()
        });
    }

    /// Program's real encode (silence, with no mixer running) reaches the fake server.
    #[cfg(media)]
    #[test]
    fn programs_encode_reaches_a_fake_icecast() {
        let (port, rx) = fake_icecast(8_000, 0);
        let r = radio(&format!("port = {port}\nretry_limit = 0"));
        let radios = Radios::new(
            Arc::new(move || vec![r.clone()]),
            Arc::new(ProgramFeed),
            Arc::new(|_| Ok(pw())),
            fast(),
        );
        radios.start("night").unwrap();
        let seen = sources(&rx, 1);
        assert!(seen[0].1 >= 8_000, "read {} bytes", seen[0].1);
        radios.stop_all();
    }

    /// The DJ listener as `run` drives it, for a radio-only show (#857): no stream, no video,
    /// only a radio that follows the CDJs. The listening loop is a fake that "hears" one
    /// track and asks the gate the way the real one does; no Pro DJ Link sockets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_radio_only_show_runs_the_cdj_listener_and_gets_now_playing() {
        use std::sync::atomic::AtomicUsize;

        use castwright_core::dj::packets::{Slot, TrackRef, TrackType};
        use castwright_core::dj::{DjConfig, Metadata, NowPlaying, TrackInfo};

        struct NoTitles;
        impl Metadata for NoTitles {
            fn lookup(
                &self,
                _: &TrackRef,
                _: std::net::Ipv4Addr,
                _: u8,
            ) -> Result<TrackInfo, String> {
                Err("no players here".into())
            }
        }

        let (port, rx) = fake_icecast(usize::MAX, 0);
        let radios = cdj_and_manual(port);
        let dj = DjConfig {
            enabled: true,
            ..Default::default()
        };
        // No stream events at all: nothing can open a stream session.
        let api = castwright_api::Api::new(
            Arc::new(|| serde_json::json!({})),
            castwright_api::Controls {
                dj: dj.clone(),
                ..Default::default()
            },
        );
        api.set_radio(radios.clone());

        let listens = Arc::new(AtomicUsize::new(0));
        let listening = Arc::new(AtomicBool::new(false));
        let (l, on) = (listens.clone(), listening.clone());
        let task = tokio::spawn(crate::dj::run_with(
            api.clone(),
            dj,
            Arc::new(NoTitles),
            move |api: castwright_api::Api, _, _| {
                let (l, on) = (l.clone(), on.clone());
                async move {
                    l.fetch_add(1, Ordering::SeqCst);
                    on.store(true, Ordering::SeqCst);
                    let np = NowPlaying {
                        deck: 2,
                        track: TrackRef {
                            player: 2,
                            slot: Slot::Usb,
                            kind: TrackType::Rekordbox,
                            id: 42,
                        },
                        title: Some("Low End Theory".into()),
                        artist: Some("The Subs".into()),
                        bpm: Some(130.0),
                        pitch_percent: 0.0,
                        master: true,
                        on_air: true,
                    };
                    loop {
                        api.dj_update(Some(np.clone()), true);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        if !api.dj_should_run().await {
                            on.store(false, Ordering::SeqCst);
                            return Ok(());
                        }
                    }
                }
            },
        ));

        // A radio set by hand doesn't need the CDJs.
        tokio::task::block_in_place(|| {
            radios.start("manual").unwrap();
            wait_for("manual live", || {
                radios.state("manual").unwrap() == State::Live
            });
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            listens.load(Ordering::SeqCst),
            0,
            "no CDJ radio, no listener"
        );

        // A CDJ radio starts: the listener starts at once (well inside the 5 s idle check),
        // and the track it hears goes out as Now Playing.
        tokio::task::block_in_place(|| radios.start("night").unwrap());
        let until = Instant::now() + Duration::from_secs(2);
        while listens.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < until,
                "the listener didn't start on the radio's start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::task::block_in_place(|| {
            wait_for("now playing from the CDJs", || {
                radios.status("night").unwrap()["now_playing"] == "The Subs - Low End Theory"
            });
            assert_eq!(
                songs_within(&rx, Duration::from_millis(300)),
                ["The%20Subs%20-%20Low%20End%20Theory"],
                "one push, to the CDJ radio only"
            );
        });
        assert_eq!(radios.status("manual").unwrap()["now_playing"], Value::Null);
        assert_eq!(listens.load(Ordering::SeqCst), 1, "one listener");

        // The CDJ radio stops: nothing needs the listener, so it stops, though the manual
        // radio is still on.
        tokio::task::block_in_place(|| radios.stop("night").unwrap());
        let until = Instant::now() + Duration::from_secs(2);
        while listening.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "the listener kept running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(radios.state("manual").unwrap(), State::Live);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(listens.load(Ordering::SeqCst), 1, "and it stays stopped");

        task.abort();
        tokio::task::block_in_place(|| radios.stop_all());
    }

    /// Program's real Opus encode, with Now Playing changed while live: what reaches the
    /// server holds a second chain (a BOS page with a fresh serial) whose OpusTags carry the
    /// title, with audio after it, all on one connection.
    #[cfg(media)]
    #[test]
    fn an_opus_title_change_reaches_a_fake_icecast_as_a_new_chain() {
        let (port, rx) = fake_icecast(48_000, 0);
        let r = radio(&format!("port = {port}\nretry_limit = 0\ncodec = \"opus\""));
        let radios = Radios::new(
            Arc::new(move || vec![r.clone()]),
            Arc::new(ProgramFeed),
            Arc::new(|_| Ok(pw())),
            fast(),
        );
        radios.push_metadata("night", "First").unwrap();
        radios.start("night").unwrap();
        wait_for("live", || radios.state("night").unwrap() == State::Live);
        // The first chain's audio is flowing before the title changes. A real encode can be
        // slow to start on a busy machine, so wait on the bytes rather than a fixed sleep.
        wait_for("the first chain's audio", || {
            radios.status("night").unwrap()["bytes_sent"]
                .as_u64()
                .unwrap_or(0)
                > 4096
        });
        radios.push_metadata("night", "Artist – Second").unwrap();
        let data = loop {
            match rx
                .recv_timeout(Duration::from_secs(20))
                .expect("the source")
            {
                // A connection that ended before any audio is a slow start; the retry follows.
                Seen::Source { bytes: 0, .. } | Seen::Get { .. } => {}
                Seen::Source { data, .. } => break data,
            }
        };
        radios.stop_all();
        // Each BOS page: "OggS", version 0, the BOS flag; its serial at bytes 14..18.
        let starts: Vec<usize> = data
            .windows(6)
            .enumerate()
            .filter(|(_, w)| *w == b"OggS\0\x02")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(starts.len(), 2, "two chains in {} bytes", data.len());
        let serial = |i: usize| &data[i + 14..i + 18];
        assert_ne!(serial(starts[0]), serial(starts[1]), "a fresh serial");
        let after = &data[starts[1]..];
        let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
        let tags = find(after, b"OpusTags").expect("the new chain's OpusTags");
        let title = "TITLE=Artist – Second".as_bytes();
        assert!(
            find(&after[tags..], title).is_some(),
            "the title in its comment header"
        );
        assert!(
            find(&data[..starts[1]], b"TITLE=First").is_some(),
            "the first chain's title"
        );
        // An EOS page ends the first chain before the second starts.
        let eos = data[..starts[1]]
            .windows(6)
            .any(|w| w[..4] == *b"OggS" && w[4] == 0 && w[5] & 4 != 0);
        assert!(eos, "the first chain ends with an EOS page");
        assert!(
            after.len() > 4_000,
            "audio after the change: {} bytes",
            after.len()
        );
    }
}
