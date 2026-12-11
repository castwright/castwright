// SPDX-License-Identifier: AGPL-3.0-or-later
//! `castwright-relay`: see the library docs and `docs/relay.md`.
//!
//! Settings come from the environment, so the tokens never sit on a command line:
//!
//! | Variable | |
//! | --- | --- |
//! | `CASTWRIGHT_RELAY_LISTEN` | address to listen on, default `127.0.0.1:8790` (put TLS in front) |
//! | `CASTWRIGHT_RELAY_DATA` | the queue's folder, default `$STATE_DIRECTORY` or `./relay-data` |
//! | `CASTWRIGHT_RELAY_ENGINE_TOKEN` | the engine's token (required, 24+ characters) |
//! | `CASTWRIGHT_RELAY_KOFI_TOKEN` | Ko-fi's verification token (optional) |
//! | `CASTWRIGHT_RELAY_BMAC_SECRET` | Buy Me a Coffee's webhook signing secret (optional) |
//! | `CASTWRIGHT_RELAY_PATREON_SECRET` | Patreon's webhook secret (optional) |
//!
//! Each token can instead be read from a file named by the same variable with `_FILE` added
//! (for systemd credentials or Docker secrets).

use std::net::SocketAddr;
use std::path::PathBuf;

use castwright_relay::{Config, Relay};
use tracing::info;

/// The shortest engine token taken.
const MIN_ENGINE_TOKEN: usize = 24;

/// A secret from `NAME`, or from the file `NAME_FILE` names. Errors never hold the value.
fn secret(name: &str) -> Result<Option<String>, String> {
    let direct = std::env::var(name).ok().filter(|s| !s.trim().is_empty());
    let file = std::env::var(format!("{name}_FILE")).ok();
    match (direct, file) {
        (Some(_), Some(_)) => Err(format!("set {name} or {name}_FILE, not both")),
        (Some(v), None) => Ok(Some(v.trim().to_string())),
        (None, Some(path)) => {
            let v = std::fs::read_to_string(&path)
                .map_err(|e| format!("couldn't read {name}_FILE ({path}): {e}"))?;
            let v = v.trim().to_string();
            Ok((!v.is_empty()).then_some(v))
        }
        (None, None) => Ok(None),
    }
}

fn config() -> Result<(SocketAddr, Config), String> {
    let listen: SocketAddr = std::env::var("CASTWRIGHT_RELAY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8790".into())
        .parse()
        .map_err(|e| format!("CASTWRIGHT_RELAY_LISTEN: {e}"))?;
    let data: PathBuf = std::env::var_os("CASTWRIGHT_RELAY_DATA")
        .or_else(|| std::env::var_os("STATE_DIRECTORY"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("relay-data"));
    let engine = secret("CASTWRIGHT_RELAY_ENGINE_TOKEN")?
        .ok_or("CASTWRIGHT_RELAY_ENGINE_TOKEN (or _FILE) is required")?;
    if engine.chars().count() < MIN_ENGINE_TOKEN || engine.chars().any(char::is_whitespace) {
        return Err(format!(
            "the engine token needs {MIN_ENGINE_TOKEN}+ characters and no spaces (try `openssl rand -hex 32`)"
        ));
    }
    let mut cfg = Config::new(data, engine);
    cfg.kofi_token = secret("CASTWRIGHT_RELAY_KOFI_TOKEN")?;
    cfg.bmac_secret = secret("CASTWRIGHT_RELAY_BMAC_SECRET")?;
    cfg.patreon_secret = secret("CASTWRIGHT_RELAY_PATREON_SECRET")?;
    Ok((listen, cfg))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "castwright_relay=info".into()),
        )
        .init();
    if let Err(e) = run().await {
        eprintln!("castwright-relay: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let (listen, cfg) = config()?;
    let kofi = cfg.kofi_token.is_some();
    let bmac = cfg.bmac_secret.is_some();
    let patreon = cfg.patreon_secret.is_some();
    let data = cfg.data_dir.clone();
    let relay = Relay::open(cfg)
        .map_err(|e| format!("couldn't open the queue in {}: {e}", data.display()))?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("couldn't listen on {listen}: {e}"))?;
    info!(%listen, data = %data.display(), kofi, bmac, patreon, held = relay.held(), "castwright-relay up");
    axum::serve(listener, relay.router())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| e.to_string())
}
