// SPDX-License-Identifier: AGPL-3.0-or-later
//! Keeps the desktop from locking itself while the stream is live.
//!
//! Hands on a repair don't move the mouse, so the desktop thinks nobody's there: it locks,
//! desktop capture shows the lock screen, and a lock screen with a slideshow takes enough of a
//! small GPU at each change of picture to freeze GPU-painted overlays for a moment.
//!
//! While live, the engine holds an `Inhibit` on `org.freedesktop.ScreenSaver` (KDE, GNOME and
//! most others have it). That stops the idle timer only: locking by hand still works, and a
//! screen that's locked already stays locked. The desktop ties the hold to the engine's bus
//! connection, so an engine that crashes can't leave it behind.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;
use tracing::{info, warn};

/// How often the loop looks at whether the stream is live.
pub const EVERY: Duration = Duration::from_secs(5);
/// How long after a refusal the desktop is asked again, while still live.
pub const RETRY: Duration = Duration::from_secs(60);

/// Something that can hold off the screen lock.
pub trait Desktop: Send {
    /// The hold. Dropping it without [`Desktop::release`] must let go too.
    type Hold: Send;
    fn hold(&mut self) -> impl Future<Output = Result<Self::Hold, String>> + Send;
    fn release(&mut self, hold: Self::Hold) -> impl Future<Output = ()> + Send;
}

/// Holds the lock off while live, and only then.
pub struct ScreenLock<D: Desktop> {
    desktop: D,
    held: Option<D::Hold>,
    /// When the desktop last refused, this stream.
    refused: Option<Instant>,
}

impl<D: Desktop> ScreenLock<D> {
    pub fn new(desktop: D) -> Self {
        Self {
            desktop,
            held: None,
            refused: None,
        }
    }

    pub async fn tick(&mut self, live: bool) {
        if !live {
            self.refused = None;
            if let Some(hold) = self.held.take() {
                self.desktop.release(hold).await;
                info!("screen lock: off air, the desktop may lock again");
            }
            return;
        }
        if self.held.is_some() || self.refused.is_some_and(|t| t.elapsed() < RETRY) {
            return;
        }
        match self.desktop.hold().await {
            Ok(hold) => {
                self.held = Some(hold);
                info!("screen lock: held off while live");
            }
            Err(e) => {
                // Once a stream: a machine with no desktop has nothing to lock.
                if self.refused.is_none() {
                    warn!("screen lock: can't hold it off, so the screen may lock while live: {e}");
                }
                self.refused = Some(Instant::now());
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use bus::ScreenSaver;

#[cfg(target_os = "linux")]
mod bus {
    use std::time::Duration;

    use tracing::warn;

    use super::Desktop;

    const NAME: &str = "org.freedesktop.ScreenSaver";
    const PATH: &str = "/ScreenSaver";
    /// How long the desktop gets to answer.
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// The session bus's `org.freedesktop.ScreenSaver`.
    pub struct ScreenSaver;

    /// The inhibit's cookie, and the connection it lives on: closing that ends it too.
    pub struct Hold {
        conn: zbus::Connection,
        cookie: u32,
    }

    impl Desktop for ScreenSaver {
        type Hold = Hold;

        async fn hold(&mut self) -> Result<Hold, String> {
            match tokio::time::timeout(TIMEOUT, inhibit()).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("the desktop took too long to answer".into()),
            }
        }

        async fn release(&mut self, hold: Hold) {
            let body = (hold.cookie,);
            let ask = hold
                .conn
                .call_method(Some(NAME), PATH, Some(NAME), "UnInhibit", &body);
            // Refused or not, the hold ends with its connection, right here.
            let _ = tokio::time::timeout(TIMEOUT, ask).await;
        }
    }

    async fn inhibit() -> zbus::Result<Hold> {
        let conn = zbus::Connection::session().await?;
        let cookie: u32 = conn
            .call_method(
                Some(NAME),
                PATH,
                Some(NAME),
                "Inhibit",
                &("Castwright", "Streaming live"),
            )
            .await?
            .body()
            .deserialize()?;
        let hold = Hold { conn, cookie };
        if locked(&hold.conn).await.unwrap_or(false) {
            warn!("screen lock: the screen is locked already; unlock it to show the desktop");
        }
        Ok(hold)
    }

    async fn locked(conn: &zbus::Connection) -> zbus::Result<bool> {
        conn.call_method(Some(NAME), PATH, Some(NAME), "GetActive", &())
            .await?
            .body()
            .deserialize()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct Seen {
        asked: u32,
        holding: u32,
        refuse: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Seen>>);

    impl Desktop for Fake {
        type Hold = ();
        async fn hold(&mut self) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.asked += 1;
            if s.refuse {
                return Err("no session bus".into());
            }
            s.holding += 1;
            Ok(())
        }
        async fn release(&mut self, (): ()) {
            self.0.lock().unwrap().holding -= 1;
        }
    }

    impl Fake {
        fn counts(&self) -> (u32, u32) {
            let s = self.0.lock().unwrap();
            (s.asked, s.holding)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_lock_is_held_off_once_while_live_and_let_go_off_air() {
        let fake = Fake::default();
        let mut lock = ScreenLock::new(fake.clone());
        lock.tick(false).await;
        assert_eq!(fake.counts(), (0, 0), "off air: the desktop isn't touched");
        for _ in 0..3 {
            lock.tick(true).await;
            tokio::time::advance(RETRY).await;
        }
        assert_eq!(fake.counts(), (1, 1), "one hold for the whole stream");
        lock.tick(false).await;
        lock.tick(false).await;
        assert_eq!(fake.counts(), (1, 0));
        lock.tick(true).await;
        assert_eq!(fake.counts(), (2, 1), "the next stream holds it again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_retried_a_minute_later_and_at_once_next_stream() {
        let fake = Fake::default();
        fake.0.lock().unwrap().refuse = true;
        let mut lock = ScreenLock::new(fake.clone());
        lock.tick(true).await;
        tokio::time::advance(EVERY).await;
        lock.tick(true).await;
        assert_eq!(fake.counts(), (1, 0), "not every tick");
        tokio::time::advance(RETRY).await;
        lock.tick(true).await;
        assert_eq!(fake.counts(), (2, 0));
        lock.tick(false).await;
        fake.0.lock().unwrap().refuse = false;
        lock.tick(true).await;
        assert_eq!(fake.counts(), (3, 1));
    }
}
