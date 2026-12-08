# Echo — the reference plugin

The smallest plugin that does every step a real one does, against the [plugin API v1](../../../docs/plugin-api.md). Copy it as a starting point; it's MIT OR Apache-2.0.

- Reads its token from `CASTWRIGHT_PLUGIN_TOKEN_FILE`. Never from the command line or the environment.
- Serves its HTTP side on a free loopback port: `/healthz`, and one browser source, `/card`, which shows the last text it echoed.
- Says `plugin.hello` first, with the token in the `Authorization` header.
- Does only what `granted` and `providing` allow. With a chat slot it publishes one test chat line. With `events:publish:external` it publishes one test donation (`test: true`, shown and never counted). With `data:write:own` it keeps a call count in `plugin.echo.calls`.
- Answers two actions: `echo` returns `{"echo": text}`, and `fail` always answers a 500, for testing callers.
- Ignores events and fields it doesn't know, and exits 0 on `plugin.shutdown` or SIGTERM.

It's in Rust because this repo is, but nothing here is Rust-specific. It depends on no Castwright crate: a plugin talks over the socket and never links against the engine.

## Try it against the fake engine

```bash
cargo build -p castwright-plugin-echo -p castwright-plugin-fake
target/debug/castwright-plugin-fake examples/plugins/echo --expect chat.publish -- target/debug/castwright-plugin-echo
```

This repo's CI runs that, and `tests/conformance.rs` runs the same suite under `cargo test`.

## Install it in a real engine

Put this folder at `<config>/castwright/plugins/echo/` with the `castwright-plugin-echo` binary beside `castwright-plugin.toml`, rescan, and enable it from the booth's plugin manager.
