<p align="center">
  <img src="assets/logos/icon.svg" alt="Castwright" width="128">
</p>

# Castwright

A live streaming and production app for streamers, DJs and VJs — built around one rule: **the stream stays up.**

It started as "OBS crashed mid-set again" and turned into an actual project. A source dies, a browser overlay hangs, a plugin falls over — the program output keeps rolling and the dead piece shows as offline. Crash isolation beats features.

> **Status: pre-1.0, in use.** The engine runs a real bench stream to Twitch and YouTube, driven by the Qt [desk](https://github.com/castwright/desk). Expect rough edges and frequent releases, and pin a version if you depend on one.

## What it's for

- **Crash isolation.** Sources — browser, camera, screen capture, Syphon, NDI — run as isolated child processes. One dies, the program doesn't.
- **Native multistream.** Encode once per canvas → fan out to Twitch, YouTube, SRT, NDI and a local recording. Each destination gets its own buffer and reconnect, so one flaky platform never takes down the others.
- **Headless engine, UI as a client.** Everything the desktop app does goes through the public API, so scripts, a tablet browser and a Stream Deck get the same power.
- **obs-websocket compatible.** Existing Stream Deck, Touch Portal and Streamer.bot setups keep working.
- **Hot-plug safe.** Interfaces, cameras and network feeds drop and come back without a restart.
- **Light on the GPU.** Built to fit a 4 GB integrated GPU — measured, not guessed.
- **Stream events and overlays, built in.** Twitch and YouTube follows, subs, gifts, bits, Super Chats and memberships feed a hit list, stream totals, goals, an alert box, a gifter leaderboard and end-of-stream credits. The engine serves these as overlay pages, themed with the same tokens as the desk.
- **Imports from OBS.** `castwright-engine import-obs` turns an OBS scene collection into a Castwright config, and the import notes tell you what didn't carry over.

What it isn't: an OBS clone. Scope comes from real rigs — a repair bench, a DJ booth, a venue stream over SRT — and the answer to everything else is no until it isn't.

## Stack

| Layer | Choice |
|---|---|
| Language | Rust |
| Media | GStreamer (`gstreamer-rs`) — capture, hardware encode/decode, SRT, RTMP |
| Compositor | wgpu + WGSL — Vulkan on Linux, Metal on macOS |
| Control API | tokio + axum over WebSocket |
| Desk | Qt (PySide6), in [castwright/desk](https://github.com/castwright/desk) |

**Platforms:** Linux (KDE Plasma Wayland) first, then macOS (Apple Silicon and Intel). Windows comes later, as its own phase.

## Build it

There are no prebuilt engine binaries yet, so build from source. You need Rust (stable) and GStreamer's development packages. On Debian or Ubuntu:

```bash
sudo apt install pkg-config libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad
cargo build --release -p castwright-engine
```

Hardware encode wants your GPU's VA-API (Linux) or VideoToolbox (macOS) plugins. The compositor needs a Vulkan or Metal driver. If a config has scenes to draw and there is no driver, the engine refuses to start and tells you which one to install.

## License

Castwright is [AGPL-3.0-or-later](LICENSE), with an [additional permission](LICENSE-NDI-EXCEPTION.md) for use with the NDI® runtime. The plugin SDK will be MIT OR Apache-2.0 once it exists.

Contributions need a DCO sign-off (`git commit -s`). There's no CLA.

## NDI

NDI support uses the NDI runtime, which Castwright doesn't bundle — install it from [ndi.video](https://ndi.video) if you want NDI sources or output. Without it, Castwright runs normally with NDI hidden.

NDI® is a registered trademark of Vizrt NDI AB.
