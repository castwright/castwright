// SPDX-License-Identifier: MIT OR Apache-2.0
//! The reference plugin against the fake engine (#240): what a plugin's own CI runs.

use std::path::Path;
use std::time::Duration;

use castwright_plugin_fake::report::Outcome;
use castwright_plugin_fake::{Fake, Options};

fn options() -> Options {
    let mut o = Options::new(Path::new(env!("CARGO_MANIFEST_DIR")));
    o.command = Some(vec![env!("CARGO_BIN_EXE_castwright-plugin-echo").into()]);
    o.observe = Duration::from_millis(500);
    o
}

async fn run(o: Options) -> castwright_plugin_fake::report::Report {
    match Fake::start(o).await {
        Ok(fake) => fake.run().await,
        Err(report) => report,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn echo_passes_the_suite() {
    let mut o = options();
    o.expect = vec![
        ("chat.publish".into(), 1),
        ("stream-events.publish".into(), 1),
        // The starting count, then one after the echo call.
        ("data.set".into(), 2),
        ("plugin.action.result".into(), 2),
    ];
    let report = run(o).await;
    assert!(!report.failed(), "failures:\n{}", report.failures());
    // The reference plugin is the example to copy, so it's held to no warnings either.
    let warnings: Vec<_> = report
        .checks
        .iter()
        .filter(|c| c.outcome == Outcome::Warn)
        .map(|c| format!("{}: {}", c.step, c.detail))
        .collect();
    assert!(warnings.is_empty(), "warnings:\n{}", warnings.join("\n"));
}

/// With a smaller grant and no slots it publishes nothing it isn't allowed to.
#[tokio::test(flavor = "multi_thread")]
async fn echo_keeps_to_its_grant() {
    let mut o = options();
    o.grant = Some(vec![
        "chat:publish".into(),
        "actions:provide".into(),
        "sources:provide".into(),
    ]);
    o.providing = Some(vec![]);
    let report = run(o).await;
    assert!(!report.failed(), "failures:\n{}", report.failures());
    assert!(
        !report
            .checks
            .iter()
            .any(|c| c.step == "chat.publish" || c.step == "stream-events.publish"),
        "published without a slot or a scope"
    );
}

#[test]
fn manifest_version_is_the_crate_version() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("castwright-plugin.toml"),
    )
    .unwrap();
    let m: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(m["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
}
