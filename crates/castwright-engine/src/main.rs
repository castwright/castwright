// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Castwright engine: a headless process that owns sources, scenes and outputs.
//! Every client — the control page, tablets, Stream Deck, obs-websocket tools — talks to it
//! over the API.

use std::net::SocketAddr;

use tracing::info;
use tracing_subscriber::EnvFilter;

/// Where the API listens unless `CASTWRIGHT_BIND` says otherwise. Loopback only by default.
const DEFAULT_BIND: &str = "127.0.0.1:4466";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let bind: SocketAddr = std::env::var("CASTWRIGHT_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(version = castwright_core::VERSION, %bind, "castwright engine listening");

    axum::serve(listener, castwright_api::router())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutting down");
        })
        .await?;
    Ok(())
}
