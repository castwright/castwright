// SPDX-License-Identifier: MIT OR Apache-2.0
//! `castwright-plugin-fake`: run the plugin API v1 conformance suite against a plugin.

use std::process::ExitCode;
use std::time::Duration;

use castwright_plugin_fake::{Fake, Options};

const USAGE: &str = "\
castwright-plugin-fake: a fake Castwright engine that runs the plugin API v1 conformance
suite against a plugin, and exits non-zero when it fails.

usage:
  castwright-plugin-fake [options] <plugin-dir> [-- <command> [args...]]

<plugin-dir> holds castwright-plugin.toml. The plugin is started from its [run], or from
<command> when given (a debug build, say), the way the engine starts it: in its folder,
with CASTWRIGHT_API, CASTWRIGHT_PLUGIN_ID, CASTWRIGHT_PLUGIN_TOKEN_FILE and
CASTWRIGHT_PLUGIN_API set.

options:
  --attach               start nothing; wait for the plugin to connect
  --token-file <path>    with --attach: write the token here (mode 0600)
  --bind <addr:port>     listen here (default 127.0.0.1:0, any free port)
  --grant <scopes>       comma-separated grant (default: the manifest's permissions)
  --providing <slots>    comma-separated provider slots, e.g. chat.twitch,events.youtube
                         (default: every chat and events slot the grant allows)
  --action <id>=<json>   params for that action's call (default: the first entry of its
                         params schema's `examples`, or {})
  --expect <method>[=N]  fail unless the plugin called <method> at least N times (default 1),
                         e.g. --expect chat.publish --expect stream-events.publish=2
  --observe <secs>       how long to watch what it publishes before calling actions (default 2)
  --hello-timeout <secs> how long to wait for plugin.hello (default 10)
  -q, --quiet            print only the summary and failures
  -V, --version          print the version
  -h, --help             print this
";

fn main() -> ExitCode {
    let opts = match parse(std::env::args().skip(1).collect()) {
        Ok(Some(o)) => o,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("castwright-plugin-fake: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let quiet = opts.quiet;
    let attach = opts.attach;
    let rt = tokio::runtime::Runtime::new().expect("a tokio runtime");
    let report = rt.block_on(async move {
        let fake = match Fake::start(opts).await {
            Ok(f) => f,
            Err(report) => return report,
        };
        if attach {
            // The plugin needs these to find us. The token goes only to --token-file.
            println!("CASTWRIGHT_API={}", fake.api_url());
        }
        fake.run().await
    });
    if quiet {
        for c in report
            .checks
            .iter()
            .filter(|c| c.outcome != castwright_plugin_fake::report::Outcome::Pass)
        {
            println!("{} {}: {}", c.outcome, c.step, c.detail);
        }
    }
    println!("{}", report.summary());
    if report.failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn parse(args: Vec<String>) -> Result<Option<Options>, String> {
    let mut it = args.into_iter();
    let mut dir = None;
    let mut o = Options::new("");
    let list = |v: String| -> Vec<String> {
        v.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let secs = |name: &str, v: String| -> Result<Duration, String> {
        v.parse::<f64>()
            .ok()
            .filter(|s| *s >= 0.0)
            .map(Duration::from_secs_f64)
            .ok_or_else(|| format!("{name} wants seconds, got `{v}`"))
    };
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("castwright-plugin-fake {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-q" | "--quiet" => o.quiet = true,
            "--attach" => o.attach = true,
            "--token-file" => o.token_file = Some(value(&a)?.into()),
            "--bind" => {
                let v = value(&a)?;
                o.bind = v
                    .parse()
                    .map_err(|_| format!("--bind wants addr:port, got `{v}`"))?;
            }
            "--grant" => o.grant = Some(list(value(&a)?)),
            "--providing" => o.providing = Some(list(value(&a)?)),
            "--action" => {
                let v = value(&a)?;
                let (id, json) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--action wants <id>=<json>, got `{v}`"))?;
                let params = serde_json::from_str(json)
                    .map_err(|e| format!("--action {id}: not JSON: {e}"))?;
                o.action_params.insert(id.to_owned(), params);
            }
            "--expect" => {
                let v = value(&a)?;
                let (m, n) = match v.split_once('=') {
                    Some((m, n)) => (
                        m.to_owned(),
                        n.parse()
                            .map_err(|_| format!("--expect {m}: `{n}` isn't a count"))?,
                    ),
                    None => (v, 1),
                };
                o.expect.push((m, n));
            }
            "--observe" => o.observe = secs(&a, value(&a)?)?,
            "--hello-timeout" => o.hello_timeout = secs(&a, value(&a)?)?,
            "--" => {
                let cmd: Vec<String> = it.by_ref().collect();
                if cmd.is_empty() {
                    return Err("nothing after --".into());
                }
                o.command = Some(cmd);
            }
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ if dir.is_none() => dir = Some(a),
            _ => return Err(format!("one plugin folder at a time; `{a}` is extra")),
        }
    }
    o.plugin_dir = dir.ok_or("which plugin? give its folder")?.into();
    if o.attach && o.command.is_some() {
        return Err("--attach starts nothing; drop the command after --".into());
    }
    if o.token_file.is_some() && !o.attach {
        return Err("--token-file is for --attach; a managed plugin gets its own".into());
    }
    Ok(Some(o))
}
