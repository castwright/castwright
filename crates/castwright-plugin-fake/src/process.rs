// SPDX-License-Identifier: MIT OR Apache-2.0
//! A managed plugin's process: started the way the engine starts one (spec §1), its output
//! relayed with the token watched for, and stopped the way the engine stops one (spec §5).

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::manifest::Manifest;

#[derive(Debug, Clone)]
pub struct Status {
    pub success: bool,
    text: String,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

pub struct Plugin {
    pid: u32,
    exit: watch::Receiver<Option<Status>>,
    kill: Option<tokio::sync::oneshot::Sender<()>>,
    leaked: Arc<AtomicBool>,
    token_dir: PathBuf,
}

impl Plugin {
    pub fn spawn(
        program: &Path,
        args: &[String],
        m: &Manifest,
        api: &str,
        token: &str,
        quiet: bool,
    ) -> std::io::Result<Plugin> {
        let token_dir = std::env::temp_dir().join(format!(
            "castwright-plugin-fake-{}-{}",
            std::process::id(),
            &token[..8]
        ));
        std::fs::create_dir_all(&token_dir)?;
        let token_file = token_dir.join("token");
        write_token(&token_file, token)?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&m.dir)
            .env("CASTWRIGHT_API", api)
            .env("CASTWRIGHT_PLUGIN_ID", &m.id)
            .env("CASTWRIGHT_PLUGIN_TOKEN_FILE", &token_file)
            .env(
                "CASTWRIGHT_PLUGIN_API",
                crate::engine::API_VERSIONS.join(","),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&token_dir);
                return Err(e);
            }
        };
        let pid = child.id().unwrap_or_default();

        let leaked = Arc::new(AtomicBool::new(false));
        if let Some(out) = child.stdout.take() {
            relay(out, token.to_owned(), leaked.clone(), quiet);
        }
        if let Some(err) = child.stderr.take() {
            relay(err, token.to_owned(), leaked.clone(), quiet);
        }

        let (exit_tx, exit) = watch::channel(None);
        let (kill, kill_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                _ = kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let status = match status {
                Ok(s) => Status {
                    success: s.success(),
                    text: s.to_string(),
                },
                Err(e) => Status {
                    success: false,
                    text: format!("wait failed: {e}"),
                },
            };
            let _ = exit_tx.send(Some(status));
        });

        Ok(Plugin {
            pid,
            exit,
            kill: Some(kill),
            leaked,
            token_dir,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn token_leaked(&self) -> bool {
        self.leaked.load(Ordering::Relaxed)
    }

    pub fn try_exited(&mut self) -> Option<Status> {
        self.exit.borrow().clone()
    }

    /// Resolves when it exits.
    pub async fn exited(&mut self) -> Status {
        loop {
            if let Some(s) = self.exit.borrow_and_update().clone() {
                return s;
            }
            if self.exit.changed().await.is_err() {
                return Status {
                    success: false,
                    text: "lost track of it".into(),
                };
            }
        }
    }

    pub async fn wait_exit(&mut self, within: Duration) -> Option<Status> {
        tokio::time::timeout(within, self.exited()).await.ok()
    }

    /// SIGTERM on Unix; on Windows there's no polite signal, so it's the kill.
    pub fn terminate(&mut self) {
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &self.pid.to_string()])
                .status();
        }
        #[cfg(not(unix))]
        self.kill_now();
    }

    fn kill_now(&mut self) {
        if let Some(k) = self.kill.take() {
            let _ = k.send(());
        }
    }

    /// Makes sure it's gone and the token file with it.
    pub async fn stop(&mut self) {
        if self.try_exited().is_none() {
            self.kill_now();
            let _ = self.wait_exit(Duration::from_secs(2)).await;
        }
        let _ = std::fs::remove_dir_all(&self.token_dir);
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.token_dir);
    }
}

/// Relays the plugin's output line by line, with the token redacted and noted if it shows.
fn relay(
    stream: impl AsyncRead + Unpin + Send + 'static,
    token: String,
    leaked: Arc<AtomicBool>,
    quiet: bool,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = if line.contains(&token) {
                leaked.store(true, Ordering::Relaxed);
                line.replace(&token, "<token>")
            } else {
                line
            };
            if !quiet {
                println!("     | {line}");
            }
        }
    });
}

/// Writes a token file the way the engine does: only its owner can read it.
pub fn write_token(path: &Path, token: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    std::io::Write::write_all(&mut f, token.as_bytes())
}

/// A plain HTTP/1.1 GET against a loopback `base_url`; the status code.
pub async fn http_get(base: &str, path: &str, timeout: Duration) -> Result<u16, String> {
    let host = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("base_url `{base}` isn't http://"))?
        .trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let get = async {
        let mut conn = TcpStream::connect(host)
            .await
            .map_err(|e| format!("can't connect to {host}: {e}"))?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        conn.write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut buf = [0u8; 256];
        while !head.contains(&b'\n') {
            let n = conn.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        let line = String::from_utf8_lossy(&head);
        line.split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| format!("not an HTTP answer: {:.80}", line.trim()))
    };
    tokio::time::timeout(timeout, get)
        .await
        .map_err(|_| format!("no answer within {} ms", timeout.as_millis()))?
}
