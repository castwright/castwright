<p align="center">
  <img src="assets/logos/icon.svg" alt="Castwright" width="128">
</p>

# Castwright

A live streaming and production app — built around one rule: **the stream stays up.**

It started as "OBS crashed mid-set again" and turned into an actual project. A source dies, a browser overlay hangs, a plugin falls over — the program output keeps rolling and the dead piece shows as offline. Crash isolation beats features.

> **Status: pre-1.0, in use.** The engine runs a real bench stream to Twitch and YouTube, driven by the Qt [booth](https://github.com/castwright/booth). Expect rough edges and frequent releases, and pin a version if you depend on one.

## What it's for

- **Crash isolation.** Sources — browser pages, cameras and capture cards, screen and window capture, SRT and RTSP network cameras — run as isolated child processes. One dies, the program doesn't.
- **Native multistream.** Encode once per canvas → fan out to Twitch, YouTube (or any RTMP(S) platform) and a local recording. Each destination gets its own buffer and reconnect, so one flaky platform never takes down the others. A Wi-Fi dropout of up to 10 seconds costs delay, not frames, and a slow uplink steps the bitrate down until it clears ([docs/streaming.md](docs/streaming.md)).
- **Headless engine, UI as a client.** Everything the desktop app does goes through the public API, so scripts, a tablet browser and a Stream Deck get the same power.
- **obs-websocket compatible.** Existing Stream Deck, Touch Portal and Streamer.bot setups keep working.
- **Hot-plug safe.** Interfaces, cameras and network feeds drop and come back without a restart. The log says when each one went down and how long it was out, and preflight warns when a live mic sends pure digital silence — a wireless transmitter that's off, say. A mic that keeps failing the same way backs off to one try every 2 minutes ([docs/audio.md](docs/audio.md#when-a-mic-wont-open)). A Bluetooth mic's battery shows on its strip with a warning before it dies, and a wireless receiver whose transmitter has gone says so ([docs/audio.md](docs/audio.md#mic-batteries)).
- **A mixer with buses.** Program plus named buses, each its own mix of the same strips with pre- or post-fader sends, and a bus can play out a device of its own. Headphones get a built-in monitor bus with OBS's three monitor modes per strip. Music ducks under the mic and comes back when you stop talking. A guest send gives a co-host on Discord your mic and the music without their own voice coming back, and one app — Spotify, Discord — can be its own strip. A mic strip can take a noise gate, a compressor and RNNoise noise suppression (the `.deb` carries the RNNoise plugin, since Ubuntu doesn't package it). Program has a master section, off by default: master gain, a slow loudness control that rides toward -14 LUFS, and a true-peak limiter at -1 dBTP, so a quiet stream comes up to what YouTube and Twitch expect without clipping. A camera whose picture runs ahead of its mic can be held back to match. All of it changes live, on air, and the changes are saved to the show file. See [docs/audio.md](docs/audio.md).
- **Camera controls in the engine.** A USB camera's exposure, white balance, focus and the rest come straight from the kernel, with no `v4l2-ctl` needed. The EMEET PIXY's tracking, gesture and privacy modes come over its HID interface, and a Mevo's exposure, white balance, zoom and pan over its own control channel. USB camera settings are saved on the source and set again every time it starts. See [docs/sources.md](docs/sources.md#camera-controls).
- **Scene switch rules and transitions.** A scene can switch away by itself: after so many seconds, when a camera drops, when an app gets focus, or when the scope arm swings in or parks (a camera watching the bench). How a switch looks — a cut or a fade — is set per scene or for the whole show, and switches by hand use it too. See [docs/auto-switch.md](docs/auto-switch.md).
- **Light on the GPU.** Built to fit a 4 GB integrated GPU — measured, not guessed.
- **Stream events and overlays, built in.** Twitch follows, subs, gifts and bits, YouTube subscribers, Super Chats and memberships — plus merch purchases and tips from [StreamElements](docs/streamelements.md), [Streamlabs](docs/streamlabs.md), [Ko-fi and Buy Me a Coffee](docs/relay.md), and [Patreon](docs/relay.md) pledges — feed a hit list, stream totals, goals, [an alert box](docs/alerts.md), a gifter leaderboard, a ticker, a counter strip and end-of-stream credits, which thank every Patreon patron by tier too. A rule can send an event to a plugin's action — an emote explosion on a sub, say ([docs/alerts.md](docs/alerts.md#plugin-effects)). A [marker](docs/markers.md) from a deck key or a mod's `!clip` saves the moment and drops a Twitch marker too. After the stream, each marker becomes a [clip](docs/clips.md) cut from the recording, with a vertical version for Shorts if you set one up, to keep, trim or drop on a review page. Clips don't upload. After the stream, a [recap](docs/recap.md) sums up who showed up and drafts YouTube chapters from your scenes and markers. [Viewer points](docs/points.md) work on Twitch and YouTube both — earned by chatting, following, subbing, cheering and raiding, kept in a ledger that can be rolled back, and spent by plugins. Viewers can link their Twitch and YouTube accounts into one wallet, and a leaderboard overlay shows the top of it. [A poll](docs/polls.md) runs on Twitch and YouTube at once, and viewers vote in the poll their app already shows, with one combined result on stream. On a [bench stream](docs/bench.md), a job card shows what's on the bench and where it's at, `!volts`, `!amps` and `!temp` answer from the live meters, and viewers bet points on "Will it live?". The engine serves these as overlay pages, themed with the same tokens as the booth. No third-party overlay service needed for the basics.
- **The whole recording, uploaded for you.** Once the stream ends, the recording can go up on its own: video to YouTube, audio to SoundCloud and Mixcloud, trimmed to the time you were live. Off until you set it up ([docs/uploads.md](docs/uploads.md)).
- **Internet radio.** Program's audio can go to an Icecast or SHOUTcast server, with or without a video stream ([docs/radio.md](docs/radio.md)).
- **Ad breaks and endings.** Twitch ad breaks get a countdown, a snooze button and a scene of their own if you want one ([docs/ads.md](docs/ads.md)). Ending the stream can run the outro, the credits and a raid before it goes off air ([docs/end-stream.md](docs/end-stream.md)). The credits close with the open-source tools behind the stream and your own logos.
- **Themes you can share.** A theme is data — design tokens and a little CSS, never script — and the engine checks every one before it serves it. A `.cwtheme` package brings its own fonts and images along. See [themes/README.md](themes/README.md).
- **A Stream Deck plugin.** Go live, cut scenes, mute the mic, throw up the BRB slate, tick off the hit list, call a plugin's action, and see at a glance whether anything's down. It lives in [`streamdeck/`](streamdeck/) and ships as its own `streamdeck-v*` release.
- **Scoped API tokens.** Every route and method needs a scope, so a Stream Deck or an overlay box gets only what it uses — not the keys to the whole show.
- **Imports from OBS.** `castwright-engine import-obs` (or the API) turns an OBS scene collection into a Castwright config, and the import notes tell you what didn't carry over.
- **Plugins, out of process.** A plugin is its own program, in any language, talking to the engine over the API with its own scoped token. Nothing loads into the engine, so a plugin that falls over can't take the stream with it. The engine supervises them, restarts them, and serves their pages as `plugin://` browser sources and docks; the booth's plugin manager shows what each one asks for before anything's granted. The contract is the [v1 spec](docs/plugin-api.md). The first ones are [Chatwright](https://github.com/castwright/chatwright) (Twitch and YouTube chat, with replies) and [Announcewright](https://github.com/castwright/announcewright) (one go-live post to Discord, Bluesky, Threads, Facebook, Instagram, Twitch and YouTube). [Spritewright](https://github.com/castwright/spritewright) puts chat avatars and emote effects on screen, and [Questwright](https://github.com/castwright/questwright), an idle RPG for your viewers, has one that passes on tips and going live. The chat stream comes from Chatwright, not the engine — while live the engine hands plugins YouTube's chat as it arrives (`chat:feed:youtube`), but what's shown is Chatwright's. So want Kick, TikTok or Instagram chat? That's a [Chatwright platform request](https://github.com/castwright/chatwright/issues?q=label%3Aplatform), not a Castwright one.

<p align="center">
  <img src="docs/screenshots/overlay-alert-gift.png" alt="Alert box: Gifty gifted 20 subs" width="420">
  <img src="docs/screenshots/overlay-leaderboard-session.png" alt="Top gifters leaderboard across Twitch and YouTube" width="300">
</p>
<p align="center">
  <img src="docs/screenshots/overlay-goal-subs.png" alt="Sub goal bar, 21 of 50" width="560">
</p>

What it isn't: an OBS clone. Scope comes from one real rig — a repair bench — and the answer to everything else is no until it isn't.

## Against OBS

We've run OBS and Castwright head to head on the bench seven times, with the same encode and the same measurements, and fixed what the early runs found.

- **At 720p** (the first five runs), Castwright ended up level with OBS on what viewers get and on CPU, and the whole bench ran 15–23 points lighter with it. It spends a little more video-encoder time. On matched pages it used about 97 MiB more memory.
- **At 1080p with more overlays** (2026-12-27, engine 0.1.132), it used 1.40 cores to OBS's 1.30. Three days earlier that was 2.14; [painting the animated pages on the GPU](docs/sources.md#browser-sources) and [cheaper USB cameras](docs/sources.md#usb-cameras-set-the-frame-rate) closed most of it. It still used about 350 MiB more memory.
- **On the picture,** OBS fell behind for a whole round six times in twenty-three, including all four rounds of the latest run. It repeated a sixth to a quarter of its camera frames while its stream still showed 30 fps. Castwright hasn't done that, though in one overnight run its camera held still between keyframes; the same two hours on the next build came back clean.

Full numbers, method and caveats: [docs/benchmarks/obs-vs-castwright.md](docs/benchmarks/obs-vs-castwright.md).

## What's in here

| Path | What it is |
|---|---|
| [`crates/castwright-engine`](crates/castwright-engine) | The engine binary — the supervisor that keeps units running, platform readers (Twitch, YouTube, StreamElements, Streamlabs, the relay) and the CLI (`control-url`, `overlay-token`, `import-obs`, `set-stream-key`, `set-radio-password`, `auto-switch`, the `*-login` and `*-status` commands) |
| [`crates/castwright-core`](crates/castwright-core) | The core model — scenes, sources, outputs, stream events, goals, themes and the config. No media, no network |
| [`crates/castwright-media`](crates/castwright-media) | GStreamer pipelines for sources, the mixer and outputs, each wrapped as a supervised unit |
| [`crates/castwright-compositor`](crates/castwright-compositor) | The wgpu program compositor — every layer of the program in one render pass |
| [`crates/castwright-browser`](crates/castwright-browser) | The browser-source helper: renders pages off screen into shared memory, in its own process |
| [`crates/castwright-api`](crates/castwright-api) | The HTTP/WebSocket control API, obs-websocket shim and overlay pages |
| [`crates/castwright-mevo`](crates/castwright-mevo) | A Mevo camera's control channel and mDNS status, plus the `mevo-ctl` tool |
| [`crates/castwright-relay`](crates/castwright-relay) | A small public webhook relay for Ko-fi, Buy Me a Coffee and Patreon — published as `ghcr.io/castwright/castwright-relay` |
| [`crates/castwright-plugin-fake`](crates/castwright-plugin-fake) | A fake engine that runs the plugin API conformance suite against a plugin, for a plugin's own CI — its own `castwright-plugin-fake-v*` release |
| [`examples/plugins/echo`](examples/plugins/echo) | The reference plugin: publishes test chat and answers an `echo` action |
| [`streamdeck/`](streamdeck/) | The Stream Deck plugin (TypeScript) |
| [`themes/`](themes/) | The built-in `dark` and `light` themes, and how to make your own |
| [`schemas/plugin/v1/`](schemas/plugin/v1/) | JSON Schemas for the plugin API |

The booth — the desktop app you run the show from — is its own repo: [castwright/booth](https://github.com/castwright/booth). So are the plugins: [Chatwright](https://github.com/castwright/chatwright), [Announcewright](https://github.com/castwright/announcewright), [Spritewright](https://github.com/castwright/spritewright) and [Questwright](https://github.com/castwright/questwright).

## Docs

The friendly way in is the docs site, **[castwright.github.io/castwright](https://castwright.github.io/castwright/)**: getting started, then every page below with search. The same pages live in [`docs/`](docs/).

- [Plugin API, v1](docs/plugin-api.md) — the contract between the engine, plugins and the clients that manage them
- [Sources](docs/sources.md) — RTSP cameras, camera controls (USB, PIXY, Mevo), and the browser source's GPU paint and reload
- [Audio](docs/audio.md) — mix buses, headphone monitoring, ducking, the mic's filters (noise gate, noise suppression, compressor), program loudness, lining up sound and picture, and mic batteries
- [Encoders and a shaky uplink](docs/streaming.md) — size and frame rate, riding out dropouts, adaptive bitrate
- [Polls](docs/polls.md) — one poll on Twitch and YouTube, the overlay, and why a platform might sit one out
- [Recap and VOD chapters](docs/recap.md) — who showed up, chapters for the YouTube VOD, and drafts for Twitch and Discord
- [Stream markers](docs/markers.md) — saving a moment from the deck, the API or `!clip`, and Twitch's own markers
- [Clips](docs/clips.md) — clips cut around markers after the stream, vertical crops, and the review page
- [Uploading recordings](docs/uploads.md) — the recording to YouTube, SoundCloud and Mixcloud once the stream ends
- [Twitch ad breaks](docs/ads.md) — the countdown, snoozing, and a scene for the break
- [Ending the stream](docs/end-stream.md) — one hold for the outro, the credits, a raid and going off air
- [Viewer points](docs/points.md) — earning on Twitch and YouTube, the chat commands, linking accounts, the ledger and rollbacks, the leaderboard overlay, and spending from a plugin
- [Bench streams](docs/bench.md) — the job card overlay, the four statuses, `!volts`, `!amps` and `!temp` in chat, and "Will it live?" predictions
- [DJ streams](docs/dj.md) — now playing read off Pioneer CDJs, `!id` in chat, and a tracklist that becomes VOD chapters
- [Internet radio](docs/radio.md) — Program's audio to an Icecast or SHOUTcast server, with or without a video stream
- [Switch rules and transitions](docs/auto-switch.md) — per-scene rules, cuts and fades, the arm detector and window focus
- [The alert box](docs/alerts.md) — which events alert, the page options, and moving from StreamElements alerts
- [The YouTube output](docs/youtube-output.md) — broadcasts Castwright makes, and the latency trade-off
- [Signing in to YouTube](docs/youtube-sign-in.md) — and [YouTube's daily API quota](docs/youtube-sign-in.md#daily-quota): it covers roughly 5.5 hours of full-speed chat a day. Past that the engine slows down, then stops reading YouTube chat, Super Chats and counts. The video keeps going
- [StreamElements tips and purchases](docs/streamelements.md)
- [Streamlabs tips](docs/streamlabs.md)
- [Ko-fi, Buy Me a Coffee and Patreon through castwright-relay](docs/relay.md)
- [Themes](themes/README.md)
- [Stream Deck plugin](streamdeck/README.md)
- [OBS vs Castwright on the bench](docs/benchmarks/obs-vs-castwright.md) — the A/B run: method, numbers and how to rerun it
- [Privacy policy](PRIVACY.md)
- [Contributing](CONTRIBUTING.md)

## Stack

| Layer | Choice |
|---|---|
| Language | Rust |
| Media | GStreamer (`gstreamer-rs`) — capture, hardware encode/decode, SRT, RTSP, RTMP |
| Compositor | wgpu + WGSL — Vulkan on Linux, Metal on macOS |
| Control API | tokio + axum over WebSocket |
| Booth | Qt (PySide6), in [castwright/booth](https://github.com/castwright/booth) |

**Platforms:** Linux (KDE Plasma on Wayland, Ubuntu 26.04) is the one that runs the show. The macOS engine builds and ships, but Mac work is paused at what's merged ([#349](https://github.com/castwright/castwright/issues/349)), so it gets far less use. Windows isn't started ([#206](https://github.com/castwright/castwright/issues/206)).

## Install

Engine releases are on the [releases page](https://github.com/castwright/castwright/releases): a `.deb` for Ubuntu 26.04 (amd64), a macOS bundle (universal: Apple silicon and Intel, macOS 15 or later) and `SHA256SUMS`. The files are built after the release is published, and the macOS bundle can turn up later than the `.deb` — or not at all. If the commands below say `no assets to download` or `no assets match the file pattern`, the newest release doesn't have that file: find one on the releases page that does, and put its tag after `download`, like `gh release download v0.1.113 --repo …`. The booth has its own installers on [its releases page](https://github.com/castwright/booth/releases); its `.deb` depends on `castwright-engine`.

### Ubuntu

```bash
gh release download --repo castwright/castwright --pattern 'castwright-engine_*_amd64.deb' --pattern SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
sudo apt install ./castwright-engine_*_amd64.deb
castwright-engine --version
```

apt pulls in the GStreamer plugins (VA-API is in `gstreamer1.0-plugins-extra` on 26.04), PipeWire and the Vulkan driver. The engine and the CEF browser-source helper live in `/usr/lib/castwright`, with `/usr/bin/castwright-engine` pointing there.

To run the engine as a service, put your config at `~/.config/castwright/castwright.toml` and turn on the user unit. It isn't on after install. Extra variables (`CASTWRIGHT_BIND`, `CASTWRIGHT_PLATFORMS`, …) go in `~/.config/castwright/engine.env`, one `NAME=value` a line.

```bash
systemctl --user enable --now castwright-engine
journalctl --user -u castwright-engine -f
```

**Switch rules** are opt-in, per scene ([docs/auto-switch.md](docs/auto-switch.md)). The scope arm rules need an `[auto_switch]` table: it watches a camera for the arm swinging in or parking. Calibrate the arm on the running engine — `castwright-engine auto-switch calibrate in` with the arm over the work, `calibrate parked` with it parked, `auto-switch status` to see what it sees. `focus` rules need the `castwright-focus` KWin script the package installs: turn it on in System Settings → Window Management → KWin Scripts.

### macOS

```bash
gh release download --repo castwright/castwright --pattern 'castwright-engine-*-macos-universal.tar.gz' --pattern SHA256SUMS
shasum -a 256 --check --ignore-missing SHA256SUMS
tar -xzf castwright-engine-*-macos-universal.tar.gz
sudo mkdir -p /usr/local/lib/castwright
sudo ditto castwright-engine-*-macos-universal /usr/local/lib/castwright
sudo ln -sf /usr/local/lib/castwright/castwright-engine /usr/local/bin/castwright-engine
castwright-engine --version
```

It's the full engine — cameras and capture cards, screens, CoreAudio inputs, the Metal compositor, VideoToolbox H.264/HEVC, RTMP, SRT cameras and recordings — with GStreamer inside the folder, so keep the folder together. It's signed with a Developer ID and notarized. Browser sources aren't on macOS, and Mac work is paused, so expect rough edges. The first camera or microphone source asks for permission; screen sources need Screen Recording in System Settings → Privacy & Security. The booth's macOS app can carry this bundle and start it for you.

## Build it

You need Rust (stable) and GStreamer's development packages. On Debian or Ubuntu:

```bash
sudo apt install pkg-config libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad
cargo build --release -p castwright-engine
```

`packaging/linux/build-deb.sh` and `packaging/macos/build-tarball.sh` make the release packages from a build; `.github/workflows/engine-packages.yml` runs them for each release.

Hardware encode wants your GPU's VA-API (Linux) or VideoToolbox (macOS) plugins. The compositor needs a Vulkan or Metal driver. If a config has scenes to draw and there is no driver, the engine refuses to start and tells you which one to install.

### A second engine for testing

Twitch and YouTube sign-ins live in the system keyring, under the service `castwright`. Twitch rotates its refresh token on every sign-in, and the engine writes the new one back. So a test engine on the same machine as your show engine would rewrite the show's sign-in. Two variables keep it out, and two more keep an engine off VA-API on a machine where it's suspect:

- `CASTWRIGHT_KEYRING_SERVICE=<name>` reads and writes every Twitch, YouTube, StreamElements, Streamlabs and relay sign-in under `<name>` instead. That covers the counts, chat, EventSub, `accounts.sign-in` and the `*-login` commands. The Twitch client ID then comes only from the config's `[twitch] client_id`. Stream keys don't move: a `stream_key_ref` names its own service, and `set-stream-key` stores under `castwright`. Radio passwords from `set-radio-password` do move.
- `CASTWRIGHT_PLATFORMS=off` leaves Twitch, YouTube, StreamElements, Streamlabs and the Ko-fi relay ([docs/relay.md](docs/relay.md)) out. No sign-in is read or written, the readers don't start, `status.platforms` shows them as `disabled`, and `accounts.sign-in` refuses with a reason.
- `CASTWRIGHT_COMPOSITOR_VA=off` keeps the compositor off VA-API. It reads the program back to system memory instead of rendering into VA frames. Without it, the compositor uses VA frames only when the encoders are VA too. With software encoders (`x264enc`, `x265enc`) it always reads back. Use it on a machine where VA is suspect (castwright/castwright#186). It doesn't change `CASTWRIGHT_VA_JPEG` or `CASTWRIGHT_VA_DMABUF`.
- `CASTWRIGHT_SOURCE_VA=off` keeps the sources off VA-API. SRT and RTSP cameras decode on the CPU (`avdec_h265`, `avdec_h264`), and window captures convert with `videoconvert`, so no source host opens a VA context. The encoders and the compositor still use VA. Use it on a machine where VA is suspect (castwright/castwright#186).

```bash
CASTWRIGHT_PLATFORMS=off CASTWRIGHT_BIND=127.0.0.1:4466 CASTWRIGHT_OBS_BIND=off castwright-engine
```

To push to Twitch without going on air — a soak, an ingest check — set `bandwidth_test = true` on the Twitch `[[output]]`. The engine connects with `?bandwidthtest=true` after the key, so Twitch takes the whole stream through ingest but the channel never goes live: no follower notifications, no go-live post. Preflight warns about it, `/live` lists it under `bandwidth_test`, and the output carries `"mode": "bandwidth-test"` in `/status`. Twitch only — another platform would refuse the key.

### Memory on Linux

glibc's malloc keeps freed memory in per-thread arenas and doesn't hand it back. Live, that showed up as resident memory climbing ~5 MiB a minute while the heap in use stayed flat (castwright/castwright#518). So on Linux with glibc the engine caps itself at 2 arenas at startup, checks the heap once a minute, and calls `malloc_trim` when it holds 32 MiB or more free. `stats.get` → `engine` shows the effect: `heap_free_mib` should stay flat. On the bench, an hour live on Twitch and YouTube held resident memory at 236–261 MiB with no `MALLOC_ARENA_MAX` set; the hour before the fix climbed from 439 to 747 MiB (castwright/castwright#530).

- `CASTWRIGHT_MALLOC_ARENA_MAX=<n>` sets the cap; `0` leaves glibc's default. A `MALLOC_ARENA_MAX` (or `GLIBC_TUNABLES=glibc.malloc.arena_max=…`) you set yourself wins.
- `CASTWRIGHT_MALLOC_TRIM_S=<seconds>` sets how often it checks; `0` turns trimming off.
- `CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB=<MiB>` sets the threshold; `0` trims every check. A trim holds the allocator's locks for a few milliseconds, which is why it doesn't run every time.

macOS and Windows use their own allocators, and neither setting does anything there.

## License

Castwright is [AGPL-3.0-or-later](LICENSE), with an [additional permission](LICENSE-NDI-EXCEPTION.md) for use with the NDI® runtime. The [plugin API spec](docs/plugin-api.md), its [JSON Schemas](schemas/plugin/v1/), the [conformance suite](crates/castwright-plugin-fake) and the [reference plugin](examples/plugins/echo) are MIT OR Apache-2.0, and so will the plugin SDK be, so plugins can be under any licence.

Contributions need a DCO sign-off (`git commit -s`). There's no CLA.

## NDI

There's no NDI support. The licence carries an [additional permission](LICENSE-NDI-EXCEPTION.md) for the NDI® runtime so it could be added later without relicensing.

NDI® is a registered trademark of Vizrt NDI AB.
