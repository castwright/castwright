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
/// Where the obs-websocket subset listens unless `CASTWRIGHT_OBS_BIND` says otherwise: OBS's
/// own port, so tools built for OBS find it. `CASTWRIGHT_OBS_BIND=off` turns it off.
const DEFAULT_OBS_BIND: &str = "127.0.0.1:4455";
/// How often the supervisor polls its units.
const TICK: Duration = Duration::from_millis(250);

fn main() {
    // Display, not the Debug that returning the error from `main` prints: Debug forms can
    // carry inputs (a config with browser-source tokens).
    if let Err(e) = run_cli() {
        eprintln!("castwright-engine: {e}");
        std::process::exit(1);
    }
}

fn run_cli() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything reads the environment or a keyring: packaging checks run this.
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("castwright-engine {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Before any thread exists, or arenas made before it stay uncapped (#530).
    let malloc = castwright_engine::malloc::Tuning::from_env();
    castwright_engine::malloc::cap_arenas(&malloc);
    // Before any thread exists: the environment is set here and only read afterwards.
    #[cfg(all(media, target_os = "macos"))]
    use_bundled_gstreamer();
    #[cfg(all(media, target_os = "linux"))]
    use_packaged_plugins();
    // Where platform sign-ins live (#276), settled before anything reads one.
    castwright_engine::secrets::use_sign_ins(castwright_engine::secrets::SignIns::from_env()?);
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["set-stream-key", account] => return set_stream_key(account),
        ["set-radio-password", id] => return set_radio_password(id),
        ["youtube-login"] => return youtube_login(),
        ["youtube-status"] => return youtube_status(),
        ["youtube-device-client"] => return youtube_device_client(),
        ["twitch-login"] => return twitch_login(None),
        ["twitch-login", client_id] => return twitch_login(Some(client_id)),
        ["twitch-status"] => return twitch_status(),
        ["streamelements-login"] => return streamelements_login(None),
        ["streamelements-login", method] => return streamelements_login(Some(method)),
        ["streamlabs-login"] => return streamlabs_login(),
        ["relay-login"] => return relay_login(),
        ["patreon-login"] => return patreon_login(),
        ["soundcloud-login"] => return upload_login("soundcloud", None),
        ["soundcloud-login", port] => return upload_login("soundcloud", Some(port)),
        ["mixcloud-login"] => return upload_login("mixcloud", None),
        ["mixcloud-login", port] => return upload_login("mixcloud", Some(port)),
        ["control-url"] => return control_url(),
        ["overlay-token"] => return overlay_token(),
        ["auto-switch", "status"] => return auto_switch_cli("status", None),
        [
            "auto-switch",
            verb @ ("calibrate" | "forget"),
            position @ ("in" | "parked"),
        ] => {
            return auto_switch_cli(verb, Some(position));
        }
        ["import-obs", rest @ ..] => return castwright_engine::obs_import::run(rest),
        // Started by the engine itself, one per source: see castwright_media::host.
        #[cfg(all(media, any(target_os = "linux", target_os = "macos")))]
        ["source-host", ..] => std::process::exit(castwright_media::host::serve()),
        _ => {
            eprintln!(
                "usage: castwright-engine [set-stream-key <name> | set-radio-password <radio id> | youtube-login | youtube-device-client | youtube-status | twitch-login [<client-id>] | twitch-status | streamelements-login [jwt|oauth2|apikey] | streamlabs-login | relay-login | patreon-login | soundcloud-login [<port>] | mixcloud-login [<port>] | control-url | overlay-token | auto-switch status | auto-switch calibrate|forget in|parked | import-obs <collection.json> …]"
            );
            std::process::exit(2);
        }
    }
    // Hands the heap's free pages back to the OS while the engine runs (#530).
    let _trimmer = castwright_engine::malloc::start_trimmer(&malloc);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

/// Says once what `run_cli` did to glibc's malloc (#530).
fn log_malloc_tuning() {
    use castwright_engine::malloc;
    if !malloc::SUPPORTED {
        return;
    }
    let Some((t, capped)) = malloc::capped() else {
        return;
    };
    // 0 = not trimming.
    let trim_s = t.trim_every.map_or(0, |d| d.as_secs());
    match (t.arena_max, t.arena_note) {
        (Some(n), _) if *capped => info!(
            arena_max = n,
            trim_s,
            trim_above_mib = t.trim_above_mib,
            "malloc: arenas capped"
        ),
        (Some(n), _) => warn!(
            arena_max = n,
            ?trim_s,
            "malloc: glibc refused the arena cap"
        ),
        (None, note) => info!(
            arena_max = note.unwrap_or("unset"),
            trim_s, "malloc: arena cap left alone"
        ),
    }
}

/// A packaged macOS engine carries its own GStreamer beside it (#347):
/// `lib/` (GStreamer and what it links), `lib/gstreamer-1.0/` (the plugins) and
/// `libexec/gstreamer-1.0/gst-plugin-scanner`. When those are there, GStreamer looks only at
/// the bundle's plugins, never at a Homebrew or GStreamer.framework install on the same Mac,
/// and keeps its plugin registry in the engine's own cache. A build from source (no `lib/`
/// beside the binary) uses whatever GStreamer it was built against, as before.
#[cfg(all(media, target_os = "macos"))]
#[allow(unsafe_code)]
fn use_bundled_gstreamer() {
    let Some(dir) = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
    else {
        return;
    };
    let plugins = dir.join("lib").join("gstreamer-1.0");
    if !plugins.is_dir() {
        return;
    }
    let scanner = dir
        .join("libexec")
        .join("gstreamer-1.0")
        .join("gst-plugin-scanner");
    // One registry per architecture: the universal binary may run as either.
    let registry = dirs::cache_dir().map(|c| {
        c.join("castwright")
            .join(format!("gstreamer-registry-{}.bin", std::env::consts::ARCH))
    });
    if let Some(parent) = registry.as_deref().and_then(std::path::Path::parent) {
        let _ = std::fs::create_dir_all(parent);
    }
    // SAFETY: called from `run_cli` before the tokio runtime or any other thread starts, so
    // nothing reads the environment while it changes. Source hosts inherit it.
    unsafe {
        for key in ["GST_PLUGIN_SYSTEM_PATH_1_0", "GST_PLUGIN_SYSTEM_PATH"] {
            std::env::set_var(key, &plugins);
        }
        if scanner.is_file() {
            for key in ["GST_PLUGIN_SCANNER_1_0", "GST_PLUGIN_SCANNER"] {
                std::env::set_var(key, &scanner);
            }
        }
        if let Some(registry) = registry
            && std::env::var_os("GST_REGISTRY_1_0").is_none()
            && std::env::var_os("GST_REGISTRY").is_none()
        {
            std::env::set_var("GST_REGISTRY_1_0", &registry);
        }
    }
}

/// The .deb carries plugins Ubuntu doesn't package (RNNoise's `audiornnoise`, from
/// gst-plugins-rs) in `/usr/lib/castwright/gstreamer-1.0`, beside the engine's resolved path.
/// They're added to GStreamer's search path ahead of anything already set; the system
/// plugins still load as usual. A build from source has no such directory and changes nothing.
#[cfg(all(media, target_os = "linux"))]
#[allow(unsafe_code)]
fn use_packaged_plugins() {
    let Some(plugins) = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("gstreamer-1.0")))
        .filter(|d| d.is_dir())
    else {
        return;
    };
    // GST_PLUGIN_PATH_1_0 wins over GST_PLUGIN_PATH when set, so keep whichever is in use.
    let already = std::env::var_os("GST_PLUGIN_PATH_1_0")
        .or_else(|| std::env::var_os("GST_PLUGIN_PATH"))
        .filter(|p| !p.is_empty());
    let mut paths = vec![plugins];
    if let Some(already) = already {
        paths.extend(std::env::split_paths(&already));
    }
    let Ok(joined) = std::env::join_paths(paths) else {
        return;
    };
    // SAFETY: called from `run_cli` before the tokio runtime or any other thread starts, so
    // nothing reads the environment while it changes. Source hosts inherit it.
    unsafe {
        std::env::set_var("GST_PLUGIN_PATH_1_0", &joined);
    }
}

/// Names and roles for everything the API reports by id, from the config.
fn catalog(config: &Config) -> castwright_api::Catalog {
    use castwright_api::{CatalogUnit, Named};
    use castwright_core::model::OutputKind;
    let unit = |id: &str, name: &str, role| CatalogUnit {
        id: id.into(),
        name: name.into(),
        role,
    };
    let mut units = vec![
        unit("program", "Program", "core"),
        unit("mixer", "Audio mixer", "core"),
    ];
    units.extend(
        config
            .sources
            .iter()
            .map(|s| unit(s.id.as_str(), &s.name, "source")),
    );
    units.extend(config.encoders.iter().map(|e| {
        let id = e.id.as_str();
        unit(
            &format!("encoder:{id}"),
            &format!("{id} encoder"),
            "encoder",
        )
    }));
    units.extend(config.outputs.iter().filter(|o| o.enabled).map(|o| {
        let role = match o.kind {
            OutputKind::Recording { .. } => "recording",
            _ => "output",
        };
        unit(o.id.as_str(), &o.name, role)
    }));
    castwright_api::Catalog {
        plugin_sources: Vec::new(),
        scenes: config
            .scenes
            .iter()
            .map(|s| Named {
                id: s.id.as_str().into(),
                name: s.name.clone(),
            })
            .collect(),
        units,
    }
}

/// The YouTube destination whose broadcast `/stream-info` shows: the first with
/// `[output.youtube]`.
fn youtube_output(config: &Config) -> Option<(String, String)> {
    config
        .outputs
        .iter()
        .find_map(|o| match (&o.youtube, &o.kind) {
            (Some(_), castwright_core::model::OutputKind::Rtmp { stream_key_ref, .. }) => {
                Some((o.id.to_string(), stream_key_ref.clone()))
            }
            _ => None,
        })
}

/// The desk's per-profile dock layouts, for the API.
struct Layouts(castwright_engine::profiles::LayoutStore);
impl castwright_api::Layouts for Layouts {
    fn get(&self, profile: &str) -> Result<Option<serde_json::Value>, String> {
        self.0.get(profile)
    }
    fn put(&self, profile: &str, layout: serde_json::Value) -> Result<(), String> {
        self.0.put(profile, layout)
    }
}

fn api_token_path() -> std::path::PathBuf {
    std::env::var_os("CASTWRIGHT_API_TOKEN_FILE")
        .map(std::path::PathBuf::from)
        .or_else(castwright_engine::api_token::default_path)
        .unwrap_or_else(|| "api-token".into())
}

fn overlay_token_path() -> std::path::PathBuf {
    std::env::var_os("CASTWRIGHT_OVERLAY_TOKEN_FILE")
        .map(std::path::PathBuf::from)
        .or_else(castwright_engine::api_token::default_overlay_path)
        .unwrap_or_else(|| "overlay-token".into())
}

/// Where extra tokens with their own scopes live (#233): `CASTWRIGHT_TOKENS_FILE`, or
/// `tokens.json` beside the API token. Ids, scopes and hashes only, never a secret.
fn tokens_path() -> std::path::PathBuf {
    std::env::var_os("CASTWRIGHT_TOKENS_FILE")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            castwright_engine::api_token::default_path()
                .and_then(|p| p.parent().map(|d| d.join("tokens.json")))
        })
        .unwrap_or_else(|| "tokens.json".into())
}

/// Where `providers.set` keeps its slots (#238): beside `tokens.json`.
fn providers_path() -> std::path::PathBuf {
    tokens_path().with_file_name("providers.json")
}

/// `castwright-engine overlay-token`: print the read-only token overlay pages and browser
/// sources use (`?token=…`). It reads stream events and on-air data, nothing else.
fn overlay_token() -> Result<(), Box<dyn std::error::Error>> {
    println!(
        "{}",
        castwright_engine::api_token::load_or_create_overlay(&overlay_token_path())?
    );
    Ok(())
}

/// Where stream events are kept: `CASTWRIGHT_STREAM_EVENTS_DIR`, or `stream-events` beside
/// the API token.
fn stream_events_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("CASTWRIGHT_STREAM_EVENTS_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            castwright_engine::api_token::default_path()
                .and_then(|p| p.parent().map(|d| d.join("stream-events")))
        })
}

/// `castwright-engine control-url`: print the control page's address with the API token in
/// its fragment, for a bookmark or a tablet. The fragment never leaves the browser.
fn control_url() -> Result<(), Box<dyn std::error::Error>> {
    let token = castwright_engine::api_token::load_or_create(&api_token_path())?;
    let bind: SocketAddr = std::env::var("CASTWRIGHT_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.into())
        .parse()?;
    let host = if bind.ip().is_unspecified() {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "localhost".into())
    } else {
        bind.ip().to_string()
    };
    println!("http://{host}:{}/#token={token}", bind.port());
    Ok(())
}

/// `castwright-engine auto-switch status | calibrate in|parked | forget in|parked`: auto
/// switching's calibration (#415), done by the running engine over its API. `calibrate`
/// saves what the watched source shows now as the arm's `in` or `parked` reference.
fn auto_switch_cli(verb: &str, position: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let token = castwright_engine::api_token::load_or_create(&api_token_path())?;
    let bind: SocketAddr = std::env::var("CASTWRIGHT_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.into())
        .parse()?;
    let port = bind.port();
    let host = if bind.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        bind.ip().to_string()
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let auth = format!("Bearer {token}");
    let resp = match position {
        None => agent
            .get(format!("http://{host}:{port}/auto-switch"))
            .header("Authorization", &auth)
            .call(),
        Some(p) => agent
            .post(format!("http://{host}:{port}/auto-switch/{verb}"))
            .header("Authorization", &auth)
            .send_json(serde_json::json!({ "position": p })),
    };
    let mut resp = resp.map_err(|e| format!("the engine isn't reachable at {host}:{port}: {e}"))?;
    let ok = resp.status().is_success();
    let body: serde_json::Value = resp.body_mut().read_json().unwrap_or_default();
    if !ok {
        return Err(body["error"]
            .as_str()
            .map_or_else(
                || format!("the engine said {}", resp.status()),
                str::to_string,
            )
            .into());
    }
    println!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

/// `castwright-engine set-stream-key <name>`: read a secret from stdin (one line, nothing echoed
/// back) and store it as `keyring:castwright/<name>`, ready for a destination's `stream_key_ref`
/// or an RTSP camera's `credentials_ref` (`user:password`).
fn set_stream_key(account: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        eprintln!(
            "Paste the stream key (or a camera's user:password) for `{account}` and press Enter (it won't be shown):"
        );
    }
    let key = if std::io::stdin().is_terminal() {
        rpassword_line()?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let key = key.trim();
    if key.is_empty() {
        return Err("no key given".into());
    }
    castwright_engine::secrets::store(account, key)?;
    eprintln!(
        "stored as \"keyring:castwright/{account}\": use it as a destination's stream_key_ref or an RTSP camera's credentials_ref"
    );
    Ok(())
}

/// `castwright-engine set-radio-password <id>`: read a radio output's source password from
/// stdin (one line, nothing echoed back) and store it as `keyring:<service>/radio-<id>`, under
/// the sign-in service, so it follows `CASTWRIGHT_KEYRING_SERVICE` (#857). Never prints it.
fn set_radio_password(id: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    let account = format!("radio-{id}");
    let raw = if std::io::stdin().is_terminal() {
        eprintln!(
            "Paste the source password for radio output `{id}` and press Enter (it won't be shown):"
        );
        rpassword_line()?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let password = raw.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        return Err("no password given".into());
    }
    castwright_engine::secrets::store_under_service(&account, password)?;
    eprintln!(
        "stored as {}: the radio output `{id}` reads it at its next start",
        castwright_engine::secrets::sign_in_ref(&account)
    );
    Ok(())
}

/// `castwright-engine youtube-login`: sign in to YouTube so going live can find or make the
/// broadcast (see [`castwright_engine::youtube`]). Asks for the OAuth client's id and secret
/// unless a sign-in is already stored (its client is reused); from a pipe, reads them as two
/// lines.
fn youtube_login() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    // A desk sign-in's limited-input client can't run this flow: ask for a desktop one.
    let stored = castwright_engine::youtube::stored_login_client()?.is_some();
    let client = if stored {
        None
    } else if std::io::stdin().is_terminal() {
        eprintln!(
            "OAuth client ID (a Google Cloud \"Desktop app\" client with the YouTube Data API enabled):"
        );
        let mut id = String::new();
        std::io::stdin().lock().read_line(&mut id)?;
        eprintln!("Client secret (it won't be shown):");
        let secret = rpassword_line()?;
        Some((id.trim().to_string(), secret.trim().to_string()))
    } else {
        let mut lines = std::io::stdin().lock().lines();
        let id = lines.next().transpose()?.unwrap_or_default();
        let secret = lines.next().transpose()?.unwrap_or_default();
        Some((id.trim().to_string(), secret.trim().to_string()))
    };
    if let Some((id, secret)) = &client
        && (id.is_empty() || secret.is_empty())
    {
        return Err("both the client ID and the client secret are needed".into());
    }
    castwright_engine::youtube::login(client)?;
    eprintln!("signed in — add `[output.youtube]` to the YouTube destination in the config");
    Ok(())
}

/// `castwright-engine soundcloud-login [<port>]` and `mixcloud-login [<port>]`: sign in for
/// uploading recordings after a stream (#858) and keep it in the keyring. Asks for the app's
/// client id and secret; from a pipe, reads them as two lines. Prints neither. The app's
/// redirect URI must be `http://127.0.0.1:<port>/callback` (8977 unless given).
fn upload_login(site: &str, port: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    let port = match port {
        Some(p) => p
            .parse::<u16>()
            .map_err(|_| format!("`{p}` isn't a port number"))?,
        None => castwright_engine::uploads::LOGIN_PORT,
    };
    let name = if site == "soundcloud" {
        "SoundCloud"
    } else {
        "Mixcloud"
    };
    let (id, secret) = if std::io::stdin().is_terminal() {
        eprintln!(
            "{name} app client ID (its redirect URI must be http://127.0.0.1:{port}/callback):"
        );
        let mut id = String::new();
        std::io::stdin().lock().read_line(&mut id)?;
        eprintln!("Client secret (it won't be shown):");
        (id, rpassword_line()?)
    } else {
        let mut lines = std::io::stdin().lock().lines();
        let id = lines.next().transpose()?.unwrap_or_default();
        let secret = lines.next().transpose()?.unwrap_or_default();
        (id, secret)
    };
    let (id, secret) = (id.trim(), secret.trim());
    if id.is_empty() || secret.is_empty() {
        return Err("both the client ID and the client secret are needed".into());
    }
    if site == "soundcloud" {
        castwright_engine::uploads::soundcloud_login(id, secret, port)?;
    } else {
        castwright_engine::uploads::mixcloud_login(id, secret, port)?;
    }
    eprintln!("signed in — add an [[upload]] with site = \"{site}\" to the config");
    Ok(())
}

/// `castwright-engine youtube-device-client`: store the "TVs and Limited Input devices" OAuth
/// client that signing in to YouTube from the desk uses (#272), as
/// `castwright/youtube-device-client` in the keyring. Asks for the id and secret; from a pipe,
/// reads them as two lines. Prints neither.
fn youtube_device_client() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    let (id, secret) = if std::io::stdin().is_terminal() {
        eprintln!(
            "OAuth client ID (a Google Cloud \"TVs and Limited Input devices\" client, in the project with the YouTube Data API enabled):"
        );
        let mut id = String::new();
        std::io::stdin().lock().read_line(&mut id)?;
        eprintln!("Client secret (it won't be shown):");
        (id, rpassword_line()?)
    } else {
        let mut lines = std::io::stdin().lock().lines();
        (
            lines.next().transpose()?.unwrap_or_default(),
            lines.next().transpose()?.unwrap_or_default(),
        )
    };
    let client = castwright_engine::youtube::Client {
        client_id: id.trim().to_string(),
        client_secret: secret.trim().to_string(),
    };
    if client.client_id.is_empty() || client.client_secret.is_empty() {
        return Err("both the client ID and the client secret are needed".into());
    }
    castwright_engine::youtube::store_device_client(&client)?;
    eprintln!(
        "stored as {} — the desk's YouTube Sign in uses it from now on",
        castwright_engine::secrets::sign_in_ref(castwright_engine::youtube::DEVICE_CLIENT_ACCOUNT)
    );
    Ok(())
}

/// `castwright-engine youtube-status`: who Castwright is signed in as, and for each
/// `[output.youtube]` destination in `CASTWRIGHT_CONFIG`, the broadcast the next go-live would
/// use. Changes nothing.
fn youtube_status() -> Result<(), Box<dyn std::error::Error>> {
    use castwright_core::model::OutputKind;
    let api = castwright_engine::youtube::Api::connect()?;
    println!("signed in to YouTube as: {}", api.channel()?);
    let path = std::env::var("CASTWRIGHT_CONFIG")
        .map_err(|_| "set CASTWRIGHT_CONFIG to check the config's YouTube destinations")?;
    let config = Config::load(path.as_ref())?;
    for o in config.outputs.iter().filter(|o| o.youtube.is_some()) {
        let OutputKind::Rtmp { stream_key_ref, .. } = &o.kind else {
            continue;
        };
        let line =
            castwright_engine::secrets::resolve(stream_key_ref).and_then(|key| api.inspect(&key));
        match line {
            Ok(Some(b)) => println!(
                "{}: would use the {} broadcast \"{}\" ({}){}",
                o.id,
                b.source,
                b.title,
                b.id,
                if b.auto_stop {
                    " — auto-stop is on in Studio"
                } else {
                    ""
                }
            ),
            Ok(None) => println!("{}: no broadcast waiting — going live creates one", o.id),
            Err(e) => println!("{}: {e}", o.id),
        }
    }
    Ok(())
}

/// `castwright-engine twitch-login [<client-id>]`: sign in to Twitch so Castwright can set the
/// stream's title, category and tags (see [`castwright_engine::twitch`]). The client id is a
/// "Public" app from the Twitch developer console; once signed in, it's remembered.
fn twitch_login(client_id: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let client_id = match client_id {
        Some(id) => id.trim().to_string(),
        None => castwright_engine::twitch::stored_client_id().ok_or(
            "give the Twitch app's client ID: `castwright-engine twitch-login <client-id>`",
        )?,
    };
    castwright_engine::twitch::login(&client_id)?;
    eprintln!("signed in to Twitch");
    Ok(())
}

/// `castwright-engine twitch-status`: who Castwright is signed in to Twitch as, and the
/// channel's title, category, tags and language now. Changes nothing.
fn twitch_status() -> Result<(), Box<dyn std::error::Error>> {
    let api = castwright_engine::twitch::Api::connect()?;
    println!("signed in to Twitch as: {}", api.login_name()?);
    let c = api.channel()?;
    println!("title:    {}", c.title);
    println!("category: {}", c.category);
    println!("tags:     {}", c.tags.join(", "));
    println!("language: {}", c.language);
    Ok(())
}

/// `castwright-engine streamelements-login [jwt|oauth2|apikey]`: store the StreamElements
/// token (#227) as `<service>/streamelements` in the keyring, under the sign-in service, so it
/// follows `CASTWRIGHT_KEYRING_SERVICE`. Reads it with echo off, or one line from a pipe; never
/// prints it. Without a method, a JWT is recognised and anything else is taken as OAuth2.
fn streamelements_login(method: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    use castwright_engine::streamelements as se;
    use std::io::{BufRead, IsTerminal};
    if let Some(m) = method
        && !se::METHODS.contains(&m)
    {
        return Err(format!("the method is jwt, oauth2 or apikey, not `{m}`").into());
    }
    let raw = if std::io::stdin().is_terminal() {
        eprintln!(
            "Paste the StreamElements JWT (dashboard → account → channels → show secrets) and press Enter (it won't be shown):"
        );
        rpassword_line()?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let token = se::Token::new(method, &raw)?;
    se::store_token(&token)?;
    eprintln!(
        "stored as {} ({}) — a running engine picks it up within a minute",
        castwright_engine::secrets::sign_in_ref(se::KEYRING_ACCOUNT),
        token.method
    );
    Ok(())
}

/// `castwright-engine streamlabs-login`: store the Streamlabs socket API token (#433) as
/// `<service>/streamlabs` in the keyring, under the sign-in service, so it follows
/// `CASTWRIGHT_KEYRING_SERVICE`. Reads it with echo off, or one line from a pipe; never prints it.
fn streamlabs_login() -> Result<(), Box<dyn std::error::Error>> {
    use castwright_engine::streamlabs as sl;
    use std::io::{BufRead, IsTerminal};
    let raw = if std::io::stdin().is_terminal() {
        eprintln!(
            "Paste the Streamlabs socket API token (dashboard → settings → API settings → API tokens) and press Enter (it won't be shown):"
        );
        rpassword_line()?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let token = sl::Token::new(&raw)?;
    sl::store_token(&token)?;
    eprintln!(
        "stored as {} — a running engine picks it up within a minute",
        castwright_engine::secrets::sign_in_ref(sl::KEYRING_ACCOUNT),
    );
    Ok(())
}

/// `castwright-engine relay-login`: store the castwright-relay engine token (#243) as
/// `<service>/relay` in the keyring, under the sign-in service. Reads it with echo off, or one
/// line from a pipe; never prints it.
fn relay_login() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    let raw = if std::io::stdin().is_terminal() {
        eprintln!(
            "Paste the relay's engine token (CASTWRIGHT_RELAY_ENGINE_TOKEN on the relay) and press Enter (it won't be shown):"
        );
        rpassword_line()?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    castwright_engine::relay::store_token(&raw)?;
    eprintln!(
        "stored as {} — a running engine picks it up within a minute",
        castwright_engine::secrets::sign_in_ref(castwright_engine::relay::KEYRING_ACCOUNT),
    );
    Ok(())
}

/// `castwright-engine patreon-login`: store a Patreon creator token (#689) as
/// `<service>/patreon` in the keyring, for the credits' patron roster. Asks for the access
/// token, then optionally the refresh token, client id and client secret (all from the client
/// page at patreon.com/portal/registration/register-clients), each with echo off; from a pipe,
/// one per line. Never prints any of them.
fn patreon_login() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, IsTerminal};
    let tty = std::io::stdin().is_terminal();
    let mut lines = std::io::stdin().lock().lines();
    let mut ask = |prompt: &str| -> std::io::Result<String> {
        if tty {
            eprintln!("{prompt}");
            rpassword_line()
        } else {
            Ok(lines.next().transpose()?.unwrap_or_default())
        }
    };
    let access = ask("Paste the Creator's Access Token and press Enter (it won't be shown):")?;
    let refresh = ask(
        "To refresh it when it expires, paste the Creator's Refresh Token (or just press Enter to skip):",
    )?;
    let (id, secret) = if refresh.trim().is_empty() {
        (String::new(), String::new())
    } else {
        (
            ask("Paste the Client ID:")?,
            ask("Paste the Client Secret (it won't be shown):")?,
        )
    };
    let c = castwright_engine::patreon::Credentials::new(&access, &refresh, &id, &secret)?;
    castwright_engine::patreon::store(&c)?;
    eprintln!(
        "stored as {}{} — a running engine picks it up within a minute",
        castwright_engine::secrets::sign_in_ref(castwright_engine::patreon::KEYRING_ACCOUNT),
        if c.refreshable() {
            " (refreshable)"
        } else {
            ""
        },
    );
    Ok(())
}

/// Read one line from the terminal with echo off (Unix and Windows consoles).
fn rpassword_line() -> std::io::Result<String> {
    rpassword::read_password()
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    log_malloc_tuning();

    let sign_ins = castwright_engine::secrets::sign_ins();
    if sign_ins.platforms_off {
        warn!(
            "Twitch, YouTube, StreamElements and Streamlabs are off (CASTWRIGHT_PLATFORMS=off): no sign-in is read or written"
        );
    } else if sign_ins.overridden() {
        warn!(service = %sign_ins.service, "platform sign-ins use another keyring service (CASTWRIGHT_KEYRING_SERVICE); the Twitch client ID comes only from the config");
    }

    // The config as written, for editing and saving back; the engine runs it with paths
    // resolved.
    let doc = match std::env::var("CASTWRIGHT_CONFIG") {
        Ok(path) => {
            let d = castwright_core::edit::Document::open(path.as_ref())?;
            let c = d.config();
            info!(%path, sources = c.sources.len(), scenes = c.scenes.len(), "config loaded");
            d
        }
        Err(_) => castwright_core::edit::Document::unsaved(Config::new()),
    };
    // The engine runs the active rig profile's view of the config; the others' sources,
    // scenes and destinations stay out of it until a switch.
    let config = doc.resolved().running();
    if let Some(p) = config.active() {
        info!(profile = %p.id, name = %p.name, "rig profile");
    }
    // Going live is offered when any profile has destinations, so a switch can bring them.
    #[cfg(media)]
    let any_outputs = !doc.config().outputs.is_empty();
    #[cfg(media)]
    check_compositor(&config)?;
    #[cfg(not(media))]
    drop(doc);
    #[cfg(media)]
    let current: Current = Arc::new(std::sync::RwLock::new(Arc::new(config.clone())));
    // Mixer changes go back into the show file (#606), shared with the editor so its saves
    // keep them.
    #[cfg(media)]
    let doc = Arc::new(Mutex::new(doc));
    #[cfg(media)]
    let mixer_saver = doc.lock().unwrap().path().map(|p| {
        castwright_engine::mixer_save::MixerSaver::spawn(
            p.to_path_buf(),
            castwright_engine::mixer_save::DEBOUNCE,
        )
    });
    #[cfg(media)]
    let mut program_control: Option<Arc<castwright_media::compositor::ProgramControl>> = None;

    let catalog = catalog(&config);

    // The data channel: what benchhud's feeds and API clients set, and what may go on air.
    let data = Arc::new(castwright_core::data::DataStore::new(
        castwright_core::data::Whitelist::from_config(&config.data),
    ));
    if let Some(base) = &config.data.benchhud {
        match castwright_engine::data_feed::spawn(base, data.clone()) {
            Ok(()) => {
                info!(topics = ?castwright_engine::data_feed::TOPICS, "reading benchhud's feeds")
            }
            Err(e) => warn!("not reading benchhud's feeds: {e}"),
        }
    }
    let _ = DATA.set(data.clone());
    let supervisor = Arc::new(Mutex::new(Supervisor::new(Backoff::default())));
    // Mic batteries and lost inputs on the strips (#611).
    #[cfg(media)]
    let mics = Arc::new(castwright_engine::mic_watch::MicWatch::default());
    // Talking into a muted mic (#874).
    #[cfg(media)]
    let muted_talking = Arc::new(castwright_engine::muted_talking::MutedTalking::default());
    #[allow(unused_mut)] // only the Linux build has a program compositor and mixer yet
    let mut program: Option<Arc<dyn castwright_api::Program>> = None;
    #[allow(unused_mut)] // set with the program compositor, on Linux
    let mut program_shm: Option<Arc<castwright_core::program_shm::ProgramShm>> = None;
    #[allow(unused_mut, unused_assignments)] // set unconditionally on Linux
    let mut audio: Option<Arc<dyn castwright_api::Audio>> = None;
    #[cfg(media)]
    let mut program_frames: Option<castwright_media::frames::Mailbox> = None;
    #[cfg(media)]
    let mix_control: Arc<castwright_media::mixer::MixerControl>;
    #[cfg(media)]
    let monitor_device = MonitorDevice::default();
    #[allow(unused_mut)] // only the Linux build has a compositor to show and hide items in
    let mut scene_items: Option<Arc<dyn castwright_api::SceneItems>> = None;
    {
        let mut sup = supervisor.lock().unwrap();
        let now = Instant::now();
        for source in &config.sources {
            match source_unit(source) {
                Some(unit) => add_source(&mut sup, source, unit, now),
                None => {
                    warn!(source = %source.id, "this build can't run that source kind yet; skipping")
                }
            }
        }
        #[cfg(media)]
        let mix = {
            let (unit, api, mix) = mixer_unit(
                &config,
                current.clone(),
                supervisor.clone(),
                monitor_device.clone(),
                mixer_saver.clone().map(|saver| Persist {
                    saver,
                    doc: doc.clone(),
                    current: current.clone(),
                }),
                mics.clone(),
                muted_talking.clone(),
            );
            sup.add("mixer", unit, now);
            sync_bus_outputs(&mut sup, &Config::new(), &config, now);
            sync_guest_output(&mut sup, &Config::new(), &config, now);
            set_monitor_output(
                &mut sup,
                &monitor_device,
                config.audio.monitor.device.clone(),
                now,
            );
            audio = Some(api);
            mix_control = mix.clone();
            mix
        };
        #[cfg(media)]
        if let Some(scene) = config.starting_scene() {
            info!(scene = %scene.id, layers = config.layers(&scene.id).len(), "program scene");
            match program_unit(&config, &scene.id) {
                Ok((unit, switch, control, still, shm)) => {
                    sup.add("program", unit, now);
                    program = Some(switch);
                    program_shm = Some(shm);
                    program_frames = Some(still);
                    scene_items = Some(Arc::new(Items {
                        current: current.clone(),
                        control: control.clone(),
                    }));
                    tokio::spawn(follow_program(current.clone(), control.clone(), mix));
                    program_control = Some(control);
                }
                Err(e) => warn!("no program compositor: {e}"),
            }
        }
    }

    // A YouTube title change made before there's a broadcast, for going live to apply.
    let youtube_pending = castwright_engine::stream_info::PendingYouTube::default();
    // The stream info platforms; the YouTube destination they show follows the profile.
    let platforms = Arc::new(
        castwright_engine::stream_info::Platforms::new(youtube_output(&config))
            .with_presets(config.presets.clone(), Some(data.clone()))
            .with_youtube_pending(youtube_pending.clone())
            .with_platforms_off(sign_ins.platforms_off),
    );
    // Sign-ins started from the desk (#270). The client ID is the config's or the stored one.
    // YouTube's limited-input client is the config's `[youtube]` one or the keyring's (#272).
    let accounts = Arc::new(
        castwright_engine::accounts::Accounts::new(platforms.clone(), &config.extra)
            .with_platforms_off(sign_ins.platforms_off),
    );
    // Every YouTube call counts against the day's quota, the live chat reader's too (#219).
    let (quota, problems) = castwright_engine::youtube_chat::Quota::from_extra(&config.extra);
    for p in problems {
        warn!("youtube: {p}");
    }
    castwright_engine::youtube_chat::share_ledger(
        castwright_engine::youtube_chat::Ledger::open_with(
            stream_events_dir().map(|d| d.with_file_name("youtube-quota.json")),
            &quota,
        ),
    );
    // `viewers.total` follows the platforms' viewer counts, whoever sets them (#220).
    castwright_engine::youtube_counts::keep_viewers_total(&data);
    // Where the engine's own platform clients record stream events, once the API is up.
    let events_api: Arc<std::sync::OnceLock<castwright_api::Api>> = Arc::default();
    // The first `[output.youtube]` destination's live chat reader, while live: YouTube polls
    // (#443) go in its chat.
    let youtube_chat: Arc<Mutex<Option<castwright_engine::youtube_chat::Reader>>> = Arc::default();
    // Radio outputs (#857): each starts and stops on its own, and `with_go_live` ones follow
    // Go Live too. They read the running config's `[[radio]]` each time one starts.
    #[cfg(media)]
    let radios = {
        let config = current.clone();
        Arc::new(castwright_engine::radio::Radios::with_keyring(
            Arc::new(move || config.read().unwrap().radios.clone()),
            Arc::new(castwright_engine::radio::ProgramFeed),
        ))
    };
    #[cfg(media)]
    let live_control: Option<Arc<LiveControl>> = any_outputs.then(|| {
        Arc::new(LiveControl {
            radios: radios.clone(),
            supervisor: supervisor.clone(),
            current: current.clone(),
            program: program_control.clone(),
            since: Mutex::default(),
            running: Arc::default(),
            youtube: Arc::default(),
            youtube_pending: youtube_pending.clone(),
            platforms: platforms.clone(),
            generation: Arc::default(),
            events_api: events_api.clone(),
            youtube_chat: youtube_chat.clone(),
            youtube_counts: Arc::default(),
            youtube_session: Arc::default(),
            data: data.clone(),
            mix: mix_control.clone(),
        })
    });
    // Clips around the markers (#687): cut from the recording outputs' files after a stream.
    #[cfg(media)]
    let clip_media = Arc::new(ClipMedia {
        current: current.clone(),
    });
    // The same folders, for the recording uploads (#858).
    #[cfg(media)]
    let upload_dirs = current.clone();
    #[cfg(media)]
    let live: Option<Arc<dyn castwright_api::Live>> = live_control
        .clone()
        .map(|l| l as Arc<dyn castwright_api::Live>);
    #[cfg(not(media))]
    let live: Option<Arc<dyn castwright_api::Live>> = None;
    // The desktop doesn't lock itself while live: nobody touches the mouse mid-repair.
    #[cfg(target_os = "linux")]
    if let Some(live) = live.clone() {
        use castwright_engine::screen_lock;
        tokio::spawn(async move {
            let mut lock = screen_lock::ScreenLock::new(screen_lock::ScreenSaver);
            let mut every = tokio::time::interval(screen_lock::EVERY);
            loop {
                every.tick().await;
                // Going live holds this lock for as long as it takes, so not on the runtime.
                let live = live.clone();
                let on = tokio::task::spawn_blocking(move || live.live_since().is_some());
                if let Ok(on) = on.await {
                    lock.tick(on).await;
                }
            }
        });
    }
    #[cfg(media)]
    let screenshots: Option<Arc<dyn castwright_api::Screenshots>> = Some(Arc::new(Stills {
        program: program_frames,
        current: current.clone(),
        control: program_control.clone(),
        scenes: castwright_media::scene_still::StillRenderer::new(),
    }));
    #[cfg(not(media))]
    let screenshots: Option<Arc<dyn castwright_api::Screenshots>> = None;
    // The compositor shows fallbacks for the sources the supervisor has as offline.
    #[cfg(media)]
    let (fallback_control, fallback_config) = (program_control.clone(), current.clone());
    #[cfg(media)]
    let battery_config = current.clone();
    #[cfg(media)]
    let talk_config = current.clone();
    #[cfg(media)]
    let talk_mix = mix_control.clone();
    #[cfg(all(media, target_os = "linux"))]
    let app_config = current.clone();
    #[cfg(media)]
    let editor: Option<Arc<dyn castwright_api::Editor>> = Some(Arc::new(Editor {
        doc,
        current,
        control: program_control,
        supervisor: supervisor.clone(),
        live: live_control,
        mix: mix_control,
        monitor_device,
        platforms: platforms.clone(),
    }));
    #[cfg(not(media))]
    let editor: Option<Arc<dyn castwright_api::Editor>> = None;

    // Sign in to Twitch now (off the async workers), so `status` says early whether stream
    // events can be read.
    if !sign_ins.platforms_off {
        let platforms = platforms.clone();
        tokio::task::spawn_blocking(move || {
            platforms.check_twitch_events();
            // Whether a YouTube sign-in is stored. Who it is waits for a go-live or someone
            // asking: nothing calls YouTube off air on its own.
            platforms.check_youtube_stored();
        });
    }
    let status = Arc::new(Mutex::new(serde_json::json!({ "units": {} })));
    // The Twitch EventSub client, once started (with the stream events store, below).
    let eventsub: Arc<std::sync::OnceLock<castwright_engine::eventsub::EventSub>> = Arc::default();
    // The StreamElements tips client (#227), once started (with the stream events store).
    let streamelements: Arc<
        std::sync::OnceLock<castwright_engine::streamelements::StreamElements>,
    > = Arc::default();
    // The Streamlabs tips client (#433), once started (with the stream events store).
    let streamlabs: Arc<std::sync::OnceLock<castwright_engine::streamlabs::Streamlabs>> =
        Arc::default();
    // The castwright-relay client (#243: Ko-fi), once started.
    let relay: Arc<std::sync::OnceLock<castwright_engine::relay::RelayClient>> = Arc::default();
    // The Patreon roster reader (#689), once started (with the stream events store).
    let patreon: Arc<std::sync::OnceLock<castwright_engine::patreon::PatreonRoster>> =
        Arc::default();
    // The Twitch counts reader (#218): viewers, subs and followers into the data channel.
    let twitch_counts = castwright_engine::twitch_counts::TwitchCounts::new();
    {
        let (supervisor, status) = (supervisor.clone(), status.clone());
        let platforms = platforms.clone();
        let eventsub = eventsub.clone();
        let streamelements = streamelements.clone();
        let streamlabs = streamlabs.clone();
        let relay = relay.clone();
        let patreon = patreon.clone();
        let twitch_counts = twitch_counts.clone();
        let accounts = accounts.clone();
        #[cfg(media)]
        let (mics, events_api) = (mics.clone(), events_api.clone());
        #[cfg(media)]
        let muted_talking = muted_talking.clone();

        tokio::spawn(async move {
            let mut sampler = Sampler::default();
            let mut interval = tokio::time::interval(TICK);
            // SRT cameras through their drop-outs: pinged while down (#436).
            #[cfg(media)]
            let mut dropouts = castwright_engine::dropouts::Watcher::default();
            loop {
                interval.tick().await;
                let now = Instant::now();
                let (units, transitions) = {
                    let mut sup = supervisor.lock().unwrap();
                    sup.tick(now);
                    (sup.snapshot(now), sup.take_transitions())
                };
                #[cfg(media)]
                if !transitions.is_empty() {
                    let config = fallback_config.read().unwrap().clone();
                    dropouts.handle(&transitions, &config);
                }
                #[cfg(not(media))]
                drop(transitions);
                // A mic lost or back (#611), once the API is there to say so.
                #[cfg(media)]
                if let Some(api) = events_api.get() {
                    let config = fallback_config.read().unwrap().clone();
                    let found = castwright_engine::mic_watch::mic_sources(&config);
                    let apps = castwright_engine::mic_watch::app_sources(&config);
                    castwright_engine::mic_watch::announce(
                        api,
                        mics.see_units(&found, &apps, &units),
                    );
                }
                // Sources that aren't live: the compositor shows their fallbacks.
                #[cfg(media)]
                if let Some(control) = &fallback_control {
                    let config = fallback_config.read().unwrap().clone();
                    control.set_offline(
                        units
                            .iter()
                            .filter(|(id, u)| {
                                !matches!(
                                    u.state,
                                    castwright_engine::supervisor::UnitState::Live { .. }
                                ) && config.sources.iter().any(|s| s.id.as_str() == *id)
                            })
                            .map(|(id, _)| id.clone())
                            .collect(),
                    );
                }
                let mut report =
                    serde_json::json!({ "units": units, "stats": sampler.sample(now) });
                // Strips someone's talking into muted (#874).
                #[cfg(media)]
                {
                    report["muted_talking"] = muted_talking.status_json();
                }
                // The Twitch sign-in: who, its scopes, what events can read (never waits on
                // Twitch), and a sign-in waiting for approval.
                report["platforms"] = serde_json::json!({ "twitch": platforms.twitch_status() });
                report["platforms"]["twitch"]["sign_in"] = accounts
                    .waiting_json("twitch")
                    .unwrap_or(serde_json::Value::Null);
                if let Some(client) = eventsub.get() {
                    report["platforms"]["twitch"]["eventsub"] = client.status_json();
                }
                // The YouTube sign-in (#272): the channel, its scopes, a waiting sign-in.
                report["platforms"]["youtube"] = platforms.youtube_status();
                if !platforms.off() {
                    report["platforms"]["twitch"]["counts"] = twitch_counts.status_json();
                    report["platforms"]["youtube"]["sign_in"] = accounts
                        .waiting_json("youtube")
                        .unwrap_or(serde_json::Value::Null);
                }
                // StreamElements tips (#227): its socket's state, for the desk's Accounts view.
                report["platforms"]["streamelements"] = match streamelements.get() {
                    Some(client) => client.status_json(),
                    None if platforms.off() => castwright_engine::streamelements::off_json(
                        castwright_engine::secrets::PLATFORMS_OFF,
                    ),
                    None => castwright_engine::streamelements::off_json(
                        "stream events are off on this engine",
                    ),
                };
                // Streamlabs tips (#433): the same, for its socket.
                report["platforms"]["streamlabs"] = match streamlabs.get() {
                    Some(client) => client.status_json(),
                    None if platforms.off() => castwright_engine::streamlabs::off_json(
                        castwright_engine::secrets::PLATFORMS_OFF,
                    ),
                    None => castwright_engine::streamlabs::off_json(
                        "stream events are off on this engine",
                    ),
                };
                // Tips through castwright-relay (#243).
                report["platforms"]["relay"] = match relay.get() {
                    Some(client) => client.status_json(),
                    None if platforms.off() => castwright_engine::relay::off_json(
                        castwright_engine::secrets::PLATFORMS_OFF,
                    ),
                    None => {
                        castwright_engine::relay::off_json("stream events are off on this engine")
                    }
                };
                // Every Patreon patron for the credits (#689).
                report["platforms"]["patreon"] = match patreon.get() {
                    Some(reader) => reader.status_json(),
                    None if platforms.off() => castwright_engine::patreon::off_json(
                        castwright_engine::secrets::PLATFORMS_OFF,
                    ),
                    None => {
                        castwright_engine::patreon::off_json("stream events are off on this engine")
                    }
                };
                *status.lock().unwrap() = report;
            }
        });
    }

    let bind: SocketAddr = std::env::var("CASTWRIGHT_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.into())
        .parse()?;
    let token_path = api_token_path();
    let token = castwright_engine::api_token::load_or_create(&token_path)
        .map_err(|e| format!("API token at {}: {e}", token_path.display()))?;
    let overlay_path = overlay_token_path();
    let overlay_token = castwright_engine::api_token::load_or_create_overlay(&overlay_path)
        .map_err(|e| format!("overlay token at {}: {e}", overlay_path.display()))?;
    // A store that can't open costs the stream events, not the stream.
    let stream_events = stream_events_dir().and_then(|dir| {
        match castwright_core::stream_events::Store::open(&dir) {
            Ok(store) => {
                let r = store.replay();
                info!(dir = %dir.display(), sessions = r.sessions, events = r.events, skipped_lines = r.skipped_lines, live = store.session().is_some(), "stream events");
                Some(Arc::new(std::sync::Mutex::new(store)))
            }
            Err(e) => {
                warn!("stream events are off: {e}");
                None
            }
        }
    });
    let events_on = stream_events.is_some();
    // The treat menu (#442): the booth edits it, castwright-relay serves it at /treats.
    let (treat_menu, warning) =
        castwright_api::treats::TreatMenu::open(tokens_path().with_file_name("treats-menu.json"));
    if let Some(w) = warning {
        warn!("treats: {w}");
    }
    // Treats waiting to be ordered (castwright/booth#93).
    let (treat_queue, warning) = castwright_core::treat_queue::TreatQueue::open(
        tokens_path().with_file_name("treat-queue.json"),
    );
    if let Some(w) = warning {
        warn!("treats: {w}");
    }
    // Goals (#224) live beside the stream events they count, in `goals.json`.
    let goals = stream_events_dir().filter(|_| events_on).map(|dir| {
        let (rates, problems) = castwright_core::goals::Rates::from_config(&config.extra);
        for p in problems {
            warn!("goals: {p}");
        }
        let (goals, warning) = castwright_core::goals::Goals::open(dir.join("goals.json"), rates);
        if let Some(w) = warning {
            warn!("goals: {w}");
        }
        Arc::new(std::sync::Mutex::new(goals))
    });
    // Viewer points (#684) keep their ledger beside the stream events that pay them. The
    // store opens whether `[points]` is on or not, so balances can be exported or imported
    // before it's turned on; off, nothing earns and no command answers.
    let points = stream_events_dir().filter(|_| events_on).and_then(|dir| {
        let (cfg, problems) = castwright_core::points::PointsConfig::from_config(&config.extra);
        for p in problems {
            warn!("points: {p}");
        }
        // `[goals.rates]` turn other currencies' Super Chats into dollars; goals warn about it.
        let (rates, _) = castwright_core::goals::Rates::from_config(&config.extra);
        let path = castwright_core::points::ledger_path(&dir);
        match castwright_core::points::Points::open(&path, cfg, rates) {
            Ok(p) => {
                let r = p.replay();
                info!(ledger = %path.display(), on = p.enabled(), entries = r.entries, wallets = r.wallets, skipped_lines = r.skipped_lines, "points");
                Some(Arc::new(std::sync::Mutex::new(p)))
            }
            Err(e) => {
                warn!("points are off: {e}");
                None
            }
        }
    });
    let points_on = points.as_ref().is_some_and(|p| p.lock().unwrap().enabled());
    // `[bench]` (#686): the meter commands, and "Will it live?" predictions paid in points.
    let (bench, problems) = castwright_core::bench::BenchConfig::from_config(&config.extra);
    for p in problems {
        warn!("bench: {p}");
    }
    // Predictions keep their state beside the points ledger, and their bets in it.
    let predictions = stream_events_dir()
        .zip(points.as_ref())
        .map(|(dir, points)| {
            let (p, warning) = castwright_core::predictions::Predictions::load(
                Some(castwright_core::predictions::state_path(&dir)),
                bench.prediction.clone(),
                &points.lock().unwrap(),
            );
            if let Some(w) = warning {
                warn!("predictions: {w}");
            }
            Arc::new(std::sync::Mutex::new(p))
        });
    let events_platforms = platforms.clone();
    let counts_platforms = platforms.clone();
    let poll_platforms = platforms.clone();
    let marker_platforms = platforms.clone();
    let raid_platform = platforms.clone();
    let ad_platforms = platforms.clone();
    // Stream markers (#687) live beside the stream events whose sessions they belong to, one
    // file per stream in `markers/`. A store that can't open costs markers, not the stream.
    let markers = stream_events_dir().filter(|_| events_on).and_then(|dir| {
        match castwright_core::markers::Store::open(dir.join("markers")) {
            Ok(store) => Some(Arc::new(std::sync::Mutex::new(store))),
            Err(e) => {
                warn!("markers are off: {e}");
                None
            }
        }
    });
    // `[dj]` (#685): now playing off the CDJs on DJ streams, `!id`, and the set's tracklist,
    // kept beside the stream events like the markers.
    let (dj, problems) = castwright_core::dj::DjConfig::from_config(&config.extra);
    for p in problems {
        warn!("dj: {p}");
    }
    let dj_tracklists = stream_events_dir().filter(|_| events_on).and_then(|dir| {
        match castwright_core::dj::Store::open(dir.join("tracklists")) {
            Ok(store) => Some(Arc::new(store)),
            Err(e) => {
                warn!("dj tracklists are off: {e}");
                None
            }
        }
    });
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let themes_dir = castwright_engine::themes::dir();
    // Plugins (#234): found and checked here, started by the plugin supervisor (#235) once
    // the API is up. A bad manifest or a bad `[plugins.*]`/`[providers]` entry is a
    // warning, never a failed start.
    let plugins = {
        let dir = castwright_engine::plugins::dir();
        let (registry, problems) =
            castwright_core::plugins::Registry::from_config(dir.clone(), &config.extra);
        for p in problems {
            warn!("plugins: {p}");
        }
        for p in registry.plugins() {
            match p.state {
                castwright_core::plugins::State::Invalid => {
                    warn!(plugin = %p.id, reason = p.reason.as_deref().unwrap_or(""), "plugin is invalid")
                }
                s => {
                    info!(plugin = %p.id, state = s.as_str(), reason = p.reason.as_deref().unwrap_or(""), "plugin found")
                }
            }
            for w in &p.warnings {
                warn!(plugin = %p.id, "{w}");
            }
        }
        if let Some(d) = &dir {
            info!(plugins = %d.display(), found = registry.plugins().len(), "plugins folder");
        }
        Arc::new(std::sync::Mutex::new(registry))
    };
    if let Some(d) = &themes_dir {
        info!(themes = %d.display(), "user themes folder");
    }
    info!(version = castwright_core::VERSION, %bind, token_file = %token_path.display(), "castwright engine listening (`castwright-engine control-url` prints the control page link)");

    #[cfg(media)]
    let talk_live = live.clone();
    let report = status.clone();
    let (api, problems) = castwright_api::Api::new(
        Arc::new(move || report.lock().unwrap().clone()),
        castwright_api::Controls {
            program,
            audio,
            live,
            screenshots,
            scene_items,
            editor,
            layouts: Some(Arc::new(Layouts(
                castwright_engine::profiles::LayoutStore::new(
                    castwright_engine::profiles::LayoutStore::default_dir(),
                ),
            ))),
            stream_info: Some(platforms),
            accounts: Some(accounts),
            data: Some(data.clone()),
            program_shm,
            token: Some(token),
            overlay_token: Some(overlay_token),
            rotate_overlay_token: Some(Arc::new(move || {
                castwright_engine::api_token::rotate_overlay(&overlay_path)
            })),
            stream_events,
            alerts: config.alerts.clone(),
            goals,
            markers,
            markers_config: config.markers.clone(),
            clips_config: config.clips.clone(),
            ads_config: config.ads.clone(),
            credits_config: config.credits.clone(),
            catalog,
            themes_dir,
            obs_probe: Some(Arc::new(castwright_engine::obs_import::SystemProbe)),
            obs_dirs: None,
            plugins: Some(plugins.clone()),
            points,
            bench,
            dj: dj.clone(),
            dj_tracklists,
            predictions,
            end_stream: config.end_stream.clone(),
        },
    )
    .with_tokens_file(tokens_path())
    .with_treat_menu(treat_menu.clone())
    .with_treat_queue(treat_queue)
    .with_providers_file(providers_path());
    for p in problems {
        warn!("providers: {p}");
    }
    let (api, problems) = api.with_plugins_file(tokens_path().with_file_name("plugins.json"));
    for p in problems {
        warn!("plugins: {p}");
    }
    let _ = events_api.set(api.clone());
    // Watch points: a minute's pay is due once a minute while live; checking every few
    // seconds keeps it close to the minute.
    if points_on {
        let api = api.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                every.tick().await;
                api.points_tick();
            }
        });
    }
    for p in castwright_core::recap::Rules::from_config(&config.extra)
        .1
        .into_iter()
        .chain(castwright_core::recap::VodRules::from_config(&config.extra).1)
    {
        warn!("{p}");
    }
    // Who chatted this stream (#688): the counts go to disk every 15 s when they changed,
    // never once per message. The first tick also hands points who chatted lately after a
    // restart mid-stream (#684).
    {
        let api = api.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(15));
            loop {
                every.tick().await;
                api.chatters_tick();
            }
        });
    }
    // Twitch ad breaks (#870): the countdown's end, the schedule on going live and every few
    // minutes while live, all off one clock that ticks each second.
    {
        let api = api.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(1));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                every.tick().await;
                api.ads_tick();
            }
        });
    }
    // Mic batteries (#611): read every 30 s, onto the strips, with an alert to swap one.
    #[cfg(media)]
    {
        let (api, mics) = (api.clone(), mics.clone());
        tokio::spawn(async move {
            let provider = castwright_engine::mic_watch::system_provider();
            let mut every = tokio::time::interval(castwright_engine::mic_watch::EVERY);
            loop {
                every.tick().await;
                let config = battery_config.read().unwrap().clone();
                let found = castwright_engine::mic_watch::mic_sources(&config);
                let notices = mics.read_batteries(provider.as_ref(), &found).await;
                castwright_engine::mic_watch::announce(&api, notices);
            }
        });
    }
    // Talking into a muted mic (#874): every strip's pre-mute level ten times a second, armed
    // while live or recording.
    #[cfg(media)]
    {
        use castwright_engine::muted_talking as mt;
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Live or recording, once a second. Going live holds the outputs' lock for as long as
        // it takes, so it's read off the runtime and never in the sampling loop.
        if let Some(live) = talk_live {
            let armed = armed.clone();
            tokio::spawn(async move {
                let mut every = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    every.tick().await;
                    let live = live.clone();
                    let on = tokio::task::spawn_blocking(move || {
                        live.live_since().is_some() || live.recording_since().is_some()
                    });
                    if let Ok(on) = on.await {
                        armed.store(on, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
        let (api, mix, data, muted) = (api.clone(), talk_mix, data.clone(), muted_talking.clone());
        tokio::spawn(async move {
            let start = Instant::now();
            // There from the start, so a deck key bound to it reads "not talking", not missing.
            let _ = data.set(mt::DATA_KEY, mt::data_value(&[]), mt::DATA_WRITER);
            let mut every = tokio::time::interval(mt::EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                every.tick().await;
                let (watched, cue) = {
                    let config = talk_config.read().unwrap();
                    (mt::watched(&config), config.audio.monitor.muted_talking_cue)
                };
                let levels: Vec<mt::Level> = mix
                    .take_pre_fader()
                    .into_iter()
                    .map(|l| mt::Level {
                        source: l.source,
                        peak_db: l.peak_db,
                        muted: l.muted,
                    })
                    .collect();
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default();
                let (notices, value) = muted.step(
                    &watched,
                    &levels,
                    armed.load(std::sync::atomic::Ordering::Relaxed),
                    start.elapsed(),
                    now_unix,
                );
                // The headphones only: muted, they don't get it.
                if cue && mt::raised_any(&notices) {
                    mix.cue(castwright_media::mixer::MONITOR_BUS);
                }
                castwright_engine::mic_watch::announce(&api, notices);
                if let Some(v) = value
                    && let Err(e) = data.set(mt::DATA_KEY, v, mt::DATA_WRITER)
                {
                    warn!("couldn't set {}: {e}", mt::DATA_KEY);
                }
            }
        });
    }
    // App strips (#481): their apps' streams linked to them as they come, and whether each
    // app plays, from PipeWire every second.
    #[cfg(all(media, target_os = "linux"))]
    {
        let (api, mics, config) = (api.clone(), mics.clone(), app_config);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(castwright_media::app_audio::EVERY);
            let failed = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
            loop {
                every.tick().await;
                let found = {
                    let config = config.read().unwrap();
                    castwright_engine::mic_watch::app_sources(&config)
                };
                if found.is_empty() {
                    continue;
                }
                let failed = failed.clone();
                let read = tokio::task::spawn_blocking(move || app_audio_links(&found, &failed));
                if let Ok(Some(playing)) = read.await {
                    castwright_engine::mic_watch::announce(&api, mics.see_apps(&playing));
                }
            }
        });
    }
    // Polls (#443): opened and closed on Twitch and YouTube from here; their counts come
    // back through EventSub, the YouTube live chat reader and the relayed chat.
    {
        let chat = youtube_chat.clone();
        api.set_poll_platforms(Arc::new(castwright_engine::polls::Backend::new(
            poll_platforms,
            Arc::new(move || chat.lock().unwrap().as_ref().and_then(|r| r.live_chat_id())),
        )));
    }
    // The CDJ listener (#685): idle until a DJ stream is on.
    if dj.enabled {
        tokio::spawn(castwright_engine::dj::run(api.clone(), dj));
    }
    // Stream markers (#687): Twitch's own beside ours.
    api.set_marker_platforms(marker_platforms);
    // End stream's raid step (#878): Twitch's Start a Raid.
    api.set_raid_platform(raid_platform);
    // Twitch ad breaks (#870): the schedule and snoozing, with the Twitch sign-in.
    if !sign_ins.platforms_off {
        api.set_ad_platforms(ad_platforms);
    }
    // Clips around those markers, from the recordings (#687).
    #[cfg(media)]
    api.set_clip_cutter(clip_media);
    // The recording to YouTube, SoundCloud and Mixcloud after a stream (#858): the queue is
    // kept beside the stream events, and looked at every minute for retries that are due.
    for p in castwright_core::uploads::destinations(&config.extra).1 {
        warn!("uploads: {p}");
    }
    #[cfg(media)]
    if let Some(queue_file) = stream_events_dir().map(|d| d.with_file_name("uploads.json")) {
        let dirs_from = upload_dirs;
        api.set_uploader(Arc::new(castwright_engine::uploads::EngineUploader {
            sites: castwright_engine::uploads::Sites::new(),
            dirs: Arc::new(move || recording_dirs(&dirs_from.read().unwrap())),
            queue_file,
            probe: Arc::new(|p| castwright_media::clips::probe(p).map(|p| p.duration_ms)),
            join: Arc::new(|files, out, audio_only, cut, stop| {
                castwright_media::uploads::join(files, out, audio_only, cut, stop)
            }),
        }));
        let api = api.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                every.tick().await;
                api.uploads_tick();
            }
        });
    }
    let _ = PLUGIN_URLS.set(api.plugin_urls());
    // Plugins run beside the engine on a supervisor of their own: one that hangs or dies
    // never touches program output.
    let plugin_cfg = castwright_engine::plugin_supervisor::Config::new(
        castwright_engine::plugin_supervisor::api_url(bind),
    );
    let plugin_logs = plugin_cfg.log_dir.clone();
    let plugin_supervisor =
        castwright_engine::plugin_supervisor::spawn(plugin_cfg, plugins, api.clone());
    api.set_plugin_control(Arc::new(
        castwright_engine::plugin_supervisor::Control::new(plugin_supervisor.clone(), plugin_logs),
    ));
    // Twitch events into the store: a task of its own that waits for a sign-in with the event
    // scopes, and whose drops and crashes never reach program output.
    let mut sessions = None;
    if events_on && !sign_ins.platforms_off {
        let recorder = api.clone();
        let counts = twitch_counts.clone();
        let client = castwright_engine::eventsub::EventSub::new();
        sessions = Some(client.sessions());
        let remover = api.clone();
        client.on_removal(Arc::new(move |r| {
            if let Err(err) = remover.remove_stream_events(&r) {
                tracing::debug!("Twitch removal not applied: {}", err.message);
            }
        }));
        let goals = api.clone();
        client.on_goals(Arc::new(move |u| goals.platform_goals(u)));
        let polls = api.clone();
        client.on_polls(Arc::new(move |u| polls.poll_update(&u)));
        let ads = api.clone();
        client.on_ad_breaks(Arc::new(move |b| ads.ad_break(b)));
        let raids = api.clone();
        client.on_raid_out(Arc::new(move |login| raids.raid_went(login)));
        client.spawn(
            castwright_engine::eventsub::Config::default(),
            events_platforms,
            Arc::new(move |e| {
                counts.on_event(&e);
                let kind = e.kind;
                if let Err(err) = recorder.record_stream_event(e) {
                    tracing::debug!(?kind, "Twitch event not recorded: {}", err.message);
                }
            }),
        );
        let _ = eventsub.set(client);
    }
    // StreamElements tips into the store (#227): a task of its own that waits for a token,
    // and whose drops and crashes never reach program output.
    if events_on && !sign_ins.platforms_off {
        let (cfg, problems) = castwright_engine::streamelements::Config::from_extra(&config.extra);
        for p in problems {
            warn!("streamelements: {p}");
        }
        let recorder = api.clone();
        let client = castwright_engine::streamelements::StreamElements::new();
        client.spawn(
            cfg,
            Arc::new(castwright_engine::streamelements::stored_token),
            Arc::new(move |e| {
                if let Err(err) = recorder.record_stream_event(e) {
                    tracing::debug!("StreamElements tip not recorded: {}", err.message);
                }
            }),
        );
        let _ = streamelements.set(client);
    }
    // Streamlabs tips into the store (#433), the same way: its own task, waiting for a token.
    if events_on && !sign_ins.platforms_off {
        let (cfg, problems) = castwright_engine::streamlabs::Config::from_extra(&config.extra);
        for p in problems {
            warn!("streamlabs: {p}");
        }
        let recorder = api.clone();
        let client = castwright_engine::streamlabs::Streamlabs::new();
        client.spawn(
            cfg,
            Arc::new(castwright_engine::streamlabs::stored_token),
            Arc::new(move |e| {
                if let Err(err) = recorder.record_stream_event(e) {
                    tracing::debug!("Streamlabs tip not recorded: {}", err.message);
                }
            }),
        );
        let _ = streamlabs.set(client);
    }
    // Ko-fi through castwright-relay (#243): the engine connects out and acks each event.
    if events_on && !sign_ins.platforms_off {
        let (mut cfg, problems) = castwright_engine::relay::Config::from_extra(&config.extra);
        for p in problems {
            warn!("relay: {p}");
        }
        cfg.menu = Some(treat_menu.subscribe());
        let recorder = api.clone();
        let client = castwright_engine::relay::RelayClient::new();
        client.spawn(
            cfg,
            Arc::new(castwright_engine::relay::stored_token),
            Arc::new(move |e, alert| {
                castwright_engine::relay::delivery(if alert {
                    recorder.record_stream_event(e)
                } else {
                    recorder.record_stream_event_quietly(e)
                })
            }),
        );
        let _ = relay.set(client);
    }
    // Every active Patreon patron, by tier, for the credits (#689).
    if events_on && !sign_ins.platforms_off {
        let (cfg, problems) = castwright_engine::patreon::Config::from_extra(&config.extra);
        for p in problems {
            warn!("patreon: {p}");
        }
        let credits = api.clone();
        let reader = castwright_engine::patreon::PatreonRoster::new();
        reader.spawn(
            cfg,
            Arc::new(castwright_engine::patreon::stored),
            Arc::new(castwright_engine::patreon::store),
            Arc::new(move |roster| credits.set_patrons(Some(roster))),
        );
        let _ = patreon.set(reader);
    }
    // Counts don't need the events store; with EventSub they also follow its events.
    if !sign_ins.platforms_off {
        twitch_counts.spawn(
            castwright_engine::twitch_counts::Config::default(),
            counts_platforms,
            data,
            sessions,
        );
    }
    if let Some(router) = obs_websocket(&api).await {
        tokio::spawn(router);
    }
    if config.auto_switch.is_some() || castwright_core::switch_rules::any_rules(&config) {
        start_auto_switch(&config, &api);
    }
    // Mevos' status over mDNS, then every camera's controls (#439, #444).
    castwright_engine::camera_controls::start_mevo();
    api.set_device_controls(Arc::new(castwright_engine::camera_controls::Cameras::new()));
    #[cfg(media)]
    api.set_radio(radios.clone());
    // Ctrl-C and SIGTERM both stop the engine the same way: units stop, and the program's
    // shared-memory file goes with the compositor (castwright/castwright#207).
    let stop = castwright_engine::shutdown::signal()?;
    let (stopping, stopped) = tokio::sync::oneshot::channel::<()>();
    // With each client's address: the program in shared memory is for loopback clients only.
    let serve = axum::serve(
        listener,
        api.router()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let by = stop.await;
        info!(by, "shutting down");
        let _ = stopping.send(());
    });
    // An open connection (a desk's `/ws`) would hold a graceful shutdown forever: give them
    // a moment, then stop the units anyway.
    tokio::select! {
        r = serve => r?,
        _ = async {
            if stopped.await.is_ok() {
                tokio::time::sleep(castwright_engine::shutdown::GRACE).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => warn!("connections still open after {:?}; stopping anyway", castwright_engine::shutdown::GRACE),
    }
    // Plugins first: `plugin.shutdown` goes out over their sockets, which this runtime
    // still serves while they get their grace period.
    tokio::task::block_in_place(|| {
        plugin_supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_all()
    });
    // A mixer change still waiting on its debounce goes into the show file now.
    #[cfg(media)]
    if let Some(saver) = &mixer_saver {
        saver.flush().await;
    }
    #[cfg(media)]
    tokio::task::block_in_place(|| radios.stop_all());
    supervisor.lock().unwrap().stop_all();
    Ok(())
}

/// The obs-websocket listener, ready to run — or `None` (and why, in the log) when it's off,
/// its port is taken (OBS itself is probably running), or it would be open to the network
/// without a password.
async fn obs_websocket(
    api: &castwright_api::Api,
) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
    let bind = std::env::var("CASTWRIGHT_OBS_BIND").unwrap_or_else(|_| DEFAULT_OBS_BIND.into());
    if bind == "off" {
        return None;
    }
    let bind: SocketAddr = match bind.parse() {
        Ok(b) => b,
        Err(e) => {
            warn!(%bind, "CASTWRIGHT_OBS_BIND isn't an address ({e}); obs-websocket is off");
            return None;
        }
    };
    let (password, from) = match castwright_engine::obs_password::resolve() {
        Ok(p) => p,
        Err(e) => {
            warn!("obs-websocket password: {e}; obs-websocket is off");
            return None;
        }
    };
    if password.is_none() && !bind.ip().is_loopback() {
        warn!(%bind, "obs-websocket has no password, so it stays off rather than open to the network");
        return None;
    }
    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            warn!(%bind, "obs-websocket can't listen ({e}) — is OBS running? It's off for now");
            return None;
        }
    };
    info!(%bind, auth = password.is_some(), password_from = %from, "obs-websocket listening");
    let router = api.obs_router(password);
    Some(async move {
        if let Err(e) = axum::serve(listener, router).await {
            warn!("obs-websocket stopped: {e}");
        }
    })
}

/// Whether VA-decoded frames go to the compositor as DMA-BUFs: only with VA and
/// `CASTWRIGHT_VA_DMABUF=1` (castwright/castwright#186).
#[cfg(media)]
fn va_dmabuf(caps: castwright_media::MediaCaps) -> bool {
    caps.va && castwright_media::env_opt_in("CASTWRIGHT_VA_DMABUF")
}

/// The engine's data channel, for data-bound sources: set once, before any source unit.
static DATA: std::sync::OnceLock<Arc<castwright_core::data::DataStore>> =
    std::sync::OnceLock::new();

/// Running plugins' `base_url`s, for browser sources at `plugin://` URLs (#239). Set once the
/// API exists; [`LatePluginUrls`] reads it on every resolve, so a source built before that
/// just fails its first start and retries.
static PLUGIN_URLS: std::sync::OnceLock<castwright_api::plugin_links::PluginUrls> =
    std::sync::OnceLock::new();

#[cfg_attr(not(media), allow(dead_code))]
struct LatePluginUrls;

impl castwright_core::plugin_url::BaseUrls for LatePluginUrls {
    fn base_url(&self, plugin: &str) -> Result<String, String> {
        match PLUGIN_URLS.get() {
            Some(urls) => urls.base_url(plugin),
            None => Err(format!(
                "plugin `{plugin}` isn't running (the engine is starting)"
            )),
        }
    }
}

/// One read of PipeWire for the app strips (#481): link each app's new streams to its
/// strip, and say whether each app plays, `(source id, playing)`. `None` when PipeWire can't be
/// read. A link that fails is logged once, not every second.
#[cfg(all(media, target_os = "linux"))]
fn app_audio_links(
    apps: &[castwright_engine::mic_watch::AppSource],
    failed: &Mutex<std::collections::BTreeSet<(u64, u64)>>,
) -> Option<Vec<(String, bool)>> {
    use castwright_media::app_audio;
    let dump = castwright_media::audio_devices::pw_dump()?;
    let wanted: Vec<(String, String)> =
        apps.iter().map(|a| (a.id.clone(), a.app.clone())).collect();
    let plan = app_audio::plan(&dump, &wanted);
    for (s, a) in plan.iter().zip(apps) {
        for &(out, input) in &s.links {
            match app_audio::link(out, input) {
                Ok(()) => {
                    failed.lock().unwrap().remove(&(out, input));
                    info!(source = %s.source, app = %a.app, out, input, "app audio linked");
                }
                Err(e) => {
                    if failed.lock().unwrap().insert((out, input)) {
                        warn!(source = %s.source, app = %a.app, "app audio not linked: {e}");
                    }
                }
            }
        }
    }
    Some(plan.into_iter().map(|s| (s.source, s.playing)).collect())
}

/// Supervise a source. An audio input backs off further when it keeps failing the same way
/// — a mic receiver with its transmitter off (castwright#500); cameras keep the quick retries.
fn add_source(
    sup: &mut Supervisor,
    source: &castwright_core::model::Source,
    unit: Box<dyn castwright_core::unit::Unit>,
    now: Instant,
) {
    use castwright_core::model::SourceKind;
    match source.kind {
        SourceKind::PipewireAudio { .. } => sup.add_patient(source.id.as_str(), unit, now),
        _ => sup.add(source.id.as_str(), unit, now),
    }
}

#[cfg(media)]
fn source_unit(
    source: &castwright_core::model::Source,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    let ctx = media_context();
    // VA-decoded frames reach the compositor in system memory (`vapostproc` downloads them)
    // unless CASTWRIGHT_VA_DMABUF=1: importing them as DMA-BUFs (458c3d0) is the one change
    // in common to three VCN hangs on the G11 that needed a reboot (castwright/castwright#186).
    // CASTWRIGHT_SOURCE_VA=off takes the sources off VA altogether.
    let ctx = castwright_media::Context {
        caps: castwright_media::source_caps(castwright_media::MediaCaps {
            dmabuf: va_dmabuf(ctx.caps),
            ..ctx.caps
        }),
        data: DATA.get().cloned(),
        plugin_urls: Some(Arc::new(LatePluginUrls)),
        ..ctx.clone()
    };
    // Source hosts need a frame transport (#353): Linux's and macOS's (#379). Elsewhere sources
    // run inside the engine, as with CASTWRIGHT_SOURCE_HOSTS=0.
    #[cfg(all(media, any(target_os = "linux", target_os = "macos")))]
    if source_hosts() && castwright_media::host::hostable(source) {
        match std::env::current_exe() {
            Ok(exe) => {
                return Some(castwright_engine::stuck_camera::explained(
                    source,
                    castwright_engine::missing_audio::explained(
                        source,
                        castwright_engine::camera_controls::with_controls(
                            source,
                            castwright_media::host::HostUnit::for_source(
                                source,
                                &ctx,
                                exe,
                                vec!["source-host".into()],
                            ),
                        ),
                    ),
                ));
            }
            Err(e) => warn!(
                source = source.id.as_str(),
                "can't find the engine binary to start a source host ({e}); running it in the engine"
            ),
        }
    }
    if source.video_delay_ms > 0 {
        warn!(
            source = source.id.as_str(),
            "video_delay_ms works only in a source host; this source runs in the engine, undelayed"
        );
    }
    castwright_media::source_unit_in(source, &ctx).map(|u| {
        castwright_engine::stuck_camera::explained(
            source,
            castwright_engine::missing_audio::explained(
                source,
                castwright_engine::camera_controls::with_controls(source, u),
            ),
        )
    })
}

/// Whether sources run in their own processes: yes, unless `CASTWRIGHT_SOURCE_HOSTS=0` keeps
/// them in the engine (for comparing, or debugging a source in one process).
#[cfg(all(media, any(target_os = "linux", target_os = "macos")))]
fn source_hosts() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("CASTWRIGHT_SOURCE_HOSTS").map_or(true, |v| v != "0");
        if !on {
            warn!("sources run inside the engine (CASTWRIGHT_SOURCE_HOSTS=0): one crashing takes the engine down");
        }
        on
    })
}

/// The program is drawn with wgpu, which needs a GPU adapter. With scenes to draw and no
/// adapter, the engine refuses to start: running with no program would only fail later, on air.
#[cfg(media)]
fn check_compositor(config: &Config) -> Result<(), String> {
    if config.scenes.is_empty() {
        return Ok(());
    }
    match castwright_media::wgpu_compositor::probe() {
        Ok((name, false)) => info!(adapter = %name, "program compositor: wgpu"),
        Ok((name, true)) => warn!(
            adapter = %name,
            "the wgpu compositor is on a software renderer; expect a low frame rate"
        ),
        Err(e) => {
            return Err(format!(
                "not starting: the program compositor needs a GPU adapter and found none ({e}). \
                 Install the GPU's Vulkan driver (on AMD and Intel, Mesa's `mesa-vulkan-drivers`), \
                 then start again"
            ));
        }
    }
    Ok(())
}

/// The engine's one media context: capabilities, restore tokens, browser host, frame registry.
#[cfg(media)]
fn media_context() -> &'static castwright_media::Context {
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
    CTX.get_or_init(|| {
        let path = std::env::var_os("CASTWRIGHT_TOKENS")
            .map(std::path::PathBuf::from)
            .or_else(FileTokenStore::default_path)
            .unwrap_or_else(|| "restore-tokens.toml".into());
        info!(path = %path.display(), "window-capture restore tokens");
        let ctx = castwright_media::Context::detect();
        info!(helper = %castwright_media::browser::BrowserHost::default_program().display(), va = ctx.caps.va, va_jpeg = ctx.caps.va_jpeg, va_dmabuf = va_dmabuf(ctx.caps), source_va = castwright_media::source_caps(ctx.caps).va, compositor_va = castwright_media::compositor_va(ctx.caps), "media");
        castwright_media::Context {
            tokens: Arc::new(Tokens(FileTokenStore::open(path))),
            browser_gpu: gpu_browser_host(),
            // RTSP cameras' logins, looked up like stream keys (#540).
            secrets: Some(Arc::new(castwright_engine::secrets::resolve)),
            ..ctx
        }
    })
}

/// The second browser helper, which paints on the GPU, for sources with `paint = "gpu"`
/// (castwright/castwright#431). Only where GPU paint can work: Linux, an X display (it goes
/// through X11; Xwayland on the bench), and not turned off with `CASTWRIGHT_BROWSER_GPU=0`.
/// It starts with the first source that uses it, so a config without one never runs it.
#[cfg(media)]
fn gpu_browser_host() -> Option<Arc<castwright_media::browser::BrowserHost>> {
    use castwright_media::browser::{self, BrowserHost};
    match browser::gpu_unavailable() {
        Some(why) => {
            info!("browser sources with paint = \"gpu\" paint on the CPU here: {why}");
            None
        }
        None => {
            info!(
                display = %std::env::var("DISPLAY").unwrap_or_default(),
                "browser sources with paint = \"gpu\" paint on the GPU, in a helper of their own"
            );
            Some(Arc::new(
                BrowserHost::new(BrowserHost::default_program()).with_gpu(true),
            ))
        }
    }
}

/// `#rrggbb` as 0–1 RGB.
#[cfg(media)]
fn rgb(hex: &str) -> Option<[f32; 3]> {
    castwright_core::model::parse_color(hex).map(|argb| {
        let ch = |shift: u32| ((argb >> shift) & 0xFF) as f32 / 255.0;
        [ch(16), ch(8), ch(0)]
    })
}

/// The filters only the wgpu compositor draws. With several of one kind, the first counts.
#[cfg(media)]
fn effects(filters: &[castwright_core::model::Filter]) -> castwright_media::compositor::Effects {
    use castwright_core::model::Filter;
    use castwright_media::compositor::{Effects, KeySettings};
    let mut e = Effects::default();
    for f in filters {
        match f {
            Filter::ChromaKey {
                color,
                similarity,
                smoothness,
                spill,
            } if e.key.is_none() => {
                e.key = Some(KeySettings {
                    color: rgb(color).unwrap_or([0.0, 1.0, 0.0]),
                    similarity: *similarity,
                    smoothness: *smoothness,
                    spill: *spill,
                })
            }
            Filter::Sharpen { amount } if e.sharpen <= 0.0 => e.sharpen = *amount,
            Filter::Lut { path, amount } if e.lut.is_none() => {
                e.lut = Some((path.clone(), *amount))
            }
            _ => {}
        }
    }
    e
}

/// A scene's layers for the compositor, hidden items included (dark until shown), each
/// tagged with the scene item it belongs to.
#[cfg(media)]
fn scene_layers(
    config: &Config,
    scene: &castwright_core::model::Id,
) -> castwright_media::compositor::SceneLayers {
    use castwright_core::model::{Filter, SourceKind};
    use castwright_media::compositor::{ColorAdjust, Placement, SceneLayers};
    let all = config.all_layers(scene);
    let items: Vec<usize> = all.iter().map(|l| l.top_item).collect();
    let mut hidden: Vec<usize> = all
        .iter()
        .filter(|l| !l.shown)
        .map(|l| l.top_item)
        .collect();
    hidden.dedup();
    let layers = all
        .into_iter()
        .map(|l| {
            let contain = l
                .item
                .transform
                .as_ref()
                .filter(|t| t.fit == castwright_core::model::Fit::Contain)
                .map(|t| t.anchor.fractions());
            let (x, y, width, height) = l
                .item
                .transform
                .as_ref()
                .map(|t| {
                    (
                        t.x.round() as i32,
                        t.y.round() as i32,
                        t.width.round() as i32,
                        t.height.round() as i32,
                    )
                })
                .unwrap_or((0, 0, 0, 0));
            Placement {
                source: l.source.id.as_str().into(),
                x,
                y,
                width,
                height,
                // A colour filter's opacity multiplies the item's own alpha.
                alpha: l
                    .item
                    .filters
                    .iter()
                    .fold(f64::from(l.item.alpha), |a, f| match f {
                        Filter::Color { opacity, .. } => a * f64::from(*opacity),
                        _ => a,
                    }),
                transparent: matches!(
                    l.source.kind,
                    SourceKind::Browser { .. }
                        | SourceKind::Image { .. }
                        | SourceKind::Color { .. }
                        | SourceKind::WindowCapture { .. }
                        | SourceKind::Text { .. }
                        | SourceKind::DataImage { .. }
                ),
                crop: [
                    l.item.crop.left,
                    l.item.crop.top,
                    l.item.crop.right,
                    l.item.crop.bottom,
                ],
                mask: l.item.filters.iter().find_map(|f| match f {
                    Filter::ImageMask { path } => Some(path.clone()),
                    _ => None,
                }),
                color: l.item.filters.iter().find_map(|f| match f {
                    Filter::Color {
                        multiply,
                        brightness,
                        contrast,
                        saturation,
                        ..
                    } => Some(ColorAdjust {
                        multiply: multiply
                            .as_deref()
                            .and_then(castwright_core::model::parse_color)
                            .map(|argb| {
                                let ch = |shift: u32| ((argb >> shift) & 0xFF) as f32 / 255.0;
                                [ch(16), ch(8), ch(0)]
                            })
                            .unwrap_or([1.0; 3]),
                        brightness: *brightness,
                        contrast: *contrast,
                        saturation: *saturation,
                    }),
                    _ => None,
                }),
                effects: effects(&l.item.filters),
                rotation: l.item.rotation,
                contain,
                fallback: layer_fallback(config, &l.source.id, l.item.fallback.as_ref()),
            }
        })
        .collect();
    SceneLayers {
        id: scene.as_str().into(),
        layers,
        items,
        hidden,
    }
}

/// What a layer shows while its source is offline: the item's fallback (or the source's), then
/// the fallbacks of fallback sources, in turn.
#[cfg(media)]
fn layer_fallback(
    config: &Config,
    source: &castwright_core::model::Id,
    item: Option<&castwright_core::model::Fallback>,
) -> Option<castwright_media::compositor::LayerFallback> {
    use castwright_core::model::FallbackTarget;
    use castwright_media::compositor::{FallbackShow, LayerFallback};
    let chain = config.fallback_chain(source, item);
    let first = chain.first()?;
    let secs =
        |s: f32| Duration::from_secs_f32(s.clamp(0.0, castwright_core::config::MAX_FALLBACK_S));
    Some(LayerFallback {
        chain: chain
            .iter()
            .filter_map(|f| {
                Some(match f.target()? {
                    FallbackTarget::Image(p) => FallbackShow::Image(p.to_path_buf()),
                    FallbackTarget::Color(c) => {
                        let argb = castwright_core::model::parse_color(c)?;
                        let [a, r, g, b] = argb.to_be_bytes();
                        FallbackShow::Color([r, g, b, a])
                    }
                    FallbackTarget::Source(id) => FallbackShow::Source(id.as_str().into()),
                })
            })
            .collect(),
        grace: secs(first.grace),
        fade: secs(first.fade),
    })
}

/// Keeps the browser helper told which pages are on program: those repaint at their rate, the
/// rest once a second. Also sets which sources the mixer hears. Both follow items shown or
/// hidden while running. Sends on every change, and everything every few seconds so a restarted
/// helper (whose pages open active) catches up.
#[cfg(media)]
async fn follow_program(
    current: Current,
    control: Arc<castwright_media::compositor::ProgramControl>,
    mix: Arc<castwright_media::mixer::MixerControl>,
) {
    const RESEND: Duration = Duration::from_secs(5);
    // Both helpers: each knows only its own pages and ignores the rest, and one that isn't
    // running ignores it all.
    let hosts: Vec<_> = std::iter::once(media_context().browser.clone())
        .chain(media_context().browser_gpu.clone())
        .collect();
    let mut sent: Vec<(String, bool)> = Vec::new();
    let mut last_full = Instant::now();
    let mut interval = tokio::time::interval(TICK);
    loop {
        interval.tick().await;
        let now = Instant::now();
        let config = current.read().unwrap().clone();
        let showing: Vec<castwright_core::model::Id> = control
            .showing(now)
            .into_iter()
            .map(castwright_core::model::Id::new)
            .collect();
        // Items shown or hidden while running count, as the compositor has them.
        let shown = |scene: &castwright_core::model::Id, item: usize| {
            control.item_shown(scene.as_str(), item)
        };
        // Audio: a source is heard while a scene showing it is on program (both, mid-fade).
        let heard: Vec<(&str, bool)> = config
            .audio_activity_with(&showing, &shown)
            .into_iter()
            .map(|(id, on)| (id.as_str(), on))
            .collect();
        mix.set_on_air(&heard);
        let pages: Vec<(String, bool)> = config
            .browser_activity_with(&showing, &shown)
            .into_iter()
            .map(|(id, on)| (id.as_str().to_string(), on))
            .collect();
        // Pages that ask to reload when their scene goes on program (#474): the off → on edge
        // against the last tick, never the 5 s resend. The page is told it's active first.
        let reload: Vec<String> = {
            let before: Vec<(castwright_core::model::Id, bool)> = sent
                .iter()
                .map(|(id, on)| (castwright_core::model::Id::new(id), *on))
                .collect();
            let now_ids: Vec<(castwright_core::model::Id, bool)> = pages
                .iter()
                .map(|(id, on)| (castwright_core::model::Id::new(id), *on))
                .collect();
            let b: Vec<_> = before.iter().map(|(id, on)| (id, *on)).collect();
            let n: Vec<_> = now_ids.iter().map(|(id, on)| (id, *on)).collect();
            config
                .browser_reloads(&b, &n)
                .into_iter()
                .map(|id| id.as_str().to_string())
                .collect()
        };
        let full = now.duration_since(last_full) >= RESEND;
        for (i, (id, on)) in pages.iter().enumerate() {
            let changed = sent.get(i).is_none_or(|(s, o)| s != id || o != on);
            if full || changed {
                for host in &hosts {
                    if let Err(e) = host.set_active(id, *on) {
                        tracing::debug!(page = %id, "set_active: {e}");
                    }
                }
            }
        }
        for id in &reload {
            tracing::info!(page = %id, "reloading: its scene went on program");
            for host in &hosts {
                if let Err(e) = host.reload(id) {
                    tracing::debug!(page = %id, "reload: {e}");
                }
            }
        }
        if full {
            last_full = now;
        }
        sent = pages;
    }
}

/// Auto switching (#415, #569): switch rules on a clock of their own (`after`,
/// `source-lost`), the arm watcher on a thread when there's an `[auto_switch]` detector, and
/// on Linux the KWin focus script's D-Bus calls.
#[cfg(media)]
fn start_auto_switch(config: &castwright_core::Config, api: &castwright_api::Api) {
    use castwright_engine::auto_switch::{Refs, Switcher};
    let detector = config.auto_switch.clone();
    let Some(dir) = Refs::default_dir() else {
        warn!("auto switch: no state folder for its references; off");
        return;
    };
    let stage = Arc::new(EngineStage {
        source: detector.as_ref().map(|d| d.source.to_string()),
        api: api.clone(),
        started_with: Arc::new(config.clone()),
    });
    let switcher = Arc::new(Switcher::new(detector, Refs::new(dir.clone()), stage));
    api.set_auto_switch(switcher.clone());
    if let Some(d) = switcher.detector() {
        info!(
            source = %d.source, refs = %dir.display(), "auto switch: watching the arm"
        );
        if !switcher.calibrated() {
            info!(
                "auto switch: not calibrated yet (need `in` and `parked` references that differ): `castwright-engine auto-switch calibrate in|parked`"
            );
        }
        let interval = Duration::from_millis(u64::from(d.interval_ms));
        let watcher = switcher.clone();
        let spawned = std::thread::Builder::new()
            .name("auto-switch".into())
            .spawn(move || {
                loop {
                    watcher.tick();
                    std::thread::sleep(interval);
                }
            });
        if let Err(e) = spawned {
            warn!("auto switch: the arm watcher didn't start: {e}");
        }
    }
    let clock = switcher.clone();
    let spawned = std::thread::Builder::new()
        .name("switch-rules".into())
        .spawn(move || {
            loop {
                clock.poll(std::time::Instant::now());
                std::thread::sleep(Duration::from_millis(500));
            }
        });
    if let Err(e) = spawned {
        warn!("auto switch: the rules clock didn't start: {e}");
    }
    info!("auto switch: switch rules on");
    #[cfg(target_os = "linux")]
    tokio::spawn(focus_bus::serve(switcher));
}

#[cfg(not(media))]
fn start_auto_switch(_: &castwright_core::Config, _: &castwright_api::Api) {
    warn!("auto switch: this build has no media plane to switch scenes in; off");
}

/// What auto switching sees and switches: the watched source's frames, program and unit
/// states through the API, and the config as the editor has it.
#[cfg(media)]
struct EngineStage {
    source: Option<String>,
    api: castwright_api::Api,
    /// The config the engine started with, for when there's no editable one.
    started_with: Arc<castwright_core::Config>,
}

#[cfg(media)]
impl castwright_engine::auto_switch::Stage for EngineStage {
    fn look(&self) -> Result<Vec<u8>, String> {
        use castwright_engine::auto_switch::LOOK;
        let source = self.source.as_deref().ok_or("no arm detector")?;
        let src = media_context()
            .frames
            .get(source)
            .ok_or("the source isn't running")?;
        castwright_media::screenshot::rgb(&src, LOOK.0, LOOK.1)
    }

    fn scene(&self) -> Option<String> {
        self.api.program_scene()
    }

    fn switch(
        &self,
        scene: &str,
        transition: castwright_core::switch_rules::TransitionSpec,
    ) -> Result<(), String> {
        self.api
            .switch_program_with(scene, transition)
            .map_err(|e| e.message)
    }

    fn config(&self) -> castwright_core::Config {
        self.api
            .config()
            .unwrap_or_else(|| (*self.started_with).clone())
    }

    fn source_down(&self, source: &str) -> Option<bool> {
        let state = self.api.unit_state(source)?;
        Some(matches!(state.as_str(), "stalled" | "offline" | "failed"))
    }
}

/// The KWin focus script's end (`packaging/linux/kwin/castwright-focus`): it calls
/// `Focus(resourceClass, desktopFileName)` on each window activation.
#[cfg(target_os = "linux")]
mod focus_bus {
    use std::sync::Arc;

    use castwright_engine::auto_switch::Switcher;
    use tracing::{info, warn};

    /// The bus name, object path and interface the KWin script calls.
    pub const NAME: &str = "io.github.castwright.AutoSwitch";
    pub const PATH: &str = "/AutoSwitch";

    struct Focus(Arc<Switcher>);

    #[zbus::interface(name = "io.github.castwright.AutoSwitch")]
    impl Focus {
        async fn focus(&self, resource_class: String, desktop_file: String) {
            let s = self.0.clone();
            let _ =
                tokio::task::spawn_blocking(move || s.focus(&resource_class, &desktop_file)).await;
        }
    }

    /// Owns [`NAME`] on the session bus for as long as the engine runs. No session bus, or
    /// another engine holding the name: the arm still works, focus doesn't.
    pub async fn serve(switcher: Arc<Switcher>) {
        let conn = zbus::connection::Builder::session()
            .name(NAME)
            .serve_at(PATH, Focus(switcher))
            .build()
            .await;
        match conn {
            Ok(conn) => {
                info!("auto switch: following window focus on D-Bus as {NAME}");
                std::future::pending::<()>().await;
                drop(conn);
            }
            Err(e) => warn!("auto switch: not following window focus: {e}"),
        }
    }
}

/// The program compositor, and the handle the API switches scenes with.
#[cfg(media)]
type ProgramParts = (
    Box<dyn castwright_core::unit::Unit>,
    Arc<dyn castwright_api::Program>,
    Arc<castwright_media::compositor::ProgramControl>,
    castwright_media::frames::Mailbox,
    Arc<castwright_core::program_shm::ProgramShm>,
);

/// Stills for obs-websocket's `GetSourceScreenshot`: a source's latest frame from the frame
/// registry, or the program's. And stills of any scene (#284), drawn apart from the program.
#[cfg(media)]
struct Stills {
    program: Option<castwright_media::frames::Mailbox>,
    current: Current,
    control: Option<Arc<castwright_media::compositor::ProgramControl>>,
    scenes: castwright_media::scene_still::StillRenderer,
}

#[cfg(media)]
impl castwright_api::Screenshots for Stills {
    fn screenshot(
        &self,
        source: &str,
        shot: castwright_api::Shot,
    ) -> Result<Vec<u8>, castwright_api::ScreenshotError> {
        use castwright_api::{ScreenshotError, ShotFormat};
        use castwright_media::frames::FrameSource;
        use castwright_media::screenshot::{ImageFormat, Shot, screenshot};

        let src = if source == castwright_api::PROGRAM {
            self.program.clone().map(FrameSource::Mailbox)
        } else {
            media_context().frames.get(source)
        };
        let src = src.ok_or(ScreenshotError::NoSuchSource)?;
        let shot = Shot {
            format: match shot.format {
                ShotFormat::Png => ImageFormat::Png,
                ShotFormat::Jpeg => ImageFormat::Jpeg,
            },
            width: shot.width,
            height: shot.height,
            quality: shot.quality,
        };
        screenshot(&src, shot).map_err(ScreenshotError::Failed)
    }

    fn size(&self, source: &str) -> Option<(u32, u32)> {
        let src = media_context().frames.get(source)?;
        castwright_media::screenshot::frame_size(&src)
    }

    fn scene_still(
        &self,
        scene: &str,
        shot: castwright_api::Shot,
    ) -> Result<castwright_api::SceneStill, castwright_api::ScreenshotError> {
        use castwright_api::{ScreenshotError, ShotFormat};
        use castwright_media::screenshot::{ImageFormat, Shot, encode_rgba};

        let config = self.current.read().unwrap().clone();
        let id = config
            .scenes
            .iter()
            .find(|s| s.id.as_str() == scene)
            .map(|s| s.id.clone())
            .ok_or(ScreenshotError::NoSuchSource)?;
        let mut layers = scene_layers(&config, &id);
        // Items shown or hidden on the running engine, as on program.
        if let Some(control) = &self.control {
            let mut items = layers.items.clone();
            items.dedup();
            let config_hidden = std::mem::take(&mut layers.hidden);
            layers.hidden = items
                .into_iter()
                .filter(|&i| {
                    !control
                        .item_shown(scene, i)
                        .unwrap_or(!config_hidden.contains(&i))
                })
                .collect();
        }
        let offline = self
            .control
            .as_ref()
            .map(|c| (*c.offline()).clone())
            .unwrap_or_default();
        let canvas = (config.canvas.width, config.canvas.height);
        let still = self
            .scenes
            .render(
                canvas,
                &layers,
                shot.width.unwrap_or(320),
                &*media_context().frames,
                &offline,
            )
            .map_err(ScreenshotError::Failed)?;
        let image = encode_rgba(
            still.rgba,
            still.width,
            still.height,
            Shot {
                format: match shot.format {
                    ShotFormat::Png => ImageFormat::Png,
                    ShotFormat::Jpeg => ImageFormat::Jpeg,
                },
                width: None,
                height: None,
                quality: shot.quality,
            },
        )
        .map_err(ScreenshotError::Failed)?;
        Ok(castwright_api::SceneStill {
            image,
            width: still.width,
            height: still.height,
            sources: still
                .sources
                .into_iter()
                .map(|(id, shown)| (id, shown.as_str()))
                .collect(),
        })
    }
}

/// The config the engine is running now: edits swap in a new one.
#[cfg(media)]
type Current = Arc<std::sync::RwLock<Arc<Config>>>;

/// Scene items for the API: each scene's own items from the current config, shown or hidden
/// on the running compositor.
#[cfg(media)]
struct Items {
    current: Current,
    control: Arc<castwright_media::compositor::ProgramControl>,
}

#[cfg(media)]
impl Items {
    /// A scene's items: index, source or nested scene id, name, and whether it's a scene.
    fn of(&self, scene: &str) -> Option<Vec<(usize, String, String, bool)>> {
        use castwright_core::model::ItemTarget;
        let config = self.current.read().unwrap().clone();
        let scene = config.scenes.iter().find(|s| s.id.as_str() == scene)?;
        Some(
            scene
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| match item.target()? {
                    ItemTarget::Source(id) => {
                        let name = config.source(id).map_or(id.as_str(), |s| &s.name);
                        Some((i, id.as_str().to_string(), name.to_string(), false))
                    }
                    ItemTarget::Scene(id) => {
                        let name = config.scene(id).map_or(id.as_str(), |s| &s.name);
                        Some((i, id.as_str().to_string(), name.to_string(), true))
                    }
                })
                .collect(),
        )
    }
}

#[cfg(media)]
impl castwright_api::SceneItems for Items {
    fn items(&self, scene: &str) -> Option<Vec<castwright_api::SceneItemInfo>> {
        let items = self.of(scene)?;
        Some(
            items
                .iter()
                .map(
                    |(i, source, name, is_scene)| castwright_api::SceneItemInfo {
                        id: *i as u32 + 1,
                        source: source.clone(),
                        name: name.clone(),
                        is_scene: *is_scene,
                        enabled: self.control.item_shown(scene, *i).unwrap_or(true),
                    },
                )
                .collect(),
        )
    }

    fn set_enabled(&self, scene: &str, id: u32, enabled: bool) -> Result<(), String> {
        let known = self
            .of(scene)
            .is_some_and(|items| items.iter().any(|(i, ..)| *i as u32 + 1 == id));
        if !known {
            return Err(format!("no item {id} in scene `{scene}`"));
        }
        self.control
            .set_item_shown(scene, id as usize - 1, enabled)?;
        info!(%scene, item = id, enabled, "scene item");
        Ok(())
    }
}

/// Live editing: the config document, and everything running from it. Each edit is tried on
/// the running engine before the document keeps it.
#[cfg(media)]
struct Editor {
    doc: Arc<Mutex<castwright_core::edit::Document>>,
    current: Current,
    control: Option<Arc<castwright_media::compositor::ProgramControl>>,
    supervisor: Arc<Mutex<Supervisor>>,
    /// Whether we're on air or recording: a profile switch waits for neither.
    live: Option<Arc<LiveControl>>,
    /// The mixer's strips follow the profile's audio sources.
    mix: Arc<castwright_media::mixer::MixerControl>,
    /// The device the monitor plays to now, the config's or the API's.
    monitor_device: MonitorDevice,
    /// Which YouTube destination stream info shows follows the profile too.
    platforms: Arc<castwright_engine::stream_info::Platforms>,
}

#[cfg(media)]
impl Editor {
    /// Bring the running engine in line with `next`: the compositor's scenes first (the one
    /// step that can refuse), then sources started, restarted or stopped.
    fn run(&self, next: &Config) -> Result<(), String> {
        use castwright_engine::profiles::{OnAir, check_switch, source_plan};
        use castwright_media::compositor::PadPlan;
        // What runs is the active profile's view of the document.
        let next = &next.running();
        let old = self.current.read().unwrap().clone();
        let on_air = self
            .live
            .as_ref()
            .map(|l| OnAir {
                live: l.since.lock().unwrap().is_some(),
                recording: l.running.lock().unwrap().record.is_some(),
            })
            .unwrap_or_default();
        check_switch(&old, next, on_air)?;
        let switching = old.active_profile != next.active_profile;
        if let Some(control) = &self.control {
            let scenes: Vec<_> = next
                .scenes
                .iter()
                .map(|s| scene_layers(next, &s.id))
                .collect();
            let plan = PadPlan::new(&scenes);
            let old_scenes: Vec<_> = old
                .scenes
                .iter()
                .map(|s| scene_layers(&old, &s.id))
                .collect();
            if switching {
                // The scene on program may be the old profile's: start on the new one's.
                let start = next
                    .starting_scene()
                    .ok_or("that profile has no scenes to put on program")?;
                control.replace_plan_at(plan, start.id.as_str())?;
            } else if plan != PadPlan::new(&old_scenes) {
                // An edit that leaves the scenes as they were (an event rule, a source's
                // settings) keeps the compositor as it is: a fade finishes and layers shown or
                // hidden from a deck stay that way.
                control.replace_plan(plan)?;
            }
        }
        let plan = source_plan(&old, next);
        // Audio sources added or removed join or leave the running mix; the strips that stay
        // play on, so an edit on air doesn't drop the stream's sound. A profile switch starts
        // the mixer afresh with the new profile's strips.
        let strips = mixer_strips(next);
        let strip_ids = |s: &[castwright_media::mixer::Strip]| {
            s.iter().map(|s| s.source.clone()).collect::<Vec<_>>()
        };
        let running: Vec<_> = self.mix.status().into_iter().map(|s| s.strip).collect();
        let strips_changed = strip_ids(&strips) != strip_ids(&running);
        let bus_ids = |c: &Config| {
            let guest = c
                .audio
                .guest
                .is_some()
                .then(|| castwright_core::model::Id::new(castwright_media::guest::GUEST_BUS));
            c.buses
                .iter()
                .map(|b| b.id.clone())
                .chain(guest)
                .collect::<Vec<_>>()
        };
        let buses_changed = bus_ids(&old) != bus_ids(next);
        let mut sup = self.supervisor.lock().unwrap();
        let now = Instant::now();
        for id in plan.restart.iter().chain(&plan.start) {
            let Some(source) = next.source(id) else {
                continue;
            };
            let restart = plan.restart.contains(id);
            if restart {
                sup.remove(id.as_str());
            }
            match source_unit(source) {
                Some(unit) => add_source(&mut sup, source, unit, now),
                None => warn!(source = %source.id, "this build can't run that source kind yet"),
            }
            info!(source = %source.id, "source {}", if restart { "restarted" } else { "added" });
        }
        for id in &plan.stop {
            sup.remove(id.as_str());
            info!(source = %id, "source removed");
        }
        // Camera controls alone changed: set them on the running camera (#439, #444).
        let cameras = castwright_engine::camera_controls::Cameras::new();
        for id in &plan.retune {
            if let (Some(before), Some(after)) = (old.source(id), next.source(id)) {
                cameras.retune_change(before, after);
            }
        }
        // Buses play to their devices on their own, so one coming or going never touches
        // the mix.
        sync_bus_outputs(&mut sup, &old, next, now);
        sync_guest_output(&mut sup, &old, next, now);
        // The guest send's level and mute, from a hand edit; its strips stay the operator's,
        // like every bus's sends.
        if let (Some(o), Some(n)) = (&old.audio.guest, &next.audio.guest)
            && (o.volume, o.mute) != (n.volume, n.mute)
            && let Err(e) = self.mix.set_bus(
                castwright_media::guest::GUEST_BUS,
                Some(n.volume),
                Some(n.mute),
            )
        {
            warn!("audio mixer: {e}");
        }
        // Program's master section changes in place, between two buffers.
        if old.audio.program != next.audio.program {
            self.mix.set_program(next.audio.program.clone());
            info!("program master section changed");
        }
        if old.audio.monitor.device != next.audio.monitor.device {
            set_monitor_output(
                &mut sup,
                &self.monitor_device,
                next.audio.monitor.device.clone(),
                now,
            );
        }
        if switching {
            // Strips and buses that stay keep their volume, mute, offset and sends.
            sup.remove("mixer");
            if let Err(e) = self.mix.replace_buses(bus_specs(next)) {
                warn!("audio mixer: {e}");
            }
            if let Err(e) = self.mix.replace_strips(strips) {
                warn!("audio mixer: {e}");
            }
            sup.add(
                "mixer",
                Box::new(castwright_media::mixer::MixerUnit::new(self.mix.clone())),
                now,
            );
            info!(strips = self.mix.status().len(), "audio mixer restarted");
        } else if strips_changed || buses_changed {
            // Buses first, so new strips find the buses they send to.
            if buses_changed && let Err(e) = self.mix.replace_buses(bus_specs(next)) {
                warn!("audio mixer: {e}");
            }
            match self.mix.replace_strips(strips) {
                Ok(()) => info!(
                    strips = self.mix.status().len(),
                    "audio mixer strips changed"
                ),
                Err(e) => warn!("audio mixer: {e}"),
            }
        }
        if switching {
            self.platforms.set_youtube_output(youtube_output(next));
            info!(
                profile = ?next.active_profile,
                started = plan.start.len(),
                stopped = plan.stop.len(),
                "rig profile switched"
            );
        }
        drop(sup);
        *self.current.write().unwrap() = Arc::new(next.clone());
        Ok(())
    }

    fn done(
        &self,
        r: Result<castwright_core::edit::Change, castwright_core::edit::EditError>,
    ) -> Result<castwright_core::edit::Change, String> {
        let change = r.map_err(|e| e.to_string())?;
        info!(seq = change.seq, kind = ?change.kind, "scene edit");
        if let Some(e) = &change.save_error {
            warn!("the edit applies but wasn't saved: {e}");
        }
        Ok(change)
    }
}

#[cfg(media)]
impl castwright_api::Editor for Editor {
    fn config(&self) -> Config {
        self.doc.lock().unwrap().config().clone()
    }
    fn state(&self) -> castwright_api::EditState {
        let d = self.doc.lock().unwrap();
        castwright_api::EditState {
            seq: d.seq(),
            can_undo: d.can_undo(),
            can_redo: d.can_redo(),
        }
    }
    fn apply(
        &self,
        op: castwright_core::edit::Op,
    ) -> Result<castwright_core::edit::Change, String> {
        let r = self.doc.lock().unwrap().apply_with(op, |c| self.run(c));
        self.done(r)
    }
    fn undo(&self) -> Result<castwright_core::edit::Change, String> {
        let r = self.doc.lock().unwrap().undo_with(|c| self.run(c));
        self.done(r)
    }
    fn redo(&self) -> Result<castwright_core::edit::Change, String> {
        let r = self.doc.lock().unwrap().redo_with(|c| self.run(c));
        self.done(r)
    }
    fn catalog(&self) -> Option<castwright_api::Catalog> {
        Some(catalog(&self.current.read().unwrap()))
    }
}

/// The program compositor holding every scene, `start` on program, and its switch for the API.
#[cfg(media)]
fn program_unit(
    config: &Config,
    start: &castwright_core::model::Id,
) -> Result<ProgramParts, String> {
    use castwright_media::compositor::{Canvas, ProgramControl, SceneLayers, Transition};
    use castwright_media::wgpu_compositor::WgpuCompositorUnit;

    /// The API's view of the compositor's scene switch.
    struct Switch(Arc<ProgramControl>);
    impl castwright_api::Program for Switch {
        fn scenes(&self) -> Vec<String> {
            self.0.scenes()
        }
        fn current(&self) -> String {
            self.0.current()
        }
        fn switch(
            &self,
            scene: &str,
            t: castwright_api::Transition,
        ) -> Result<(), castwright_api::SwitchError> {
            let t = match t {
                castwright_api::Transition::Cut => Transition::Cut,
                castwright_api::Transition::Fade { duration_ms } => {
                    Transition::Fade(Duration::from_millis(u64::from(duration_ms)))
                }
            };
            self.0
                .switch(scene, t)
                .map_err(|_| castwright_api::SwitchError::UnknownScene(scene.into()))?;
            info!(%scene, "program scene");
            Ok(())
        }
    }

    let ctx = media_context();
    let scenes: Vec<SceneLayers> = config
        .scenes
        .iter()
        .map(|s| scene_layers(config, &s.id))
        .collect();
    let c = &config.canvas;
    let canvas = Canvas {
        width: c.width,
        height: c.height,
        fps: c.fps,
    };
    let preview = std::env::var_os("CASTWRIGHT_PROGRAM_PREVIEW");
    // Every encoder's size, so the compositor scales on the GPU for the ones that differ.
    let sizes: Vec<(u32, u32)> = config
        .encoders
        .iter()
        .map(|e| (e.width, e.height))
        .collect();
    let mut unit = WgpuCompositorUnit::with_scenes(
        canvas,
        &scenes,
        start.as_str(),
        ctx.frames.clone(),
        ctx.program.clone(),
    )?;
    if let Some(png) = preview {
        unit = unit.preview_png(png);
    }
    // The program in shared memory for desks on this machine, while one leases it. Files a
    // killed or crashed engine left behind go first; a running engine's stay.
    let shm_dir = castwright_core::program_shm::ProgramShm::default_dir();
    for gone in castwright_core::program_shm::ProgramShm::sweep_stale(
        &shm_dir,
        castwright_core::program_shm::ProgramShm::pid_alive,
    ) {
        info!(file = %gone.display(), "removed a program file left by a stopped engine");
    }
    let shm = Arc::new(castwright_core::program_shm::ProgramShm::new(
        shm_dir, c.width, c.height, c.fps,
    ));
    // VA output frames only when the encoders are VA too, and not with
    // CASTWRIGHT_COMPOSITOR_VA=off (castwright/castwright#294, #186).
    let unit = unit
        .encode_sizes(sizes)
        .program_shm(shm.clone())
        .va_output(castwright_media::compositor_va(ctx.caps));
    let (control, still) = (unit.control(), unit.program());
    let unit: Box<dyn castwright_core::unit::Unit> = Box::new(unit);
    let switch: Arc<dyn castwright_api::Program> = Arc::new(Switch(control.clone()));
    Ok((unit, switch, control, still, shm))
}

#[cfg(not(media))]
fn source_unit(
    _source: &castwright_core::model::Source,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    None
}

/// The audio mixer: a strip for every source whose audio is used (mics, music, …), and its
/// control for the API.
#[cfg(media)]
fn mixer_unit(
    config: &Config,
    current: Current,
    supervisor: Arc<Mutex<Supervisor>>,
    monitor_device: MonitorDevice,
    persist: Option<Persist>,
    mics: Arc<castwright_engine::mic_watch::MicWatch>,
    muted_talking: Arc<castwright_engine::muted_talking::MutedTalking>,
) -> (
    Box<dyn castwright_core::unit::Unit>,
    Arc<dyn castwright_api::Audio>,
    Arc<castwright_media::mixer::MixerControl>,
) {
    use castwright_core::mixer_patch::Patch;
    use castwright_media::mixer::{MixerControl, MixerUnit};

    /// The API's view of the mixer, with the running config for the buses' names and devices.
    struct Mixer(
        Arc<MixerControl>,
        Current,
        Arc<Mutex<Supervisor>>,
        MonitorDevice,
        Option<Persist>,
        /// Batteries and lost inputs on the strips (#611).
        Arc<castwright_engine::mic_watch::MicWatch>,
        /// Strips someone's talking into muted (#874).
        Arc<castwright_engine::muted_talking::MutedTalking>,
    );
    impl Mixer {
        /// Keep runtime changes: in the show file, and in the engine's copies of it.
        fn keep(&self, patches: Vec<Patch>) {
            if let Some(p) = &self.4 {
                p.record(patches);
            }
        }
        fn strip(&self, source: &str) -> Result<castwright_api::StripInfo, String> {
            castwright_api::Audio::strips(self)
                .into_iter()
                .find(|s| s.source == source)
                .ok_or_else(|| format!("no audio strip `{source}`"))
        }
    }
    impl castwright_api::Audio for Mixer {
        fn strips(&self) -> Vec<castwright_api::StripInfo> {
            let config = self.1.read().unwrap().clone();
            self.0
                .status()
                .into_iter()
                .map(info)
                .map(|mut s| {
                    s.battery = self.5.battery(&s.source);
                    s.input = self.5.input(&s.source);
                    s.lost = self.5.lost(&s.source);
                    s.muted_talking = self
                        .6
                        .since(&s.source)
                        .map(|since_unix| castwright_api::StripMutedTalking { since_unix });
                    s.kind = config
                        .sources
                        .iter()
                        .find(|c| c.id.as_str() == s.source)
                        .and_then(|c| source_kind(&c.kind));
                    s
                })
                .collect()
        }
        fn set_bus(
            &self,
            bus: &str,
            c: castwright_api::BusChange,
        ) -> Result<castwright_api::BusInfo, String> {
            use castwright_media::{guest::GUEST_BUS, mixer::MONITOR_BUS};
            // The built-in buses have their own calls, scopes and places in the show file.
            if bus == MONITOR_BUS || bus == GUEST_BUS {
                return Err(format!("no bus `{bus}`; use audio.{bus}.set"));
            }
            self.0.set_bus(bus, c.volume, c.mute)?;
            let b = castwright_api::Audio::buses(self)
                .into_iter()
                .find(|b| b.id == bus)
                .ok_or_else(|| format!("no bus `{bus}`"))?;
            let mut keep = Vec::new();
            if c.volume.is_some() {
                keep.push(Patch::BusVolume {
                    bus: bus.into(),
                    volume: b.volume,
                });
            }
            if c.mute.is_some() {
                keep.push(Patch::BusMute {
                    bus: bus.into(),
                    mute: b.mute,
                });
            }
            self.keep(keep);
            Ok(b)
        }
        fn duck(
            &self,
            source: &str,
            enabled: Option<bool>,
        ) -> Result<castwright_api::StripInfo, String> {
            self.0.toggle_ducking(source, enabled)?;
            let s = self.strip(source)?;
            if let Some(d) = &s.ducking {
                self.keep(vec![Patch::DuckingEnabled {
                    source: source.into(),
                    enabled: d.enabled,
                }]);
            }
            Ok(s)
        }
        fn monitor(&self) -> Option<castwright_api::MonitorInfo> {
            use castwright_media::mixer::MONITOR_BUS;
            let b = self.0.buses().into_iter().find(|b| b.id == MONITOR_BUS)?;
            Some(castwright_api::MonitorInfo {
                device: self.3.lock().unwrap().clone(),
                volume: b.volume,
                mute: b.mute,
                peak_db: b
                    .peak_db
                    .is_finite()
                    .then_some((b.peak_db * 10.0).round() / 10.0),
            })
        }
        fn set_monitor(
            &self,
            c: castwright_api::MonitorChange,
        ) -> Result<castwright_api::MonitorInfo, String> {
            use castwright_media::mixer::MONITOR_BUS;
            if c.device
                .as_ref()
                .is_some_and(|d| d.as_deref().is_some_and(|d| d.trim().is_empty()))
            {
                return Err("an empty device; send null to play nowhere".into());
            }
            self.0.set_bus(MONITOR_BUS, c.volume, c.mute)?;
            if let Some(device) = c.device.clone() {
                let mut sup = self.2.lock().unwrap();
                set_monitor_output(&mut sup, &self.3, device, Instant::now());
            }
            let m = self.monitor().ok_or("no monitor bus")?;
            let mut keep = Vec::new();
            if c.device.is_some() {
                keep.push(Patch::MonitorDevice(m.device.clone()));
            }
            if c.volume.is_some() {
                keep.push(Patch::MonitorVolume(m.volume));
            }
            if c.mute.is_some() {
                keep.push(Patch::MonitorMute(m.mute));
            }
            self.keep(keep);
            Ok(m)
        }
        fn program(&self) -> Option<castwright_api::ProgramInfo> {
            Some(program_info(self.0.program()))
        }
        fn guest(&self) -> Option<castwright_api::GuestInfo> {
            use castwright_media::guest::{GUEST_BUS, GUEST_SOURCE_NODE};
            let b = self.0.buses().into_iter().find(|b| b.id == GUEST_BUS)?;
            Some(castwright_api::GuestInfo {
                device: cfg!(target_os = "linux").then(|| GUEST_SOURCE_NODE.to_string()),
                volume: b.volume,
                mute: b.mute,
                peak_db: b
                    .peak_db
                    .is_finite()
                    .then_some((b.peak_db * 10.0).round() / 10.0),
            })
        }
        fn set_guest(
            &self,
            c: castwright_api::GuestChange,
        ) -> Result<castwright_api::GuestInfo, String> {
            use castwright_media::guest::GUEST_BUS;
            if self.guest().is_none() {
                return Err("no guest send; add `[audio.guest]` to the show file".into());
            }
            self.0.set_bus(GUEST_BUS, c.volume, c.mute)?;
            let g = self.guest().ok_or("no guest send")?;
            let mut keep = Vec::new();
            if c.volume.is_some() {
                keep.push(Patch::GuestVolume(g.volume));
            }
            if c.mute.is_some() {
                keep.push(Patch::GuestMute(g.mute));
            }
            self.keep(keep);
            Ok(g)
        }
        fn set_program(
            &self,
            c: castwright_api::ProgramChange,
        ) -> Result<castwright_api::ProgramInfo, String> {
            let next = c.apply(self.0.program().settings);
            let status = self.0.set_program(next);
            // Saved to `[audio.program]`, like the faders (#606).
            self.keep(vec![Patch::Program(status.settings.clone())]);
            Ok(program_info(status))
        }
        fn set_monitor_mode(
            &self,
            source: &str,
            mode: castwright_core::audio::MonitorMode,
        ) -> Result<castwright_api::StripInfo, String> {
            self.0.set_monitor_mode(source, mode)?;
            let s = self.strip(source)?;
            self.keep(vec![Patch::MonitorMode {
                source: source.into(),
                mode: s.monitor,
            }]);
            Ok(s)
        }
        fn buses(&self) -> Vec<castwright_api::BusInfo> {
            let config = self.1.read().unwrap().clone();
            self.0
                .buses()
                .into_iter()
                .filter(|b| {
                    b.id != castwright_media::mixer::MONITOR_BUS
                        && b.id != castwright_media::guest::GUEST_BUS
                })
                .map(|b| {
                    let bus = config.buses.iter().find(|c| c.id.as_str() == b.id);
                    castwright_api::BusInfo {
                        name: bus.map(|c| c.name.clone()).unwrap_or_else(|| b.id.clone()),
                        device: bus.and_then(|c| c.device.clone()),
                        volume: b.volume,
                        mute: b.mute,
                        peak_db: b
                            .peak_db
                            .is_finite()
                            .then_some((b.peak_db * 10.0).round() / 10.0),
                        id: b.id,
                    }
                })
                .collect()
        }
        fn set(
            &self,
            source: &str,
            c: castwright_api::StripChange,
        ) -> Result<castwright_api::StripInfo, String> {
            // Check every send before changing anything.
            let sends = c.sends.unwrap_or_default();
            let buses = self.0.buses();
            if let Some(bus) = sends.keys().find(|b| !buses.iter().any(|x| &x.id == *b)) {
                return Err(format!("no bus `{bus}`"));
            }
            let (ducking, filters, filters_off) = (
                c.ducking.is_some(),
                c.filters.is_some(),
                c.filters_off.is_some(),
            );
            if let Some(d) = c.ducking {
                self.0.set_ducking(source, d)?;
            }
            if filters || filters_off {
                self.0.set_filters(source, c.filters, c.filters_off)?;
            }
            self.0.set(source, c.volume, c.mute, c.offset_ms)?;
            let sent: Vec<_> = sends.keys().cloned().collect();
            for (bus, point) in sends {
                self.0.set_send(source, &bus, point)?;
            }
            // What the mixer made of it (volume clamped, say) is what's kept.
            let s = self.strip(source)?;
            let id = || source.to_string();
            let mut keep = Vec::new();
            if c.volume.is_some() {
                keep.push(Patch::Volume {
                    source: id(),
                    volume: s.volume,
                });
            }
            if c.mute.is_some() {
                keep.push(Patch::Mute {
                    source: id(),
                    mute: s.mute,
                });
            }
            if c.offset_ms.is_some() {
                keep.push(Patch::OffsetMs {
                    source: id(),
                    offset_ms: s.offset_ms,
                });
            }
            for bus in sent {
                keep.push(Patch::Send {
                    point: s.sends.get(&bus).copied(),
                    bus,
                    source: id(),
                });
            }
            if ducking {
                keep.push(Patch::Ducking {
                    source: id(),
                    ducking: s.ducking.clone(),
                });
            }
            if filters {
                keep.push(Patch::Filters {
                    source: id(),
                    filters: s.filters.clone(),
                });
            }
            if filters_off {
                keep.push(Patch::FiltersOff {
                    source: id(),
                    filters: s.filters_off.clone(),
                });
            }
            self.keep(keep);
            Ok(s)
        }
        fn devices(&self) -> Vec<castwright_api::AudioDevice> {
            use castwright_media::audio_devices::DeviceKind;
            castwright_media::audio_devices::list()
                .into_iter()
                .map(|d| castwright_api::AudioDevice {
                    kind: match d.kind {
                        DeviceKind::System => "system",
                        DeviceKind::Input => "input",
                        DeviceKind::Output => "output",
                        DeviceKind::App => "app",
                    },
                    node: if d.app.is_some() {
                        String::new()
                    } else {
                        d.node
                    },
                    name: d.name,
                    default: d.default,
                    following: d.following,
                    streams: d.app.as_ref().map(|a| a.streams),
                    playing: d.app.as_ref().map(|a| a.playing),
                    app: d.app.map(|a| a.app),
                })
                .collect()
        }
    }
    fn program_info(p: castwright_media::mixer::ProgramStatus) -> castwright_api::ProgramInfo {
        let tenth = |v: f64| (v * 10.0).round() / 10.0;
        let reading = |v: f64| (p.running && v.is_finite()).then(|| tenth(v));
        let m = p.meter;
        castwright_api::ProgramInfo {
            limiter_on: p.settings.limiter_on(),
            momentary_lufs: reading(m.momentary_lufs),
            short_term_lufs: reading(m.short_term_lufs),
            true_peak_db: reading(m.true_peak_db),
            auto_gain_db: tenth(m.auto_gain_db),
            gain_applied_db: tenth(p.settings.gain_db + m.auto_gain_db),
            // + 0.0: a limiter at rest reads 0, not -0.
            limiter_db: tenth(m.limiter_db) + 0.0,
            settings: p.settings,
        }
    }
    fn info(s: castwright_media::mixer::StripStatus) -> castwright_api::StripInfo {
        let monitor = s.strip.monitor_mode();
        let channel = castwright_media::audio_channel(&s.strip.source);
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let buffered_ms = castwright_media::inter_audio::standing(&channel).map(ms);
        let trimmed_ms = castwright_media::inter_audio::trimmed(&channel).map(ms);
        castwright_api::StripInfo {
            buffered_ms,
            trimmed_ms,
            battery: None,
            input: None,
            lost: None,
            muted_talking: None,
            gate_open: s.gate_open,
            kind: None,
            source: s.strip.source,
            volume: s.strip.volume,
            mute: s.strip.mute,
            offset_ms: s.strip.offset_ms,
            peak_db: s
                .peak_db
                .is_finite()
                .then_some((s.peak_db * 10.0).round() / 10.0),
            ducking: s.strip.ducking,
            ducked_db: (s.ducked_db * 10.0).round() / 10.0,
            filters: s.strip.filters,
            filters_off: s.strip.filters_off,
            filters_dropped: s.filters_dropped,
            monitor,
            sends: s
                .strip
                .sends
                .into_iter()
                .filter(|(b, _)| b != castwright_media::mixer::MONITOR_BUS)
                .collect(),
        }
    }

    let strips = mixer_strips(config);
    info!(
        strips = strips.len(),
        buses = config.buses.len(),
        "audio mixer"
    );
    let control = Arc::new(
        MixerControl::new(strips)
            .with_buses(bus_specs(config))
            .with_program(config.audio.program.clone()),
    );
    (
        Box::new(MixerUnit::new(control.clone())),
        Arc::new(Mixer(
            control.clone(),
            current,
            supervisor,
            monitor_device,
            persist,
            mics,
            muted_talking,
        )),
        control,
    )
}

/// A source's `kind` as the show file writes it (`pipewire-audio`, `app-audio`, …).
#[cfg(media)]
fn source_kind(kind: &castwright_core::model::SourceKind) -> Option<String> {
    let v = serde_json::to_value(kind).ok()?;
    Some(v.get("kind")?.as_str()?.to_string())
}

/// The mixer's view of the config's buses, with the built-in guest send (when there is one)
/// and monitor last.
#[cfg(media)]
fn bus_specs(config: &Config) -> Vec<castwright_media::mixer::BusSpec> {
    use castwright_core::audio::MonitorMode;
    use castwright_media::guest::GUEST_BUS;
    use castwright_media::mixer::{BusSpec, MONITOR_BUS, SendPoint};
    let monitor = &config.audio.monitor;
    let guest = config.audio.guest.as_ref().map(|g| BusSpec {
        id: GUEST_BUS.into(),
        sends: g
            .sends
            .iter()
            .map(|(source, point)| (source.as_str().into(), *point))
            .collect(),
        volume: g.volume,
        mute: g.mute,
    });
    config
        .buses
        .iter()
        .map(|b| BusSpec {
            id: b.id.as_str().into(),
            sends: b
                .sends
                .iter()
                .map(|(source, point)| (source.as_str().into(), *point))
                .collect(),
            volume: b.volume,
            mute: b.mute,
        })
        .chain(guest)
        .chain(std::iter::once(BusSpec {
            id: MONITOR_BUS.into(),
            sends: monitor
                .modes
                .iter()
                .filter(|(_, m)| **m != MonitorMode::Off)
                .map(|(source, _)| (source.as_str().into(), SendPoint::Post))
                .collect(),
            volume: monitor.volume,
            mute: monitor.mute,
        }))
        .collect()
}

/// Where the mixer's runtime changes are kept (#606): the show file, through the saver, and
/// the editor's document and the running config, so an edit or a profile switch later
/// neither saves the old values back nor sees a changed source to restart.
#[cfg(media)]
#[derive(Clone)]
struct Persist {
    saver: castwright_engine::mixer_save::MixerSaver,
    doc: Arc<Mutex<castwright_core::edit::Document>>,
    current: Current,
}

#[cfg(media)]
impl Persist {
    fn record(&self, patches: Vec<castwright_core::mixer_patch::Patch>) {
        use castwright_core::mixer_patch::apply;
        if patches.is_empty() {
            return;
        }
        // The editor's order: the document, then the running config.
        let mut doc = self.doc.lock().unwrap();
        doc.patch(|c| apply(c, &patches));
        let mut current = self.current.write().unwrap();
        let mut running = (**current).clone();
        apply(&mut running, &patches);
        *current = Arc::new(running);
        drop(current);
        drop(doc);
        self.saver.record(patches);
    }
}

/// The device the monitor bus plays to right now: the config's, or one set over the API since.
#[cfg(media)]
type MonitorDevice = Arc<Mutex<Option<String>>>;

/// Play the monitor to `device` (or nowhere), restarting its output unit only if it changed.
/// The unit runs on its own: headphones unplugged fail it (and it retries), never the mix.
#[cfg(media)]
fn set_monitor_output(
    sup: &mut Supervisor,
    current: &MonitorDevice,
    device: Option<String>,
    now: Instant,
) {
    use castwright_media::mixer::MONITOR_BUS;
    let mut cur = current.lock().unwrap();
    if *cur == device {
        return;
    }
    let unit = bus_output_unit(&castwright_core::model::Id::new(MONITOR_BUS));
    if cur.is_some() {
        sup.remove(&unit);
    }
    if let Some(d) = &device {
        sup.add(
            unit,
            Box::new(castwright_media::mixer::bus_output(MONITOR_BUS, d)),
            now,
        );
        info!(device = %d, "monitor playing");
    } else {
        info!("monitor playing nowhere");
    }
    *cur = device;
}

/// The supervisor's name for the unit that plays bus `id` to its device.
#[cfg(media)]
fn bus_output_unit(id: &castwright_core::model::Id) -> String {
    format!("bus:{id}")
}

/// Start, restart or stop the units that play buses to their devices, from `old` to `next`.
/// Each runs on its own: a device that's unplugged fails (and retries) only its own unit.
#[cfg(media)]
fn sync_bus_outputs(sup: &mut Supervisor, old: &Config, next: &Config, now: Instant) {
    let device = |c: &Config, id: &castwright_core::model::Id| {
        c.buses
            .iter()
            .find(|b| &b.id == id)
            .and_then(|b| b.device.clone())
    };
    for b in &old.buses {
        if device(old, &b.id).is_some() && device(next, &b.id) != device(old, &b.id) {
            sup.remove(&bus_output_unit(&b.id));
            info!(bus = %b.id, "bus output stopped");
        }
    }
    for b in &next.buses {
        if let Some(d) = device(next, &b.id)
            && device(old, &b.id).as_ref() != Some(&d)
        {
            sup.add(
                bus_output_unit(&b.id),
                Box::new(castwright_media::mixer::bus_output(b.id.as_str(), &d)),
                now,
            );
            info!(bus = %b.id, device = %d, "bus output started");
        }
    }
}

/// Start or stop the guest send's unit, `bus:guest` (#484): its PipeWire mic and the player
/// that feeds it, as `[audio.guest]` comes or goes. Linux only; elsewhere the guest bus mixes
/// and meters with nowhere to play. Run on its own, so Discord or the mic going away never
/// touches the mix.
#[cfg(media)]
fn sync_guest_output(sup: &mut Supervisor, old: &Config, next: &Config, now: Instant) {
    use castwright_media::guest::{GUEST_BUS, GUEST_SINK_NODE, GUEST_SOURCE_NAME, GuestUnit};
    if !cfg!(target_os = "linux") {
        if old.audio.guest.is_none() && next.audio.guest.is_some() {
            info!("guest send mixing; no virtual mic off Linux");
        }
        return;
    }
    let unit = bus_output_unit(&castwright_core::model::Id::new(GUEST_BUS));
    match (old.audio.guest.is_some(), next.audio.guest.is_some()) {
        (false, true) => {
            sup.add(
                unit,
                Box::new(GuestUnit::new(
                    Box::new(castwright_media::guest::LoopbackMic::system()),
                    Box::new(castwright_media::mixer::bus_output(
                        GUEST_BUS,
                        GUEST_SINK_NODE,
                    )),
                )),
                now,
            );
            info!(mic = GUEST_SOURCE_NAME, "guest send started");
        }
        (true, false) => {
            sup.remove(&unit);
            info!("guest send stopped");
        }
        _ => {}
    }
}

/// A strip for every source whose audio is used: mics, music, audio-only files.
#[cfg(media)]
fn mixer_strips(config: &Config) -> Vec<castwright_media::mixer::Strip> {
    use castwright_core::model::{AudioPolicy, SourceKind};
    config
        .sources
        .iter()
        .filter(|s| s.audio == AudioPolicy::Use)
        .filter(|s| match &s.kind {
            SourceKind::PipewireAudio { .. }
            | SourceKind::AppAudio { .. }
            | SourceKind::AudioInput { .. } => true,
            SourceKind::Media { .. } => !s.kind.has_video(), // audio-only files; video files' audio comes later
            _ => false,
        })
        .map(|s| {
            let mut strip =
                castwright_media::mixer::Strip::new(s.id.as_str()).with_volume(s.volume);
            strip.mute = s.mute;
            strip.offset_ms = s.offset_ms;
            for b in &config.buses {
                if let Some(point) = b.sends.get(&s.id) {
                    strip = strip.with_send(b.id.as_str(), *point);
                }
            }
            if let Some(point) = config.audio.guest.as_ref().and_then(|g| g.sends.get(&s.id)) {
                strip = strip.with_send(castwright_media::guest::GUEST_BUS, *point);
            }
            if let Some(d) = config.audio.ducking.get(&s.id) {
                strip = strip.with_ducking(d.clone());
            }
            if let Some(f) = config.audio.filters.get(&s.id) {
                strip = strip.with_filters(f.clone());
            }
            if let Some(f) = config.audio.filters_off.get(&s.id) {
                strip.filters_off = f.clone();
            }
            if let Some(m) = config.audio.monitor.modes.get(&s.id) {
                strip = strip.with_monitor_mode(*m);
            }
            strip
        })
        .collect()
}

/// Cuts clips around stream markers (#687) from the recording outputs' files, with the
/// encoder the media context found (VA, VideoToolbox, else x264).
#[cfg(media)]
struct ClipMedia {
    current: Current,
}

#[cfg(media)]
impl castwright_core::clips::Renderer for ClipMedia {
    fn probe(&self, path: &std::path::Path) -> Result<castwright_core::clips::Probe, String> {
        castwright_media::clips::probe(path)
    }

    fn render(
        &self,
        job: &castwright_core::clips::RenderJob,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        castwright_media::clips::render(job, media_context().caps, stop)
    }

    fn render_with_progress(
        &self,
        job: &castwright_core::clips::RenderJob,
        stop: &dyn Fn() -> bool,
        progress: &dyn Fn(u64),
    ) -> Result<(), String> {
        castwright_media::clips::render_with_progress(job, media_context().caps, stop, progress)
    }
}

#[cfg(media)]
impl castwright_api::clips::ClipCutter for ClipMedia {
    /// Every recording output's folder, enabled or not: an output switched off since still
    /// holds the recordings it made.
    fn recording_dirs(&self) -> Vec<std::path::PathBuf> {
        recording_dirs(&self.current.read().unwrap())
    }

    fn canvas(&self) -> (u32, u32) {
        let c = self.current.read().unwrap();
        (c.canvas.width, c.canvas.height)
    }
}

/// Every recording output's folder, enabled or not: an output switched off since still holds
/// the recordings it made.
#[cfg(media)]
fn recording_dirs(config: &Config) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for o in &config.outputs {
        if let castwright_core::model::OutputKind::Recording { dir } = &o.kind
            && !dirs.contains(dir)
        {
            dirs.push(dir.clone());
        }
    }
    dirs
}

/// Going live and back: starts the encoders, destinations and recordings, and removes them
/// again. Nothing streams just because the engine started.
#[cfg(media)]
struct LiveControl {
    supervisor: Arc<Mutex<Supervisor>>,
    /// Radio outputs (#857): `with_go_live` ones start and stop with Go Live, on their own
    /// thread, so a radio never holds up or fails the video outputs.
    radios: Arc<castwright_engine::radio::Radios>,
    /// The running config, as edited and switched since: sources, destinations and keys.
    current: Current,
    /// Which scene is on program, for preflight.
    program: Option<Arc<castwright_media::compositor::ProgramControl>>,
    since: Mutex<Option<std::time::SystemTime>>,
    /// The outputs running for going live and for recording, and the encoders they share.
    running: Arc<Mutex<Running>>,
    /// The YouTube broadcasts this go-live uses, one per destination with `[output.youtube]`.
    youtube: Arc<Mutex<Vec<YouTubeLive>>>,
    /// A stream info change made before the broadcast existed: applied to the first
    /// `[output.youtube]` destination's broadcast when going live.
    youtube_pending: castwright_engine::stream_info::PendingYouTube,
    /// The platform sign-ins, for preflight's Twitch event check.
    platforms: Arc<castwright_engine::stream_info::Platforms>,
    /// Bumped on every off-air, so YouTube work for an earlier go-live stops touching state.
    generation: Arc<std::sync::atomic::AtomicU64>,
    /// Where YouTube live chat events are recorded.
    events_api: Arc<std::sync::OnceLock<castwright_api::Api>>,
    /// The first `[output.youtube]` destination's live chat reader, while live.
    youtube_chat: Arc<Mutex<Option<castwright_engine::youtube_chat::Reader>>>,
    /// The same broadcast's viewer and subscriber counts reader, while live (#220).
    youtube_counts: Arc<Mutex<Option<castwright_engine::youtube_counts::Reader>>>,
    /// The go-live's YouTube sign-in (#555): read from the keyring at go-live, with the stream
    /// keys, and used by everything YouTube until off air.
    youtube_session: Arc<Mutex<Option<Arc<castwright_engine::youtube_session::Session>>>>,
    /// The data channel, where the counts go.
    data: Arc<castwright_core::data::DataStore>,
    /// The mixer, for how long each mic has been silent (#423).
    mix: Arc<castwright_media::mixer::MixerControl>,
}

/// What going live and recording each started: their output units, and the encoders they use.
/// An encoder runs while anything uses it, so a recording of the stream and the stream itself
/// share one encode whichever starts first.
#[cfg(media)]
#[derive(Default)]
struct Running {
    encoders: std::collections::BTreeMap<castwright_core::model::Id, SharedEncoder>,
    live: Option<Started>,
    record: Option<Recording>,
    /// `[output.youtube]` pushes set up by going live but not started yet: each waits for its
    /// broadcast to be bound first, so YouTube's auto-start fires (#523).
    held: std::collections::BTreeMap<String, Box<dyn castwright_core::unit::Unit>>,
}

#[cfg(media)]
struct SharedEncoder {
    hub: Arc<castwright_media::output::FlvHub>,
    tap: castwright_media::output::StreamTap,
    users: u32,
}

/// One use's units and the encoders it holds.
#[cfg(media)]
#[derive(Default)]
struct Started {
    units: Vec<String>,
    encoders: Vec<castwright_core::model::Id>,
    /// Its recordings' pause controls (#71).
    pauses: Vec<castwright_media::record_pause::RecordPause>,
}

#[cfg(media)]
struct Recording {
    started: Started,
    since: std::time::SystemTime,
    /// Started by going live, so going off air stops it too.
    with_live: bool,
    /// How long it's been paused in all, a pause still running included.
    paused: castwright_api::PauseClock,
}

#[cfg(media)]
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Live,
    Record,
}

/// A destination's YouTube broadcast, as `/live` reports it.
#[cfg(media)]
#[derive(Debug, Clone, serde::Serialize)]
struct YouTubeLive {
    output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    broadcast: Option<castwright_engine::youtube::Broadcast>,
    /// `preparing` (finding or creating the broadcast), `waiting` (bound, video on its way), `live`, `kept` (stopped, broadcast left open),
    /// `ended` or `error`.
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// While `waiting`: where putting the broadcast on air has got to (#512). Once `live`: the
    /// same, with the stream as read when the broadcast went on air (#517). It isn't polled
    /// after that, so health is as of going live, not now.
    #[serde(skip_serializing_if = "Option::is_none")]
    on_air: Option<castwright_engine::youtube::Progress>,
    /// While `waiting`, why the broadcast isn't live yet, in a sentence: "YouTube is receiving
    /// video but the broadcast isn't live yet", or YouTube's refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    /// The channel this go-live is signed in as, which owns the destination's key (#555).
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<castwright_engine::youtube_session::Channel>,
    /// What's worth knowing about a reused broadcast: Unlisted or Private, or not at the
    /// configured latency (#555). Preflight shows them while live.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// Set to make the on-air loop poll and try a transition at once.
    #[serde(skip)]
    kick: Arc<std::sync::atomic::AtomicBool>,
}

/// Start reading YouTube live chat events for `broadcast` (#219), replacing any reader from an
/// earlier go-live. It runs on its own thread: a failure there costs the events, not the
/// stream. It reopens as soon as YouTube closes each open, paced by the quota ledger;
/// `CASTWRIGHT_YOUTUBE_EVENTS_MIN_GAP_S` sets a floor between opens, to save quota (#539).
#[cfg(media)]
fn start_youtube_chat(
    broadcast: &str,
    session: &Arc<castwright_engine::youtube_session::Session>,
    recheck: Arc<std::sync::atomic::AtomicBool>,
    events_api: &std::sync::OnceLock<castwright_api::Api>,
    chat: &Mutex<Option<castwright_engine::youtube_chat::Reader>>,
    sign_ins: castwright_engine::youtube_chat::SignIns,
) {
    use castwright_engine::youtube_chat::{Cadence, Ledger, Options, Reader};
    let Some(api) = events_api.get().cloned() else {
        return;
    };
    let ledger = castwright_engine::youtube_chat::shared_ledger()
        .unwrap_or_else(|| Ledger::open(None, castwright_engine::youtube_chat::DAILY_QUOTA));
    let mut cadence = std::env::var("CASTWRIGHT_YOUTUBE_EVENTS_MIN_GAP_S")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(|s| Cadence::with_min(Duration::from_secs(s)))
        .unwrap_or_default();
    cadence.planned = ledger.planned();
    // Bans and deleted messages (#256) take events off the overlays, like Twitch's (#259).
    let remover = api.clone();
    let poller = api.clone();
    let feeder = api.clone();
    let options = Options {
        sign_ins: Some(sign_ins),
        removals: Some(Arc::new(
            move |r: castwright_core::stream_events::Removal| {
                remover
                    .remove_stream_events(&r)
                    .map(|_| ())
                    .map_err(|e| e.message)
            },
        )),
        // Super Chats sent while the engine was down (#257); the store counts each once.
        backfill: true,
        // The open poll's tally (#443).
        polls: Some(Arc::new(move |u: castwright_core::polls::PollUpdate| {
            poller.poll_update(&u)
        })),
        // Chat as it arrives, to plugins granted `chat:feed:youtube` (#529).
        feed: Some(Arc::new(
            move |event: &'static str, data: serde_json::Value| {
                feeder.youtube_chat_feed(event, data)
            },
        )),
        // The feed says which channel the video is on (#555).
        channel: Some(session.channel().clone()),
        // Read the chat id again once the broadcast is live (#555).
        recheck: Some(recheck),
    };
    // The go-live's own sign-in (#555), never one of its own.
    let reader = Reader::spawn_with(
        broadcast.to_string(),
        session.connector(),
        ledger,
        Arc::new(move |e: castwright_core::stream_events::StreamEvent| {
            api.record_stream_event(e)
                .map(|v| v.get("event").is_some())
                .map_err(|e| e.message)
        }),
        cadence,
        options,
    );
    info!(broadcast, "youtube live chat events");
    *chat.lock().unwrap() = Some(reader);
}

/// Start reading YouTube viewers and subscribers for `broadcast` (#220) into the data channel,
/// replacing any reader from an earlier go-live. Its own thread, like the chat reader. New
/// subscribers become `sub` events (#546) when there's a stream events store to take them.
#[cfg(media)]
fn start_youtube_counts(
    broadcast: &str,
    session: &Arc<castwright_engine::youtube_session::Session>,
    data: &Arc<castwright_core::data::DataStore>,
    events_api: &std::sync::OnceLock<castwright_api::Api>,
    counts: &Mutex<Option<castwright_engine::youtube_counts::Reader>>,
    sign_ins: castwright_engine::youtube_chat::SignIns,
) {
    use castwright_engine::youtube_chat::Ledger;
    use castwright_engine::youtube_counts::{Config, Reader};
    let ledger = castwright_engine::youtube_chat::shared_ledger()
        .unwrap_or_else(|| Ledger::open(None, castwright_engine::youtube_chat::DAILY_QUOTA));
    // The earlier reader stops (and nulls its viewers) before the new one starts writing.
    counts.lock().unwrap().take();
    let new_subs = events_api.get().cloned().map(|api| {
        Arc::new(move |e: castwright_core::stream_events::StreamEvent| {
            api.record_stream_event(e)
                .map(|v| v.get("event").is_some())
                .map_err(|e| e.message)
        }) as castwright_engine::youtube_chat::Sink
    });
    let reader = Reader::spawn_with(
        broadcast.to_string(),
        session.connector(),
        ledger,
        data.clone(),
        Config::default(),
        Some(sign_ins),
        new_subs,
    );
    info!(broadcast, "youtube counts");
    *counts.lock().unwrap() = Some(reader);
}

/// Preflight's word on YouTube broadcasts that aren't on air while the stream is: a warning
/// per destination still waiting or failed.
#[cfg(media)]
fn youtube_problems(yt: &[YouTubeLive]) -> Vec<castwright_core::preflight::Problem> {
    use castwright_core::preflight::{Area, Problem, Severity};
    // A reused broadcast that's Unlisted, Private or at another latency (#555).
    let notes = yt.iter().flat_map(|e| {
        e.warnings.iter().map(|w| Problem {
            severity: Severity::Warning,
            area: Area::Platform,
            subject: e.output.clone(),
            message: format!("YouTube: {w}"),
        })
    });
    let mut out: Vec<Problem> = notes.collect();
    out.extend(yt.iter().filter_map(|e| {
        let why = match e.state {
            "waiting" => e.detail.clone()?,
            "error" => e.error.clone()?,
            _ => return None,
        };
        Some(Problem {
            severity: Severity::Warning,
            area: Area::Platform,
            subject: e.output.clone(),
            message: format!("YouTube viewers can't see the stream: {why}"),
        })
    }));
    out
}

/// Put broadcast `b` (entry `i` of `shared`) on air, for as long as go-live `mine` lasts.
/// Progress shows on `/live` as it goes. `on_air` runs once it's on air, before the life
/// cycle is followed from `liveStarting` to `live`.
#[cfg(media)]
#[allow(clippy::too_many_arguments)]
fn youtube_on_air(
    api: &castwright_engine::youtube::Api,
    b: &castwright_engine::youtube::Broadcast,
    i: usize,
    shared: &Mutex<Vec<YouTubeLive>>,
    generation: &std::sync::atomic::AtomicU64,
    mine: u64,
    kick: &std::sync::atomic::AtomicBool,
    on_air: &dyn Fn(),
) {
    use castwright_engine::youtube::{OnAirEnd, Pace};
    let current = || generation.load(std::sync::atomic::Ordering::SeqCst) == mine;
    let update = |f: &dyn Fn(&mut YouTubeLive)| {
        if current()
            && let Some(e) = shared.lock().unwrap().get_mut(i)
        {
            f(e);
        }
    };
    let r = api.bring_on_air(b, &Pace::default(), &current, kick, &mut |p| {
        update(&|e| {
            if e.state == "waiting" {
                e.on_air = Some(p.clone());
                e.detail = Some(p.summary());
            }
        })
    });
    match r {
        Ok(p) => {
            info!(broadcast = %b.id, attempts = p.attempts, active_after_s = ?p.active_after_s, "youtube broadcast on air");
            update(&|e| {
                if e.state == "waiting" {
                    e.state = "live";
                    e.on_air = Some(p.clone());
                    e.detail = None;
                }
            });
            on_air();
            // `liveStarting` turns `live` a few seconds on: read it until it does (#587).
            if p.life_cycle == "liveStarting" {
                api.follow_to_live(&b.id, &Pace::default(), &current, &mut |lc| {
                    update(&|e| {
                        if e.state == "live"
                            && let Some(on_air) = e.on_air.as_mut()
                        {
                            on_air.life_cycle = lc.to_string();
                        }
                    })
                });
            }
        }
        Err(OnAirEnd::Ended(err)) => {
            warn!(broadcast = %b.id, "youtube: {err}");
            update(&|e| {
                if e.state == "waiting" {
                    e.state = "error";
                    e.error = Some(err.clone());
                    e.detail = None;
                }
            });
        }
        Err(OnAirEnd::Stopped(p)) => {
            warn!(broadcast = %b.id, "youtube: off air before the broadcast went live: {}", p.summary());
        }
    }
}

#[cfg(media)]
impl LiveControl {
    /// Preflight's checks. `ask_youtube` is for a go-live; a client that's only looking gets the
    /// last go-live check's word on YouTube while it's fresh, and no call to YouTube.
    fn check_preflight(&self, ask_youtube: bool) -> castwright_core::preflight::Report {
        let config = self.current.read().unwrap().clone();
        let scene = match &self.program {
            Some(p) => castwright_core::model::Id::new(p.current()),
            None => match config.starting_scene() {
                Some(s) => s.id.clone(),
                None => castwright_core::model::Id::new(""),
            },
        };
        let units = self.supervisor.lock().unwrap().snapshot(Instant::now());
        let silence = self
            .mix
            .status()
            .into_iter()
            .filter_map(|s| Some((s.strip.source, s.silent_for?)))
            .collect();
        // Sources, destinations and keys all come from the running profile.
        let check = (*config).clone();
        let mut report = castwright_core::preflight::check(
            &check,
            &scene,
            &castwright_engine::preflight::EngineFacts { units, silence },
        );
        report
            .problems
            .extend(castwright_engine::preflight::twitch_events(
                self.platforms.check_twitch_events(),
            ));
        report
            .problems
            .extend(castwright_engine::preflight::twitch_markers(
                self.platforms.check_twitch_markers(),
            ));
        #[cfg(media)]
        {
            let hardware = castwright_media::elements::accel(media_context().caps).is_some();
            report
                .problems
                .extend(castwright_engine::preflight::encode_load(
                    &check,
                    castwright_media::elements::Host::CURRENT.encode_budget(hardware),
                    hardware,
                ));
        }
        // On air with a YouTube broadcast that isn't live: viewers see the waiting screen (#512).
        if self.since.lock().unwrap().is_some() {
            report
                .problems
                .extend(youtube_problems(&self.youtube.lock().unwrap()));
        } else {
            // Off air: the stored sign-in must own each YouTube key, and a reused broadcast
            // that's Unlisted, Private or at another latency is worth a word (#555).
            use castwright_core::model::OutputKind;
            let destinations: Vec<_> = check
                .outputs
                .iter()
                .filter(|o| o.enabled)
                .filter_map(|o| match (&o.youtube, &o.kind) {
                    (Some(yt), OutputKind::Rtmp { stream_key_ref, .. }) => {
                        Some((o.id.to_string(), stream_key_ref.clone(), yt.latency()))
                    }
                    _ => None,
                })
                .collect();
            report.problems.extend(if ask_youtube {
                self.platforms.youtube_preflight(&destinations)
            } else {
                self.platforms.youtube_preflight_known(&destinations)
            });
            report.problems.sort_by_key(|p| p.severity);
        }
        for p in &report.problems {
            info!(severity = ?p.severity, area = ?p.area, subject = %p.subject, "preflight: {}", p.message);
        }
        report
    }

    /// The push for YouTube output `id` that going live set up and held (#523), started when
    /// released, if go-live `mine` is still on and nothing started it yet.
    fn held_push(&self, id: &str, mine: u64) -> castwright_engine::youtube::HeldPush {
        let (running, supervisor, generation) = (
            self.running.clone(),
            self.supervisor.clone(),
            self.generation.clone(),
        );
        let id = id.to_string();
        castwright_engine::youtube::HeldPush::new(move || {
            let mut run = running.lock().unwrap();
            if generation.load(std::sync::atomic::Ordering::SeqCst) != mine || run.live.is_none() {
                return; // off air already
            }
            if let Some(unit) = run.held.remove(&id) {
                info!(output = %id, "youtube: starting the push");
                supervisor.lock().unwrap().add(id, unit, Instant::now());
            }
        })
    }

    /// Going live: for each `[output.youtube]` destination, a broadcast bound to its key, put
    /// on air once the video arrives. The other outputs are already pushing; a YouTube output's
    /// push waits here until its broadcast is bound, so auto-start sees the stream go active
    /// with the broadcast in place (#523). If finding or binding fails, the push starts anyway,
    /// and a slow YouTube API holds it up for [`castwright_engine::youtube::BIND_WAIT`] at
    /// most. Progress and failures show on `/live` and in the log.
    fn start_youtube(&self) {
        use castwright_core::model::OutputKind;
        // The running profile's destinations only.
        let config = self.current.read().unwrap().clone();
        let wanted: Vec<_> = config
            .outputs
            .iter()
            .filter(|o| o.enabled)
            .filter_map(|o| match (&o.youtube, &o.kind) {
                (Some(yt), OutputKind::Rtmp { stream_key_ref, .. }) => {
                    Some((o.id.to_string(), stream_key_ref.clone(), yt.clone()))
                }
                _ => None,
            })
            .collect();
        let mine = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        // Every push going live held, released by its bind below or when the wait runs out.
        let held: Vec<String> = self.running.lock().unwrap().held.keys().cloned().collect();
        let pushes: std::collections::BTreeMap<String, castwright_engine::youtube::HeldPush> = held
            .iter()
            .map(|id| (id.clone(), self.held_push(id, mine)))
            .collect();
        for (id, push) in &pushes {
            let id = id.clone();
            push.release_after(castwright_engine::youtube::BIND_WAIT, move || {
                warn!(output = %id, "youtube: no bound broadcast after {}s, pushing anyway", castwright_engine::youtube::BIND_WAIT.as_secs());
            });
        }
        if wanted.is_empty() {
            *self.youtube.lock().unwrap() = Vec::new();
            pushes.values().for_each(|p| {
                p.release();
            });
            return;
        }
        *self.youtube.lock().unwrap() = wanted
            .iter()
            .map(|(id, _, _)| YouTubeLive {
                output: id.clone(),
                broadcast: None,
                state: "preparing",
                error: None,
                on_air: None,
                detail: None,
                channel: None,
                warnings: Vec::new(),
                kick: Arc::default(),
            })
            .collect();
        // Stream info shows and changes the first `[output.youtube]` destination's broadcast.
        let first = config
            .outputs
            .iter()
            .find(|o| o.youtube.is_some())
            .map(|o| o.id.to_string());
        let shared = self.youtube.clone();
        let pending = self.youtube_pending.clone();
        let generation = self.generation.clone();
        let (events_api, chat) = (self.events_api.clone(), self.youtube_chat.clone());
        let (data, counts) = (self.data.clone(), self.youtube_counts.clone());
        let platforms = self.platforms.clone();
        let session_slot = self.youtube_session.clone();
        // A desk sign-in while live reaches the chat and counts readers (#272); they only take
        // it if it's the same channel (#555).
        let sign_ins = self.platforms.youtube_sign_ins();
        // How this go-live signs in: whatever the keyring holds now (#555).
        let sign_in = self.platforms.youtube_sign_in();
        std::thread::spawn(move || {
            use castwright_engine::youtube::Template;
            use castwright_engine::youtube_session::{KeyError, Live, Session, reuse_note};
            let current = || generation.load(std::sync::atomic::Ordering::SeqCst) == mine;
            let update = |i: usize, f: &dyn Fn(&mut YouTubeLive)| {
                if current()
                    && let Some(e) = shared.lock().unwrap().get_mut(i)
                {
                    f(e);
                }
            };
            // One sign-in for the whole go-live, read now with the keys (#555).
            let session = Session::open(sign_in);
            match &session {
                Ok(s) => {
                    info!(channel = %s.channel(), "youtube: signed in for this go-live");
                    if current() {
                        *session_slot.lock().unwrap() = Some(s.clone());
                    }
                }
                Err(e) => warn!("youtube: couldn't sign in for this go-live: {e}"),
            }
            for (i, (id, key_ref, yt)) in wanted.iter().enumerate() {
                let kept = if Some(id) == first.as_ref() {
                    pending.lock().unwrap().clone()
                } else {
                    None
                };
                let template = Template {
                    title: kept
                        .as_ref()
                        .and_then(|k| k.title.clone())
                        .or(yt.title.clone()),
                    description: kept
                        .as_ref()
                        .and_then(|k| k.description.clone())
                        .or(yt.description.clone()),
                    privacy: kept
                        .as_ref()
                        .and_then(|k| k.privacy.clone())
                        .or(yt.privacy.clone()),
                    latency: yt.latency(),
                };
                let r = LiveControl::stream_key(key_ref)
                    .map_err(KeyError::Other)
                    .and_then(|key| match &session {
                        Ok(s) => s.prepare(&key, key_ref, &template),
                        Err(e) => Err(KeyError::Other(e.clone())),
                    });
                // The key isn't the signed-in channel's: no YouTube for this go-live, rather
                // than video on one channel and everything else on another (#555).
                if let Err(KeyError::Mismatch(m)) = &r {
                    let held = pushes.get(id).is_some_and(|p| p.cancel());
                    warn!(output = %id, held, "youtube: not going live on YouTube: {m}");
                    update(i, &|e| {
                        e.state = "error";
                        e.error = Some(m.clone());
                    });
                    continue;
                }
                let r = r.map_err(|e| e.message().to_string());
                // Bound (or failed to be): the video can go out now (#523).
                if let Some(push) = pushes.get(id)
                    && push.release()
                    && r.is_err()
                {
                    warn!(output = %id, "youtube: no broadcast bound, pushing anyway");
                }
                let (b, s) = match (r, &session) {
                    (Ok(b), Ok(s)) => {
                        info!(output = %id, broadcast = %b.id, source = b.source, channel = %s.channel(), "youtube broadcast");
                        // Which settings came from Studio (#555).
                        if let Some(note) = reuse_note(&b) {
                            info!(broadcast = %b.id, "youtube: reusing a broadcast set up before; its settings: {note}");
                        }
                        let warnings = b.reuse_warnings(yt.latency());
                        for w in &warnings {
                            warn!(output = %id, "youtube: {w}");
                        }
                        if let Some(k) = &kept {
                            match s.api().update_info(&b.id, k) {
                                Ok(_) => {
                                    info!(broadcast = %b.id, "youtube: stream info set before going live applied");
                                    *pending.lock().unwrap() = None;
                                }
                                Err(e) => {
                                    warn!(broadcast = %b.id, "youtube: stream info set before going live not applied: {e}")
                                }
                            }
                        }
                        let channel = s.channel().clone();
                        update(i, &|e| {
                            e.broadcast = Some(b.clone());
                            e.state = "waiting";
                            e.channel = Some(channel.clone());
                            e.warnings = warnings.clone();
                        });
                        (b, s.clone())
                    }
                    (r, session) => {
                        let err = match (r, session) {
                            (Err(e), _) => e,
                            (_, Err(e)) => e.clone(),
                            _ => unreachable!("both fine is the arm above"),
                        };
                        warn!(output = %id, "youtube: {err}");
                        update(i, &|e| {
                            e.state = "error";
                            e.error = Some(err.clone());
                        });
                        continue;
                    }
                };
                if !current() {
                    return; // off air already: the broadcast stays scheduled
                }
                // Chat, counts, polls and stream info all follow this broadcast on this
                // session (#555).
                let recheck: Arc<std::sync::atomic::AtomicBool> = Arc::default();
                if Some(id) == first.as_ref() && current() {
                    platforms.set_youtube_live(Some(Live {
                        session: s.clone(),
                        output: id.clone(),
                        broadcast: b.id.clone(),
                    }));
                    start_youtube_chat(
                        &b.id,
                        &s,
                        recheck.clone(),
                        &events_api,
                        &chat,
                        sign_ins.clone(),
                    );
                    start_youtube_counts(&b.id, &s, &data, &events_api, &counts, sign_ins.clone());
                }
                // Each broadcast on its own thread: one that won't go on air keeps trying for
                // as long as the output is live, without holding up the next (#512).
                let (shared, generation) = (shared.clone(), generation.clone());
                let kick = shared
                    .lock()
                    .unwrap()
                    .get(i)
                    .map(|e| e.kick.clone())
                    .unwrap_or_default();
                std::thread::spawn(move || {
                    // Live: the chat reader reads the chat id once more (#555).
                    youtube_on_air(&s.api(), &b, i, &shared, &generation, mine, &kick, &|| {
                        recheck.store(true, std::sync::atomic::Ordering::SeqCst)
                    });
                });
            }
        });
    }

    /// `live.youtube-retry` (#512): try again now to put each YouTube broadcast on air. A
    /// waiting one polls and asks YouTube at once; one whose loop gave up (the broadcast ended,
    /// or YouTube couldn't be reached) starts over. Says what it did per destination.
    fn retry_youtube_now(&self) -> Result<serde_json::Value, String> {
        if self.since.lock().unwrap().is_none() {
            return Err("not live: there's no YouTube broadcast to put on air".into());
        }
        let mut all = self.youtube.lock().unwrap();
        if all.is_empty() {
            return Err("no `[output.youtube]` destination is live".into());
        }
        // Nothing set up yet anywhere and nothing running: start over from finding the
        // broadcasts, which reuses the one already bound to each key.
        if all
            .iter()
            .all(|e| e.state == "error" && e.broadcast.is_none())
        {
            drop(all);
            info!("youtube: retrying from the start");
            self.start_youtube();
            return Ok(serde_json::json!({ "restarted": true }));
        }
        let mine = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let mut done = Vec::new();
        for (i, e) in all.iter_mut().enumerate() {
            let what = match (e.state, &e.broadcast) {
                ("waiting", Some(_)) => {
                    e.kick.store(true, std::sync::atomic::Ordering::SeqCst);
                    "asked YouTube again"
                }
                ("error", Some(b)) => {
                    e.state = "waiting";
                    e.error = None;
                    e.detail = None;
                    let (b, shared, generation) =
                        (b.clone(), self.youtube.clone(), self.generation.clone());
                    let kick = e.kick.clone();
                    // The go-live's own sign-in (#555).
                    let session = self.youtube_session.lock().unwrap().clone().ok_or_else(|| {
                        "no YouTube sign-in for this go-live; go off air and live again".to_string()
                    });
                    std::thread::spawn(move || match session {
                        Ok(s) => {
                            youtube_on_air(
                                &s.api(),
                                &b,
                                i,
                                &shared,
                                &generation,
                                mine,
                                &kick,
                                &|| {},
                            );
                        }
                        Err(err) => {
                            warn!(broadcast = %b.id, "youtube: {err}");
                            if generation.load(std::sync::atomic::Ordering::SeqCst) == mine
                                && let Some(e) = shared.lock().unwrap().get_mut(i)
                            {
                                e.state = "error";
                                e.error = Some(err);
                            }
                        }
                    });
                    "started over"
                }
                ("error", None) => {
                    "no broadcast yet; retry once every YouTube destination has failed"
                }
                ("live", _) => "already live",
                _ => "still setting up",
            };
            info!(output = %e.output, "youtube retry: {what}");
            done.push(serde_json::json!({ "output": e.output, "result": what }));
        }
        Ok(serde_json::json!({ "youtube": done }))
    }

    /// Off air: end the broadcasts (`end`), or leave them open for the next go-live.
    fn finish_youtube(&self, end: bool) {
        let mut all = self.youtube.lock().unwrap();
        if all.iter().all(|e| e.broadcast.is_none()) {
            return;
        }
        // The go-live's sign-in ends what the go-live started (#555); without one, the stored one.
        let session = self.youtube_session.lock().unwrap().clone();
        let api = if end {
            Some(match session {
                Some(s) => Ok(s.api()),
                None => castwright_engine::youtube_session::Session::open(
                    self.platforms.youtube_sign_in(),
                )
                .map(|s| s.api()),
            })
        } else {
            None
        };
        for e in all.iter_mut() {
            let Some(b) = &e.broadcast else { continue };
            // Off air before it went live: say why it never did (#512).
            let never = (e.state == "waiting").then(|| e.detail.clone()).flatten();
            match &api {
                None => e.state = "kept",
                Some(Err(err)) => {
                    warn!(broadcast = %b.id, "youtube: couldn't end the broadcast: {err}");
                    e.state = "error";
                    e.error = Some(err.clone());
                }
                Some(Ok(api)) => match api.life_cycle(&b.id) {
                    Ok(s) if s == "complete" => e.state = "ended",
                    Ok(s) if matches!(s.as_str(), "live" | "liveStarting" | "testing") => {
                        match api.transition(&b.id, "complete") {
                            Ok(()) => {
                                info!(broadcast = %b.id, "youtube broadcast ended");
                                e.state = "ended";
                            }
                            Err(err) => {
                                warn!(broadcast = %b.id, "youtube: couldn't end the broadcast: {err}");
                                e.state = "error";
                                e.error = Some(err.to_string());
                            }
                        }
                    }
                    // Never went on air: leave it scheduled for next time.
                    Ok(_) => e.state = "kept",
                    Err(err) => {
                        e.state = "error";
                        e.error = Some(err);
                    }
                },
            }
            if e.state == "kept"
                && let Some(why) = never
            {
                e.error = Some(format!("never went on air: {why}"));
            }
        }
    }

    /// Resolve a `stream_key_ref` (see [`castwright_engine::secrets`]).
    fn stream_key(reference: &str) -> Result<String, String> {
        castwright_engine::secrets::resolve(reference)
    }

    /// Start `what`'s outputs (streams, or recordings) and any encoder they need that isn't
    /// running yet. Everything is resolved first, so a missing key fails before anything starts.
    fn start_use(&self, run: &mut Running, what: Use) -> Result<Started, String> {
        use castwright_core::model::OutputKind;
        use castwright_media::output::{
            AdaptiveBitrate, DestinationUnit, EncoderSpec, RecordingUnit, StreamEncoderUnit,
        };

        let ctx = media_context();
        // The active profile's destinations and keys, never another's.
        let config = self.current.read().unwrap().clone();
        let canvas = (config.canvas.width, config.canvas.height, config.canvas.fps);
        let spec = |id: &castwright_core::model::Id| -> Result<EncoderSpec, String> {
            let e = config
                .encoders
                .iter()
                .find(|e| &e.id == id)
                .ok_or(format!("no encoder `{id}`"))?;
            Ok(EncoderSpec {
                codec: e.codec,
                width: e.width,
                height: e.height,
                fps: e.fps,
                bitrate_kbps: e.bitrate_kbps,
            })
        };
        // Encoders a stream uses. A recording naming one of them records that stream rather
        // than encoding the program a second time at the same settings.
        let streamed: std::collections::BTreeSet<_> = config
            .outputs
            .iter()
            .filter(|o| o.enabled && matches!(o.kind, OutputKind::Rtmp { .. }))
            .map(|o| o.encoder.clone())
            .collect();
        let mut planned: Vec<(String, Box<dyn castwright_core::unit::Unit>)> = Vec::new();
        let mut held_pushes: Vec<(String, Box<dyn castwright_core::unit::Unit>)> = Vec::new();
        // Encoders to start now, and every encoder this use holds.
        let mut new_encoders: Vec<(castwright_core::model::Id, StreamEncoderUnit)> = Vec::new();
        let mut held: Vec<castwright_core::model::Id> = Vec::new();
        let mut pauses = Vec::new();
        let mut tap = |id: &castwright_core::model::Id,
                       held: &mut Vec<castwright_core::model::Id>|
         -> Result<
            (
                Arc<castwright_media::output::FlvHub>,
                castwright_media::output::StreamTap,
            ),
            String,
        > {
            if !held.contains(id) {
                held.push(id.clone());
            }
            if let Some(e) = run.encoders.get(id) {
                return Ok((e.hub.clone(), e.tap.clone()));
            }
            if let Some((_, e)) = new_encoders.iter().find(|(i, _)| i == id) {
                return Ok((e.hub(), e.tap()));
            }
            // The compositor hands encoders the program through feeds (VA frames, no copy).
            let mut enc = StreamEncoderUnit::new(spec(id)?, canvas, ctx.caps, &ctx.program);
            if let Some(e) = config
                .encoders
                .iter()
                .find(|e| &e.id == id && e.adaptive_bitrate)
            {
                let min = e
                    .min_bitrate_kbps
                    .unwrap_or_else(|| AdaptiveBitrate::default_min_kbps(e.bitrate_kbps));
                enc = enc.with_adaptive_bitrate(AdaptiveBitrate::new(min));
            }
            let out = (enc.hub(), enc.tap());
            new_encoders.push((id.clone(), enc));
            Ok(out)
        };
        for o in config.outputs.iter().filter(|o| o.enabled) {
            match (&o.kind, what) {
                (
                    OutputKind::Rtmp {
                        url,
                        stream_key_ref,
                        bandwidth_test,
                    },
                    Use::Live,
                ) => {
                    let key = Self::stream_key(stream_key_ref)
                        .map_err(|e| format!("output `{}`: {e}", o.id))?;
                    let (hub, _) = tap(&o.encoder, &mut held)?;
                    let location =
                        castwright_core::model::rtmp_location(url, &key, *bandwidth_test);
                    let unit: Box<dyn castwright_core::unit::Unit> =
                        Box::new(DestinationUnit::new(location, hub));
                    let unit = if *bandwidth_test {
                        warn!(output = %o.id, "{} is a bandwidth test: it streams to ingest but won't go on air", o.name);
                        Box::new(BandwidthTest(unit))
                    } else {
                        unit
                    };
                    if o.youtube.is_some() {
                        // Started by `start_youtube` once the broadcast is bound (#523).
                        held_pushes.push((o.id.as_str().into(), unit));
                    } else {
                        planned.push((o.id.as_str().into(), unit));
                    }
                }
                (OutputKind::Recording { dir }, Use::Record) if streamed.contains(&o.encoder) => {
                    let (_, t) = tap(&o.encoder, &mut held)?;
                    let rec = RecordingUnit::from_tap(&t, dir);
                    pauses.push(rec.pause_control());
                    planned.push((o.id.as_str().into(), Box::new(rec)));
                }
                (OutputKind::Recording { dir }, Use::Record) => {
                    let rec =
                        RecordingUnit::new(spec(&o.encoder)?, canvas, ctx.caps, &ctx.program, dir);
                    pauses.push(rec.pause_control());
                    planned.push((o.id.as_str().into(), Box::new(rec)));
                }
                _ => {}
            }
        }
        // Encoders start first, so their outputs have something to take from.
        let mut sup = self.supervisor.lock().unwrap();
        let now = Instant::now();
        for (id, enc) in new_encoders {
            run.encoders.insert(
                id.clone(),
                SharedEncoder {
                    hub: enc.hub(),
                    tap: enc.tap(),
                    users: 0,
                },
            );
            sup.add(format!("encoder:{id}"), Box::new(enc), now);
        }
        for id in &held {
            if let Some(e) = run.encoders.get_mut(id) {
                e.users += 1;
            }
        }
        let mut units: Vec<String> = planned.iter().map(|(id, _)| id.clone()).collect();
        for (id, unit) in planned {
            sup.add(id, unit, now);
        }
        for (id, unit) in held_pushes {
            units.push(id.clone());
            run.held.insert(id, unit);
        }
        Ok(Started {
            units,
            encoders: held,
            pauses,
        })
    }

    /// Stop what [`Self::start_use`] started, and any encoder nothing else uses.
    fn stop_use(&self, run: &mut Running, started: Started) {
        let mut sup = self.supervisor.lock().unwrap();
        for id in &started.units {
            run.held.remove(id);
            sup.remove(id);
        }
        for id in started.encoders {
            let unused = run.encoders.get_mut(&id).is_some_and(|e| {
                e.users = e.users.saturating_sub(1);
                e.users == 0
            });
            if unused {
                run.encoders.remove(&id);
                sup.remove(&format!("encoder:{id}"));
            }
        }
    }

    /// Start recording. `with_live`: going live started it, so going off air stops it.
    fn start_recording(&self, run: &mut Running, with_live: bool) -> Result<(), String> {
        let started = self.start_use(run, Use::Record)?;
        if started.units.is_empty() {
            return Err("no recording output is set up".into());
        }
        info!(outputs = ?started.units, "recording");
        run.record = Some(Recording {
            started,
            since: std::time::SystemTime::now(),
            with_live,
            paused: castwright_api::PauseClock::default(),
        });
        Ok(())
    }

    fn stop_recording(&self, run: &mut Running) {
        if let Some(rec) = run.record.take() {
            self.stop_use(run, rec.started);
            info!("recording stopped");
        }
    }

    /// The newest file in the recording directories: what OBS calls the output path.
    fn last_recording(&self) -> Option<std::path::PathBuf> {
        use castwright_core::model::OutputKind;
        self.current
            .read()
            .unwrap()
            .outputs
            .iter()
            .filter(|o| o.enabled)
            .filter_map(|o| match &o.kind {
                OutputKind::Recording { dir } => std::fs::read_dir(dir).ok(),
                _ => None,
            })
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .filter(|(_, p)| p.extension().is_some_and(|x| x == "mkv"))
            .max()
            .map(|(_, p)| p)
    }
}

/// A destination in Twitch's bandwidth-test mode (castwright#499): labelled
/// `"mode": "bandwidth-test"` in `/status`, so nobody mistakes it for being on air.
#[cfg(media)]
struct BandwidthTest(Box<dyn castwright_core::unit::Unit>);

#[cfg(media)]
impl castwright_core::unit::Unit for BandwidthTest {
    fn start(&mut self) -> Result<(), String> {
        self.0.start()
    }
    fn stop(&mut self) {
        self.0.stop()
    }
    fn health(&mut self) -> castwright_core::unit::UnitHealth {
        self.0.health()
    }
    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.0.metrics()
    }
    fn labels(&self) -> Vec<(&'static str, String)> {
        let mut l = self.0.labels();
        l.push(("mode", "bandwidth-test".into()));
        l
    }
}

#[cfg(media)]
impl castwright_api::Live for LiveControl {
    fn live_since(&self) -> Option<std::time::SystemTime> {
        *self.since.lock().unwrap()
    }

    fn set_live(&self, live: bool, end_broadcast: bool) -> Result<(), String> {
        let mut since = self.since.lock().unwrap();
        match (live, since.is_some()) {
            (true, false) => {
                {
                    let mut run = self.running.lock().unwrap();
                    let started = self.start_use(&mut run, Use::Live)?;
                    info!(outputs = ?started.units, held = ?run.held.keys().collect::<Vec<_>>(), "live");
                    run.live = Some(started);
                    // Going live records too, unless a recording is already running.
                    if run.record.is_none()
                        && let Err(e) = self.start_recording(&mut run, true)
                        && e != "no recording output is set up"
                    {
                        warn!("recording didn't start: {e}");
                    }
                }
                // Starts the YouTube outputs' pushes once their broadcasts are bound (#523).
                *since = Some(std::time::SystemTime::now());
                self.start_youtube();
                self.radios.follow_live_later(true);
            }
            (false, true) => {
                {
                    let mut run = self.running.lock().unwrap();
                    if let Some(started) = run.live.take() {
                        self.stop_use(&mut run, started);
                    }
                    if run.record.as_ref().is_some_and(|r| r.with_live) {
                        self.stop_recording(&mut run);
                    }
                }
                info!("off air");
                *since = None;
                self.radios.follow_live_later(false);
                // Whatever is still setting up a broadcast stops here.
                self.generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Dropping the reader stops it.
                self.youtube_chat.lock().unwrap().take();
                self.youtube_counts.lock().unwrap().take();
                self.finish_youtube(end_broadcast);
                // Off air, stream info and polls follow the stored sign-in again (#555).
                self.youtube_session.lock().unwrap().take();
                self.platforms.set_youtube_live(None);
            }
            _ => {}
        }
        Ok(())
    }

    fn retry_youtube(&self) -> Result<serde_json::Value, String> {
        self.retry_youtube_now()
    }

    fn recording_since(&self) -> Option<std::time::SystemTime> {
        self.running
            .lock()
            .unwrap()
            .record
            .as_ref()
            .map(|r| r.since)
    }

    fn recording_paused(&self) -> bool {
        let run = self.running.lock().unwrap();
        run.record.as_ref().is_some_and(|r| r.paused.paused())
    }

    fn recording_paused_for(&self) -> Duration {
        let run = self.running.lock().unwrap();
        run.record
            .as_ref()
            .map_or(Duration::ZERO, |r| r.paused.total(Instant::now()))
    }

    fn pause_recording(&self, paused: bool) -> Result<bool, String> {
        let mut run = self.running.lock().unwrap();
        let Some(rec) = run.record.as_mut() else {
            return Err("not recording".into());
        };
        if rec.paused.paused() == paused {
            return Ok(false);
        }
        for p in &rec.started.pauses {
            if paused {
                p.pause();
            } else {
                p.resume();
            }
        }
        if paused {
            rec.paused.pause(Instant::now());
        } else {
            rec.paused.resume(Instant::now());
        }
        info!(paused, "recording");
        Ok(true)
    }

    fn set_recording(&self, on: bool) -> Result<Option<String>, String> {
        let mut run = self.running.lock().unwrap();
        match (on, run.record.is_some()) {
            (true, false) => self.start_recording(&mut run, false)?,
            (false, true) => self.stop_recording(&mut run),
            _ => {}
        }
        Ok(self.last_recording().map(|p| p.display().to_string()))
    }

    fn preflight(&self) -> castwright_core::preflight::Report {
        self.check_preflight(true)
    }

    fn preflight_idle(&self) -> castwright_core::preflight::Report {
        self.check_preflight(false)
    }

    fn details(&self) -> serde_json::Value {
        // Destinations in Twitch's bandwidth-test mode: they stream but never go on air (#499).
        let tests: Vec<String> = self
            .current
            .read()
            .unwrap()
            .outputs
            .iter()
            .filter(|o| o.enabled && o.kind.bandwidth_test())
            .map(|o| o.id.to_string())
            .collect();
        let yt = self.youtube.lock().unwrap();
        if yt.is_empty() {
            return if tests.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::json!({ "bandwidth_test": tests })
            };
        }
        let mut d = serde_json::json!({ "youtube": *yt });
        if !tests.is_empty() {
            d["bandwidth_test"] = serde_json::json!(tests);
        }
        if let Some(r) = &*self.youtube_chat.lock().unwrap() {
            d["youtube_events"] = r.status();
        }
        if let Some(r) = &*self.youtube_counts.lock().unwrap() {
            d["youtube_counts"] = r.status_json();
        }
        d
    }
}
