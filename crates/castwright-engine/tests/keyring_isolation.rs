// SPDX-License-Identifier: AGPL-3.0-or-later
//! A test engine stays out of the show engine's sign-ins (castwright/castwright#276):
//! `CASTWRIGHT_KEYRING_SERVICE` moves every Twitch and YouTube sign-in read and write to
//! another keyring service, and `CASTWRIGHT_PLATFORMS=off` makes none at all. Everything here
//! runs against an in-memory keyring that logs each access; nothing reaches the system's.

use std::sync::{Arc, Mutex, MutexGuard};

use castwright_api::StreamInfo as _;
use castwright_api::accounts::{AccountError, Accounts as _};
use castwright_engine::accounts::Accounts;
use castwright_engine::secrets::{self, MemoryStore, PLATFORMS_OFF, SignIns};
use castwright_engine::stream_info::Platforms;
use castwright_engine::{twitch, youtube};

/// The show engine's sign-ins, as the default service holds them.
const SHOW_TWITCH: &str = r#"{"client_id":"show-client","refresh_token":"show-refresh"}"#;
const SHOW_YOUTUBE: &str =
    r#"{"client_id":"yt-client","client_secret":"yt-secret","refresh_token":"yt-refresh"}"#;

/// The settings and the keyring are process-wide: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn setup(settings: SignIns) -> (MutexGuard<'static, ()>, Arc<MemoryStore>) {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(MemoryStore::default());
    store.seed("castwright", twitch::KEYRING_ACCOUNT, SHOW_TWITCH);
    store.seed("castwright", youtube::KEYRING_ACCOUNT, SHOW_YOUTUBE);
    store.seed("castwright", "twitch", "live_stream_key");
    secrets::use_store(store.clone());
    secrets::use_sign_ins(settings);
    (guard, store)
}

/// The show engine's sign-ins are still there, unchanged.
fn show_untouched(store: &MemoryStore) {
    assert_eq!(
        store.peek("castwright", twitch::KEYRING_ACCOUNT).as_deref(),
        Some(SHOW_TWITCH)
    );
    assert_eq!(
        store
            .peek("castwright", youtube::KEYRING_ACCOUNT)
            .as_deref(),
        Some(SHOW_YOUTUBE)
    );
}

fn no_progress() -> castwright_api::accounts::Progress {
    Arc::new(|_| {})
}

#[test]
fn another_service_keeps_every_sign_in_off_the_default_one() {
    let (_g, store) = setup(SignIns::from_vars(Some("castwright-test"), None).unwrap());

    // Nothing stored under the test service: not signed in, even though the show engine is.
    assert_eq!(twitch::stored_client_id(), None);
    let e = twitch::Api::connect().err().unwrap();
    assert!(e.contains("not signed in to Twitch"), "{e}");
    let e = youtube::Api::connect().err().unwrap();
    assert!(e.contains("not signed in to YouTube"), "{e}");

    // What the engine does at start and on `status`: look for a sign-in, find none.
    let platforms = Arc::new(Platforms::new(None));
    assert!(platforms.check_twitch_events().is_none());
    assert_eq!(platforms.twitch_status()["signed_in"], false);

    // `accounts.sign-in` without `[twitch] client_id` doesn't borrow the show's client ID.
    let accounts = Accounts::new(platforms.clone(), &toml::Table::new());
    match accounts.sign_in("twitch", no_progress()) {
        Err(AccountError::Refused(m)) => assert!(m.contains("no Twitch client ID"), "{m}"),
        other => panic!("expected a refusal, got {other:?}"),
    }

    // A sign-in kept (a new one, or a rotated refresh token) lands under the test service,
    // and is what's read back.
    secrets::store_sign_in(
        twitch::KEYRING_ACCOUNT,
        r#"{"client_id":"test-client","refresh_token":"test-refresh"}"#,
    )
    .unwrap();
    assert_eq!(twitch::stored_client_id().as_deref(), Some("test-client"));
    assert_eq!(
        secrets::sign_in_ref(twitch::KEYRING_ACCOUNT),
        "keyring:castwright-test/twitch-oauth"
    );

    let log = store.log();
    assert!(!log.is_empty());
    assert!(
        log.iter()
            .all(|(_, service, _)| service == "castwright-test"),
        "touched another service: {log:?}"
    );
    show_untouched(&store);
}

#[test]
fn stream_keys_keep_the_service_their_reference_names() {
    let (_g, store) = setup(SignIns::from_vars(Some("castwright-test"), None).unwrap());
    // A `stream_key_ref` names its service; the override is for sign-ins only. A test engine's
    // config uses `env:` keys or none at all.
    assert_eq!(
        secrets::resolve("keyring:castwright/twitch").unwrap(),
        "live_stream_key"
    );
    assert_eq!(store.log(), [("get", "castwright".into(), "twitch".into())]);
    show_untouched(&store);
}

#[test]
fn platforms_off_reads_and_writes_no_sign_in() {
    let (_g, store) = setup(SignIns::from_vars(None, Some("off")).unwrap());

    assert_eq!(
        secrets::load_sign_in(twitch::KEYRING_ACCOUNT).unwrap_err(),
        PLATFORMS_OFF
    );
    assert_eq!(
        secrets::store_sign_in(twitch::KEYRING_ACCOUNT, "{}").unwrap_err(),
        PLATFORMS_OFF
    );
    assert_eq!(twitch::stored_client_id(), None);
    assert_eq!(twitch::Api::connect().err().unwrap(), PLATFORMS_OFF);
    assert_eq!(youtube::Api::connect().err().unwrap(), PLATFORMS_OFF);

    // As the engine builds them with CASTWRIGHT_PLATFORMS=off.
    let platforms = Arc::new(
        Platforms::new(Some(("yt".into(), "keyring:castwright/twitch".into())))
            .with_platforms_off(true),
    );
    assert!(platforms.check_twitch_events().is_none());
    let twitch_status = platforms.twitch_status();
    assert_eq!(twitch_status["disabled"], true);
    assert_eq!(twitch_status["signed_in"], false);
    assert_eq!(platforms.youtube_status()["disabled"], true);
    let info = platforms.get();
    assert_eq!(info["twitch"]["error"], PLATFORMS_OFF);
    assert_eq!(info["youtube"]["error"], PLATFORMS_OFF);

    let config: toml::Table = "[twitch]\nclient_id = \"config-client\"\n[youtube]\ndevice_client_id = \"tv\"\ndevice_client_secret_ref = \"env:CW_UNSET_TV_SECRET\""
        .parse()
        .unwrap();
    let accounts = Accounts::new(platforms, &config).with_platforms_off(true);
    for platform in ["twitch", "youtube"] {
        match accounts.sign_in(platform, no_progress()) {
            Err(AccountError::Refused(m)) => {
                assert!(m.contains("CASTWRIGHT_PLATFORMS=off"), "{platform}: {m}")
            }
            other => panic!("{platform}: expected a refusal, got {other:?}"),
        }
    }

    // Not even the YouTube destination's stream key was looked up.
    assert_eq!(store.log(), []);
    show_untouched(&store);
}

#[test]
fn the_default_service_is_still_castwright() {
    let (_g, store) = setup(SignIns::from_vars(None, None).unwrap());
    assert_eq!(twitch::stored_client_id().as_deref(), Some("show-client"));
    assert_eq!(
        store.log(),
        [("get", "castwright".into(), twitch::KEYRING_ACCOUNT.into())]
    );
}
