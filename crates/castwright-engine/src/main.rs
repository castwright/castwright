// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Castwright engine: a headless process that owns sources, scenes and outputs.
//! Every client — the control page, tablets, Stream Deck, obs-websocket tools — talks to it
//! over the API.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::Config;
use castwright_engine::stats::Sampler;
use castwright_engine::supervisor::{Backoff, Supervisor};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Where the API listens unless `CASTWRIGHT_BIND` says otherwise. Loopback only by default.
const DEFAULT_BIND: &str = "127.0.0.1:4466";
/// How often the supervisor polls its units.
const TICK: Duration = Duration::from_millis(250);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = match std::env::var("CASTWRIGHT_CONFIG") {
        Ok(path) => {
            let c = Config::load(path.as_ref())?;
            info!(%path, sources = c.sources.len(), scenes = c.scenes.len(), "config loaded");
            c
        }
        Err(_) => Config::new(),
    };

    let supervisor = Arc::new(Mutex::new(Supervisor::new(Backoff::default())));
    {
        let mut sup = supervisor.lock().unwrap();
        let now = Instant::now();
        for source in &config.sources {
            match source_unit(source) {
                Some(unit) => sup.add(source.id.as_str(), unit, now),
                None => {
                    warn!(source = %source.id, "this build can't run that source kind yet; skipping")
                }
            }
        }
    }

    let status = Arc::new(Mutex::new(serde_json::json!({ "units": {} })));
    {
        let (supervisor, status) = (supervisor.clone(), status.clone());
        tokio::spawn(async move {
            let mut sampler = Sampler::default();
            let mut interval = tokio::time::interval(TICK);
            loop {
                interval.tick().await;
                let now = Instant::now();
                let units = {
                    let mut sup = supervisor.lock().unwrap();
                    sup.tick(now);
                    sup.snapshot(now)
                };
                *status.lock().unwrap() =
                    serde_json::json!({ "units": units, "stats": sampler.sample(now) });
            }
        });
    }

    let bind: SocketAddr = std::env::var("CASTWRIGHT_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(version = castwright_core::VERSION, %bind, "castwright engine listening");

    let report = status.clone();
    axum::serve(
        listener,
        castwright_api::router_with_status(Arc::new(move || report.lock().unwrap().clone())),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
        info!("shutting down");
    })
    .await?;
    supervisor.lock().unwrap().stop_all();
    Ok(())
}

#[cfg(target_os = "linux")]
fn source_unit(
    source: &castwright_core::model::Source,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    use std::sync::OnceLock;

    use castwright_engine::tokens::FileTokenStore;
    use castwright_media::window_capture::TokenStore;

    /// Bridges the engine's on-disk store to the media layer's trait.
    struct Tokens(FileTokenStore);
    impl TokenStore for Tokens {
        fn load(&self, key: &str) -> Option<String> {
            self.0.load(key)
        }
        fn save(&self, key: &str, token: &str) {
            if let Err(e) = self.0.save(key, token) {
                warn!(
                    source = key,
                    "couldn't save the window-capture restore token: {e}"
                );
            }
        }
    }

    static CTX: OnceLock<castwright_media::Context> = OnceLock::new();
    let ctx = CTX.get_or_init(|| {
        let path = std::env::var_os("CASTWRIGHT_TOKENS")
            .map(std::path::PathBuf::from)
            .or_else(FileTokenStore::default_path)
            .unwrap_or_else(|| "restore-tokens.toml".into());
        info!(path = %path.display(), "window-capture restore tokens");
        let ctx = castwright_media::Context::detect();
        info!(helper = %castwright_media::browser::BrowserHost::default_program().display(), va = ctx.caps.va, "media");
        castwright_media::Context { tokens: Arc::new(Tokens(FileTokenStore::open(path))), ..ctx }
    });
    castwright_media::source_unit_in(source, ctx)
}

#[cfg(not(target_os = "linux"))]
fn source_unit(
    _source: &castwright_core::model::Source,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    None
}
