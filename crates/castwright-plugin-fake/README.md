# castwright-plugin-fake

A fake Castwright engine for a plugin's CI. It speaks the plugin side of the [plugin API v1](../../docs/plugin-api.md), runs a scripted conformance suite against your plugin, and exits non-zero when anything fails. No GPU, no GStreamer, no real engine — one binary with the v1 JSON Schemas built in.

It's MIT OR Apache-2.0, like the spec, so a plugin under any licence can run it.

## Run it

```bash
castwright-plugin-fake path/to/your-plugin
```

The folder holds your `castwright-plugin.toml`, and its name has to be the manifest's `id`. The fake starts the plugin from `[run]` the way the engine does: in that folder, with `CASTWRIGHT_API`, `CASTWRIGHT_PLUGIN_ID`, `CASTWRIGHT_PLUGIN_TOKEN_FILE` and `CASTWRIGHT_PLUGIN_API` set. To start a build that isn't where `[run]` points, put it after `--`:

```bash
castwright-plugin-fake ./plugin --expect chat.publish -- ./bin/duplexchat --castwright
```

An attach-only plugin, or one you'd rather start yourself:

```bash
castwright-plugin-fake ./plugin --attach --bind 127.0.0.1:4466 --token-file /tmp/token
```

It prints `CASTWRIGHT_API=…` and waits up to 10 s for the plugin to connect with the token from `/tmp/token`.

## What it checks

| Step | Passes when |
|---|---|
| manifest | `castwright-plugin.toml` fits `manifest.schema.json`, the folder is named for its id, and every action's params schema compiles |
| start | the plugin starts (managed), or the fake is listening (attach) |
| connect | it opens `/ws` with `Authorization: Bearer <token>`. `?token=` works, with a warning |
| hello | `plugin.hello` comes first, within 10 s, fits the schema, and matches the manifest: id, version, `api`, and nothing offered that the manifest doesn't declare or the grant doesn't cover |
| health | the manifest's `health` path answers 2xx on the hello's `base_url` |
| every call | it holds the scope (`granted`), the params fit the schema, `data.set` stays under `plugin.<id>.*`, and chat and Twitch/YouTube events come only from slots it holds (`providing`). A drop the engine would answer `accepted: false` is a warning; a call the engine would refuse is a failure |
| forward-compat | an event it doesn't know, and a `plugin.providers` with an extra field, don't make it hang up |
| actions | every action it offers answers `plugin.action` within 5 s, with a result or an error. The first one is called a second time as an event rule calls it, with a `trigger` field, and has to answer that too |
| connection | the socket stays open, and the process stays up, until shutdown |
| expect | each `--expect <method>[=N]` was called at least N times |
| shutdown | after `plugin.shutdown` it exits within `grace_ms` (2 s). A non-zero exit status is a warning |
| token | it never printed its token |

An action's params come from `--action <id>=<json>`, else the first entry of its params schema's `examples`, else `{}`.

## Options

| Option | Does |
|---|---|
| `--attach` | Start nothing; wait for the plugin |
| `--token-file <path>` | With `--attach`: write the token here, mode 0600 |
| `--bind <addr:port>` | Listen here. Default `127.0.0.1:0`, any free port |
| `--grant <scopes>` | The grant, comma-separated. Default: the manifest's permissions |
| `--providing <slots>` | Provider slots, comma-separated. Default: every chat and events slot the grant allows |
| `--action <id>=<json>` | Params for that action's call |
| `--expect <method>[=N]` | Fail unless the plugin called `<method>` at least N times |
| `--observe <secs>` | How long to watch it publish before calling actions. Default 2 |
| `--hello-timeout <secs>` | Default 10 |
| `-q`, `--quiet` | Only the summary and what didn't pass |

Under GitHub Actions, failures and warnings also show as annotations.

## In CI

Binaries for Linux, macOS and Windows are on each `castwright-plugin-fake-v*` release, named for their target:

| Target | Asset |
|---|---|
| Linux x86_64 | `castwright-plugin-fake-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `castwright-plugin-fake-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Apple silicon | `castwright-plugin-fake-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `castwright-plugin-fake-x86_64-apple-darwin.tar.gz` |
| Windows x86_64 | `castwright-plugin-fake-x86_64-pc-windows-msvc.zip` |

Each has a `.sha256` beside it. A Go plugin's workflow, say:

```yaml
- name: Plugin conformance
  env:
    VERSION: 0.1.0
  run: |
    f=castwright-plugin-fake-x86_64-unknown-linux-gnu.tar.gz
    curl -fsSLO "https://github.com/castwright/castwright/releases/download/castwright-plugin-fake-v${VERSION}/$f"
    curl -fsSLO "https://github.com/castwright/castwright/releases/download/castwright-plugin-fake-v${VERSION}/$f.sha256"
    sha256sum -c "$f.sha256"
    tar -xzf "$f"
    go build -o plugin/duplexchat .
    ./castwright-plugin-fake plugin --expect chat.publish
```

Or from a checkout of this repo: `cargo run -p castwright-plugin-fake -- <plugin-dir>`.

## Not covered

The fake is the plugin's side of v1 only. It doesn't simulate the HTTP mirrors (`POST /stream-events`, `POST /data`): they answer 501 with a warning. State reads (`status.get` and friends) answer `{}`. It doesn't restart a plugin after a crash, run the health check on a timer, or test reconnects. Those are the engine's supervisor (#235), and its own tests cover them.

See [`examples/plugins/echo`](../../examples/plugins/echo) for a plugin that passes.
