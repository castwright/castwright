// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mixer changes saved back to the show file (#606), a moment after the last one.
//!
//! A fader drag is dozens of changes a second: each is noted, and the file is written once
//! things have been still for [`DEBOUNCE`]. Stopping the engine writes whatever's waiting
//! ([`MixerSaver::flush`]), so a level set just before Ctrl-C or SIGTERM survives too.
//!
//! Each write patches only the changed keys into the file as it is on disk then
//! ([`castwright_core::mixer_patch::save`]): a hand edit made while the engine ran stays. A
//! missing or read-only show file gets one warning, and the mixer carries on.

use std::path::PathBuf;
use std::time::Duration;

use castwright_core::mixer_patch::{self, Patch, SaveError};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long after the last change the file is written.
pub const DEBOUNCE: Duration = Duration::from_secs(1);

enum Msg {
    Patch(Patch),
    Flush(oneshot::Sender<()>),
}

/// Writes mixer changes into the show file the engine loaded. Cheap to call from the API's
/// handlers: changes are queued for a task that does the writing.
#[derive(Debug, Clone)]
pub struct MixerSaver {
    tx: mpsc::UnboundedSender<Msg>,
}

impl MixerSaver {
    /// Start saving into `path`, `debounce` after the last change. Call from inside the
    /// runtime.
    pub fn spawn(path: PathBuf, debounce: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(run(path, debounce, rx));
        Self { tx }
    }

    /// Note changed settings, to be written once changes stop for the debounce.
    pub fn record(&self, patches: impl IntoIterator<Item = Patch>) {
        for p in patches {
            let _ = self.tx.send(Msg::Patch(p));
        }
    }

    /// Write whatever's waiting now, and return once it's done.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Msg::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

async fn run(path: PathBuf, debounce: Duration, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let mut writer = Writer {
        path,
        warned: false,
    };
    let mut pending = Vec::new();
    let mut due: Option<Instant> = None;
    loop {
        let msg = match due {
            Some(at) => tokio::select! {
                m = rx.recv() => m,
                _ = tokio::time::sleep_until(at) => {
                    writer.write(std::mem::take(&mut pending));
                    due = None;
                    continue;
                }
            },
            None => rx.recv().await,
        };
        match msg {
            Some(Msg::Patch(p)) => {
                mixer_patch::coalesce(&mut pending, p);
                due = Some(Instant::now() + debounce);
            }
            Some(Msg::Flush(done)) => {
                writer.write(std::mem::take(&mut pending));
                due = None;
                let _ = done.send(());
            }
            None => {
                writer.write(std::mem::take(&mut pending));
                return;
            }
        }
    }
}

struct Writer {
    path: PathBuf,
    /// A failure's been logged: the next ones go to debug until a write works again.
    warned: bool,
}

impl Writer {
    /// A small file, written in place: one fsync on this task, never on the mixer's.
    fn write(&mut self, patches: Vec<Patch>) {
        if patches.is_empty() {
            return;
        }
        match mixer_patch::save(&self.path, &patches) {
            Ok(saved) => {
                self.warned = false;
                for p in &saved.missed {
                    warn!(
                        path = %self.path.display(),
                        "mixer change to {} not saved: the show file doesn't have it",
                        p.describe()
                    );
                }
                if saved.written {
                    info!(path = %self.path.display(), changes = patches.len(), "mixer changes saved to the show file");
                }
            }
            Err(e) => self.failed(e),
        }
    }

    fn failed(&mut self, e: SaveError) {
        if self.warned {
            debug!("mixer changes not saved: {e}");
        } else {
            warn!(
                "mixer changes not saved: {e}; the mixer carries on, but they won't survive a restart"
            );
            self.warned = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOW: &str = "schema_version = 1\n\n# The mic.\n[[source]]\nid = \"mic\"\nname = \"Mic\"\nkind = \"pipewire-audio\"\nnode = \"in\"\nvolume = 0.8 # sound check\n";

    fn show(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cw-mixer-save-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("show.toml");
        std::fs::write(&path, SHOW).unwrap();
        path
    }

    fn vol(v: f64) -> Patch {
        Patch::Volume {
            source: "mic".into(),
            volume: v,
        }
    }

    fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// Let the saver's task run what's ready.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writes_once_changes_stop_for_the_debounce() {
        let path = show("debounce");
        let saver = MixerSaver::spawn(path.clone(), DEBOUNCE);
        saver.record([vol(0.5)]);
        tokio::time::sleep(Duration::from_millis(600)).await;
        saver.record([vol(0.4)]);
        tokio::time::sleep(Duration::from_millis(600)).await;
        settle().await;
        // 1.2 s since the first change, 0.6 s since the last: nothing yet.
        assert_eq!(read(&path), SHOW);
        tokio::time::sleep(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(read(&path), SHOW.replace("0.8 # sound", "0.4 # sound"));
        // The file it replaced is kept.
        assert_eq!(read(&path.with_extension("toml.bak")), SHOW);
    }

    #[tokio::test(start_paused = true)]
    async fn flush_writes_whats_waiting_straight_away() {
        let path = show("flush");
        let saver = MixerSaver::spawn(path.clone(), DEBOUNCE);
        saver.record([vol(0.12), Patch::MonitorVolume(0.6)]);
        saver.flush().await;
        let text = read(&path);
        assert!(text.contains("volume = 0.12 # sound check"), "{text}");
        assert!(text.contains("[audio.monitor]\nvolume = 0.6"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hand_edit_made_while_running_is_kept() {
        let path = show("hand-edit");
        let saver = MixerSaver::spawn(path.clone(), DEBOUNCE);
        // Someone edits the file after the engine loaded it.
        let edited = SHOW.replace("node = \"in\"", "node = \"usb-mic\" # swapped the mic")
            + "\n[[source]]\nid = \"music\"\nname = \"Music\"\nkind = \"pipewire-audio\"\nnode = \"m\"\n";
        std::fs::write(&path, &edited).unwrap();
        saver.record([vol(0.3)]);
        saver.flush().await;
        assert_eq!(read(&path), edited.replace("volume = 0.8", "volume = 0.3"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_show_file_is_left_missing_and_the_saver_carries_on() {
        let path = show("missing");
        std::fs::remove_file(&path).unwrap();
        let saver = MixerSaver::spawn(path.clone(), DEBOUNCE);
        saver.record([vol(0.3)]);
        saver.flush().await;
        assert!(!path.exists());
        // It comes back: the next change is saved.
        std::fs::write(&path, SHOW).unwrap();
        saver.record([vol(0.2)]);
        saver.flush().await;
        assert!(read(&path).contains("volume = 0.2"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_only_show_file_isnt_written() {
        let path = show("read-only");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
        let saver = MixerSaver::spawn(path.clone(), DEBOUNCE);
        saver.record([vol(0.3)]);
        saver.flush().await;
        assert_eq!(read(&path), SHOW);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)] // a test file, put back to clean up
        perms.set_readonly(false);
        std::fs::set_permissions(&path, perms).unwrap();
    }
}
