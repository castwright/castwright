---
hide:
  - navigation
---

# Castwright

A live streaming and production app built around one rule: **the stream stays up.**

Sources run as their own processes. A camera drops, a browser overlay hangs, a plugin falls
over — Program keeps rolling and the dead piece shows as offline until it comes back.

!!! note "Pre-1.0, in use"
    The engine runs a real bench stream to Twitch and YouTube every week, driven by the
    [booth](https://github.com/castwright/booth). Expect rough edges and frequent releases.
    Ubuntu 26.04 is the supported platform; the macOS build works, but Mac work is paused.

## Start here

<div class="grid cards" markdown>

-   **Getting started**

    ---

    Install the engine and the booth, write a first config with a camera and a scene, test
    the Twitch push without going on air, then go live.

    [:octicons-arrow-right-24: Getting started](getting-started.md)

-   **Using the booth**

    ---

    Every panel, the scene editor, going live and ending, keyboard shortcuts, plugins, themes
    and docks.

    [:octicons-arrow-right-24: The booth](booth.md)

-   **Sources and cameras**

    ---

    USB cameras, capture cards, screens and windows, SRT and RTSP network cameras, browser
    pages — and the camera controls the engine drives itself.

    [:octicons-arrow-right-24: Sources](sources.md)

-   **Audio**

    ---

    Mix buses, headphone monitoring, music that ducks under the mic, a noise gate and RNNoise
    on the mic strip.

    [:octicons-arrow-right-24: Audio](audio.md)

-   **Scenes that switch themselves**

    ---

    Per-scene rules — after a timer, when a camera drops, when an app gets focus — plus cuts
    and fades.

    [:octicons-arrow-right-24: Switch rules](auto-switch.md)

-   **Ending the stream, and after**

    ---

    One hold for the outro, the credits, a raid and going off air. Then the recording can upload
    itself to YouTube, SoundCloud and Mixcloud.

    [:octicons-arrow-right-24: Ending the stream](end-stream.md) ·
    [Uploading recordings](uploads.md)

</div>

## How it fits together

- **The engine** (`castwright-engine`) is headless. It runs the sources, the compositor, the
  mixer, the encoders and the outputs, and serves an HTTP and WebSocket API.
- **The booth** is the desktop app you drive the show from. Everything it does goes through
  that API, so a script, a tablet browser or a Stream Deck can do the same.
- **The config** is one TOML file, `~/.config/castwright/castwright.toml`. Most of it also
  changes live through the API, on air.
- **Encode once, send everywhere.** One encode feeds Twitch, YouTube (or any RTMP(S) platform)
  and a local recording. Each destination reconnects on its own, so one flaky platform
  doesn't take down the others.
- **Stream events and overlays are built in:** follows, subs, bits, Super Chats, tips, an
  alert box, goals, a leaderboard, polls, credits. See [Alerts](alerts.md) and
  [Polls](polls.md).
- **Audio on its own, too.** Program's sound can feed an [internet radio](radio.md) server, with
  or without video.

## Coming from OBS?

`castwright-engine import-obs` turns an OBS scene collection into a Castwright config and
tells you what didn't carry over. The engine also speaks obs-websocket, so a Stream Deck,
Touch Portal or Streamer.bot setup keeps working. How it measures up on the same bench:
[OBS vs Castwright](benchmarks/obs-vs-castwright.md).

## Help and source

- Something wrong or missing? [Open an issue](https://github.com/castwright/castwright/issues).
- Every page has an edit button — the docs live in the repo, next to the code they describe.
