// SPDX-License-Identifier: AGPL-3.0-or-later
//! The CDJ listener (#685): joins the Pro DJ Link network as a player, reads the decks and
//! asks the players' dbserver for titles. The rules and the bytes are in
//! [`castwright_core::dj`]; this is the sockets.
//!
//! - Every 5 s it asks the API whether it should run ([`castwright_api::Api::dj_should_run`]:
//!   `[dj] enabled`, and either live with a DJ title that isn't a bench one, or a radio that
//!   follows the CDJs running, #857). It asks at once when a radio starts or stops
//!   ([`castwright_api::Api::dj_wake`]). While it runs it keeps asking every 5 s (and on a
//!   radio change), and stops (closing its sockets) when the answer turns. One task owns the
//!   sockets, so a DJ stream and a radio share one listener, and start and stop can't race.
//! - It binds UDP 50000 (keep-alives), 50001 (beats) and 50002 (status) on every interface,
//!   and broadcasts a keep-alive as player `[dj] player_number` every 1.5 s so the players
//!   send it their status. A rekordbox (or another beat-link app) on the same machine holds
//!   these ports; then binding fails, it says so in the log, and tries again 5 s later.
//! - About once a second it hands the API the deck now playing ([`castwright_api::Api::dj_update`]).
//! - Titles come from the source player's dbserver on TCP 12523 ([`DbServer`]), asked on a
//!   blocking thread with 3 s timeouts, once per track.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use castwright_core::dj::dbserver::{self, Message, kind};
use castwright_core::dj::packets::{self, TrackRef};
use castwright_core::dj::{DjConfig, Heard, Listener, Metadata, TrackInfo, default_broadcast};
use tokio::net::UdpSocket;
use tracing::{info, warn};

/// The name the keep-alive gives.
pub const NAME: &str = "castwright";
/// How long a dbserver read or connect may take.
const DB_TIMEOUT: Duration = Duration::from_secs(3);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// How often it asks whether it should run, idle or running.
const GATE: Duration = Duration::from_secs(5);

/// Runs the listener for as long as the engine does: idle until the API says a DJ stream is
/// on or a radio follows the CDJs, listening while either is.
pub async fn run(api: castwright_api::Api, config: DjConfig) {
    run_with(api, config, Arc::new(DbServer), listen).await;
}

/// [`run`], with the metadata source and the listening loop handed in (the tests' fakes).
pub(crate) async fn run_with<F, Fut>(
    api: castwright_api::Api,
    config: DjConfig,
    md: Arc<dyn Metadata>,
    listen: F,
) where
    F: Fn(castwright_api::Api, DjConfig, Arc<dyn Metadata>) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    let mut every = tokio::time::interval(GATE);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            _ = api.dj_wake() => {}
        }
        if !api.dj_should_run().await {
            continue;
        }
        info!(player = config.player_number, "dj: listening for the CDJs");
        match listen(api.clone(), config.clone(), md.clone()).await {
            Ok(()) => info!("dj: stopped listening (no DJ stream or CDJ radio now)"),
            Err(e) => warn!("dj: can't listen for the CDJs: {e}"),
        }
        api.dj_update(None, false);
    }
}

/// The address this machine reaches `peer` from.
fn local_ip_toward(peer: Ipv4Addr) -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect((peer, packets::ANNOUNCE_PORT)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

async fn listen(
    api: castwright_api::Api,
    config: DjConfig,
    md: Arc<dyn Metadata>,
) -> std::io::Result<()> {
    let (api, config) = (&api, &config);
    let bind = |port| UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], port)));
    let announce = bind(packets::ANNOUNCE_PORT).await?;
    announce.set_broadcast(true)?;
    let beat = bind(packets::BEAT_PORT).await?;
    let status = bind(packets::STATUS_PORT).await?;

    let bad = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, e);
    let mut our_ip = config.interface_ip().map_err(bad)?;
    let broadcast = config.broadcast_ip().map_err(bad)?;
    let mac = config.mac_bytes().map_err(bad)?;
    let mut l = Listener::new(config.player_number, our_ip);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(TrackRef, Result<TrackInfo, String>)>(8);

    let mut keepalive = tokio::time::interval(Duration::from_millis(1500));
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut gate = tokio::time::interval(GATE);
    gate.tick().await;
    let (mut a, mut b, mut s) = ([0u8; 1500], [0u8; 1500], [0u8; 1500]);
    let mut clash_warned = false;

    let mut heard = |l: &mut Listener,
                     port,
                     from: SocketAddr,
                     bytes: &[u8],
                     our_ip: &mut Option<Ipv4Addr>| {
        let IpAddr::V4(from) = from.ip() else { return };
        match l.on_packet(port, from, bytes, now_ms()) {
            Some(Heard::Device(k)) => {
                info!(device = k.device, name = %k.name, ip = %k.ip, "dj: found a Pro DJ Link device");
                if our_ip.is_none()
                    && let Some(ip) = local_ip_toward(k.ip)
                {
                    info!(%ip, "dj: announcing from this address (set [dj] interface to choose)");
                    *our_ip = Some(ip);
                    l.set_our_ip(ip);
                }
            }
            Some(Heard::Clash(ip)) if !clash_warned => {
                clash_warned = true;
                warn!(%ip, player = config.player_number, "dj: another device uses this player number; set [dj] player_number to a free one");
            }
            _ => {}
        }
    };

    loop {
        tokio::select! {
            r = announce.recv_from(&mut a) => {
                let (n, from) = r?;
                heard(&mut l, packets::ANNOUNCE_PORT, from, &a[..n], &mut our_ip);
            }
            r = beat.recv_from(&mut b) => {
                let (n, from) = r?;
                heard(&mut l, packets::BEAT_PORT, from, &b[..n], &mut our_ip);
            }
            r = status.recv_from(&mut s) => {
                let (n, from) = r?;
                heard(&mut l, packets::STATUS_PORT, from, &s[..n], &mut our_ip);
            }
            _ = keepalive.tick() => {
                if let Some(ip) = our_ip {
                    let to = broadcast.unwrap_or_else(|| default_broadcast(ip));
                    let k = packets::keepalive(NAME, config.player_number, mac.unwrap_or_else(|| packets::mac_for(ip)), ip);
                    if let Err(e) = announce.send_to(&k, (to, packets::ANNOUNCE_PORT)).await {
                        warn!(%to, "dj: keep-alive not sent: {e}");
                    }
                }
            }
            _ = tick.tick() => {
                let step = l.tick(now_ms());
                if let Some(ask) = step.lookup {
                    let (md, tx) = (md.clone(), tx.clone());
                    tokio::task::spawn_blocking(move || {
                        let got = md.lookup(&ask.track, ask.ip, ask.asking);
                        if let Err(e) = &got {
                            warn!(player = ask.track.player, id = ask.track.id, "dj: no title from the dbserver: {e}");
                        }
                        let _ = tx.blocking_send((ask.track, got));
                    });
                }
                if !step.hold {
                    api.dj_update(step.now_playing, true);
                }
            }
            Some((track, got)) = rx.recv() => l.metadata(track, got),
            _ = gate.tick() => {
                if !api.dj_should_run().await {
                    return Ok(());
                }
            }
            _ = api.dj_wake() => {
                if !api.dj_should_run().await {
                    return Ok(());
                }
            }
        }
    }
}

// ---- the dbserver -----------------------------------------------------------------------

/// The players' dbserver, over TCP.
pub struct DbServer;

impl Metadata for DbServer {
    fn lookup(&self, track: &TrackRef, ip: Ipv4Addr, asking: u8) -> Result<TrackInfo, String> {
        let connect = |port: u16| -> Result<TcpStream, String> {
            let s = TcpStream::connect_timeout(&SocketAddr::from((ip, port)), DB_TIMEOUT)
                .map_err(|e| format!("{ip}:{port}: {e}"))?;
            s.set_read_timeout(Some(DB_TIMEOUT))
                .map_err(|e| e.to_string())?;
            s.set_write_timeout(Some(DB_TIMEOUT))
                .map_err(|e| e.to_string())?;
            Ok(s)
        };
        let port = query_port(&mut connect(dbserver::QUERY_PORT)?)?;
        fetch(&mut connect(port)?, track, asking)
    }
}

/// Asks the port-query port where the dbserver is.
pub fn query_port<S: Read + Write>(s: &mut S) -> Result<u16, String> {
    s.write_all(dbserver::PORT_QUERY)
        .map_err(|e| format!("port query: {e}"))?;
    let mut b = [0u8; 2];
    s.read_exact(&mut b)
        .map_err(|e| format!("port query answer: {e}"))?;
    match u16::from_be_bytes(b) {
        0 => Err("the player has no dbserver".into()),
        p => Ok(p),
    }
}

/// Messages off a stream, keeping what's left over between them.
struct Conn<'a, S> {
    s: &'a mut S,
    buf: Vec<u8>,
}

impl<S: Read + Write> Conn<'_, S> {
    fn send(&mut self, m: &Message) -> Result<(), String> {
        self.s.write_all(&m.encode()).map_err(|e| e.to_string())
    }

    fn read(&mut self) -> Result<Message, String> {
        loop {
            if let Some((m, n)) = Message::decode(&self.buf)? {
                self.buf.drain(..n);
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the dbserver closed the connection".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
            if self.buf.len() > 1 << 20 {
                return Err("an answer over 1 MiB".into());
            }
        }
    }
}

/// Greets the dbserver and asks it for `track`'s title and artist, as player `asking`.
pub fn fetch<S: Read + Write>(
    s: &mut S,
    track: &TrackRef,
    asking: u8,
) -> Result<TrackInfo, String> {
    let greeting = dbserver::greeting();
    s.write_all(&greeting).map_err(|e| e.to_string())?;
    let mut echo = [0u8; 5];
    s.read_exact(&mut echo)
        .map_err(|e| format!("greeting: {e}"))?;
    if echo[..] != greeting[..] {
        return Err(format!("greeting answered with {echo:02x?}"));
    }
    let mut c = Conn { s, buf: Vec::new() };
    c.send(&dbserver::setup(asking))?;
    let m = c.read()?;
    if m.kind != kind::AVAILABLE {
        return Err(format!("setup answered with type {:04x}", m.kind));
    }
    let (slot, ty) = (track.slot.byte(), track.kind.byte());
    c.send(&dbserver::metadata_request(1, asking, slot, ty, track.id))?;
    let m = c.read()?;
    let count = dbserver::available_count(&m)
        .ok_or_else(|| format!("metadata answered with type {:04x}", m.kind))?;
    if count == 0 {
        return Ok(TrackInfo::default());
    }
    c.send(&dbserver::render_request(
        2,
        asking,
        slot,
        ty,
        count.min(64),
    ))?;
    let mut items = Vec::new();
    loop {
        let m = c.read()?;
        match m.kind {
            kind::MENU_FOOTER => break,
            kind::MENU_HEADER | kind::MENU_ITEM => items.push(m),
            k => return Err(format!("render answered with type {k:04x}")),
        }
        if items.len() > 128 {
            return Err("a render with no footer".into());
        }
    }
    let (title, artist) = dbserver::title_artist(&items);
    Ok(TrackInfo { title, artist })
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_core::dj::dbserver::Field;
    use castwright_core::dj::packets::{Slot, TrackType};

    /// A dbserver as a script: what it answers, and what it was sent.
    struct Script {
        answer: std::io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            // A few bytes at a time, as a slow network would.
            let n = b.len().min(7);
            self.answer.read(&mut b[..n])
        }
    }

    impl Write for Script {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.sent.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn script(parts: &[Vec<u8>]) -> Script {
        Script {
            answer: std::io::Cursor::new(parts.concat()),
            sent: Vec::new(),
        }
    }

    fn item(ty: u32, label: &str) -> Message {
        let n = Field::U32;
        Message::new(
            2,
            kind::MENU_ITEM,
            vec![
                n(0),
                n(1),
                n(0),
                Field::Str(label.into()),
                n(0),
                Field::Str(String::new()),
                n(ty),
                n(0),
                n(0),
                n(0),
                n(0),
                n(0),
            ],
        )
    }

    const TRACK: TrackRef = TrackRef {
        player: 1,
        slot: Slot::Usb,
        kind: TrackType::Rekordbox,
        id: 0x1234,
    };

    #[test]
    fn the_port_query() {
        let mut s = script(&[vec![0x04, 0x1b]]);
        assert_eq!(query_port(&mut s), Ok(1051));
        assert_eq!(s.sent, dbserver::PORT_QUERY);
        let mut none = script(&[vec![0, 0]]);
        assert!(query_port(&mut none).is_err());
    }

    #[test]
    fn fetch_greets_sets_up_and_reads_the_title_and_artist() {
        let mut s = script(&[
            dbserver::greeting(),
            Message::new(
                dbserver::SETUP_TX,
                kind::AVAILABLE,
                vec![Field::U32(0), Field::U32(1)],
            )
            .encode(),
            Message::new(1, kind::AVAILABLE, vec![Field::U32(0x2002), Field::U32(2)]).encode(),
            Message::new(2, kind::MENU_HEADER, vec![]).encode(),
            item(0x0004, "Drum Machine Ballet").encode(),
            item(0x0007, "Señora Bassline").encode(),
            Message::new(2, kind::MENU_FOOTER, vec![]).encode(),
        ]);
        let got = fetch(&mut s, &TRACK, 2).unwrap();
        assert_eq!(got.title.as_deref(), Some("Drum Machine Ballet"));
        assert_eq!(got.artist.as_deref(), Some("Señora Bassline"));
        // What it sent: the greeting, setup as player 2, the metadata and render requests.
        let want = [
            dbserver::greeting(),
            dbserver::setup(2).encode(),
            dbserver::metadata_request(1, 2, 3, 1, 0x1234).encode(),
            dbserver::render_request(2, 2, 3, 1, 2).encode(),
        ]
        .concat();
        assert_eq!(s.sent, want);
    }

    #[test]
    fn fetch_with_no_items_is_no_title() {
        let mut s = script(&[
            dbserver::greeting(),
            Message::new(dbserver::SETUP_TX, kind::AVAILABLE, vec![]).encode(),
            Message::new(1, kind::AVAILABLE, vec![Field::U32(0x2002), Field::U32(0)]).encode(),
        ]);
        assert_eq!(fetch(&mut s, &TRACK, 2), Ok(TrackInfo::default()));
    }

    #[test]
    fn fetch_fails_cleanly_on_a_cut_or_odd_answer() {
        // The connection closes mid-answer.
        let mut cut = script(&[dbserver::greeting(), vec![0x11, 0x87]]);
        assert!(fetch(&mut cut, &TRACK, 2).is_err());
        // A bad greeting.
        let mut bad = script(&[vec![0x11, 0, 0, 0, 9]]);
        assert!(fetch(&mut bad, &TRACK, 2).is_err());
        // Setup refused with another type.
        let mut refused = script(&[
            dbserver::greeting(),
            Message::new(dbserver::SETUP_TX, 0x4003, vec![]).encode(),
        ]);
        assert!(fetch(&mut refused, &TRACK, 2).is_err());
    }
}
