# Getting started

This page takes you from nothing installed to live on Twitch: the engine, the booth, a first
config with a webcam and a window, a test push that never goes on air, then the real thing.
Every step has the commands to paste.

Two pieces do the work. The **engine** (`castwright-engine`) is a background process that owns
the cameras, draws the scenes, encodes and streams. It has no window. The **booth** is the
desktop app you run the show from — scenes, the mixer, the go-live button. It talks to the
engine and runs no media itself.

**What you need:**

- Ubuntu 26.04 (amd64). The show machine Castwright is built on runs KDE Plasma on Wayland.
- A USB webcam.
- A Twitch account and its stream key.
- A GPU with a Vulkan driver. The engine refuses to start without one when there are scenes
  to draw, and tells you which driver to install.

!!! note "macOS"
    The engine and the booth install on macOS too — see the README's Install section. Mac work
    is paused, so this page covers Ubuntu only.

## 1. Install the engine

Releases come from GitHub. These commands use the GitHub CLI, `gh`; if you'd rather not, grab
the same two files from the [releases page](https://github.com/castwright/castwright/releases)
in a browser and skip the download line.

1. Make a folder for the download and go into it:

    ```bash
    mkdir -p ~/Downloads/castwright-engine && cd ~/Downloads/castwright-engine
    ```

2. Download the `.deb` and the checksums, check them, and install:

    ```bash
    gh release download --repo castwright/castwright --pattern 'castwright-engine_*_amd64.deb' --pattern SHA256SUMS
    sha256sum --check --ignore-missing SHA256SUMS
    sudo apt install ./castwright-engine_*_amd64.deb
    ```

    `sha256sum` should print `OK` next to the `.deb`. If it says `FAILED`, stop — the download
    is broken or isn't what was published.

    !!! tip "If it says `no assets to download`"
        The newest release doesn't have its files — they're built after it's published, and some
        releases never got them. Find the newest one with a `.deb` on the
        [releases page](https://github.com/castwright/castwright/releases) and put its tag after
        `download`: `gh release download v0.1.113 --repo castwright/castwright …`. The booth's
        download in step 2 works the same way.

3. Check it's there:

    ```bash
    castwright-engine --version
    ```

    It prints `castwright-engine` and a version number.

apt pulls in what the engine needs: the GStreamer plugins, PipeWire and the Vulkan driver.
The package also installs a systemd user unit for the engine. It isn't turned on yet — that's
step 5.

## 2. Install the booth

The booth has its own releases. Its `.deb` depends on the engine package from step 1.

1. Make a separate folder — the booth's checksum file has the same name as the engine's:

    ```bash
    mkdir -p ~/Downloads/castwright-booth && cd ~/Downloads/castwright-booth
    ```

2. Download, check and install. The download line works the same way as before; the file is
   also on the booth's [releases page](https://github.com/castwright/booth/releases).

    ```bash
    gh release download --repo castwright/booth --pattern 'castwright-booth_*_amd64.deb' --pattern SHA256SUMS
    sha256sum --ignore-missing -c SHA256SUMS
    sudo apt install ./castwright-booth_*_amd64.deb
    ```

That puts **Castwright Booth** in the app menu and `castwright-booth` on the command line.
Don't open it yet — it needs a running engine to talk to.

## 3. Write a first config

The engine reads one TOML file. The systemd unit looks for it at
`~/.config/castwright/castwright.toml`, so put it there.

### Find your webcam

Plug the webcam in, then list the cameras by their stable names:

```bash
ls /dev/v4l/by-id/
```

You'll see one or more entries per camera. Use the one that ends in `-video-index0`. Its full
path is `/dev/v4l/by-id/` followed by that name. A `by-id` path stays the same when you plug
things in a different order; `/dev/video0` doesn't.

### Write the file

1. Make the folder and open a new file in a text editor:

    ```bash
    mkdir -p ~/.config/castwright
    nano ~/.config/castwright/castwright.toml
    ```

2. Paste this in, then change the `device` line to your webcam's path:

    ```toml
    schema_version = 1

    # The picture everything is drawn onto, and its frame rate.
    [canvas]
    width = 1920
    height = 1080
    fps = 60

    # The webcam.
    [[source]]
    id = "webcam"
    name = "Webcam"
    kind = "v4l2"
    device = "/dev/v4l/by-id/usb-Your_Webcam-video-index0"
    format = "mjpeg"
    width = 1920
    height = 1080
    fps = 30

    # A window from your desktop. You pick which one when the engine starts.
    [[source]]
    id = "game"
    name = "Game window"
    kind = "window-capture"

    # One scene: the window full screen, the webcam in the bottom-right corner.
    # Items stack bottom to top: the first one is at the back.
    [[scene]]
    id = "main"
    name = "Main"

      [[scene.items]]
      source = "game"
      transform = { x = 0.0, y = 0.0, width = 1920.0, height = 1080.0, fit = "contain" }

      [[scene.items]]
      source = "webcam"
      transform = { x = 1400.0, y = 760.0, width = 480.0, height = 270.0 }

    # One H.264 encode of the program.
    [[encoder]]
    id = "stream"
    codec = "h264"
    width = 1920
    height = 1080
    fps = 60
    bitrate_kbps = 6000

    # Twitch. The key itself is never in this file: stream_key_ref points at the keyring.
    [[output]]
    id = "twitch"
    name = "Twitch"
    encoder = "stream"
    kind = "rtmp"
    url = "rtmp://live.twitch.tv/app"
    stream_key_ref = "keyring:castwright/twitch"
    bandwidth_test = true
    ```

3. Save and exit: Ctrl+O, Enter, Ctrl+X.

What the pieces are:

- **`[[source]]`** is anything that makes a picture or sound. `kind = "v4l2"` is a Linux
  camera. `format = "mjpeg"` with `width`, `height` and `fps` asks the camera for 1080p at
  30 fps as MJPEG, which most USB webcams offer; leave those four lines out and the camera
  sends raw video at whatever it picks, which can be a faster rate than you need.
- **`kind = "window-capture"`** is one app window, picked through the desktop's
  screen-sharing portal.
- **`[[scene]]`** is a layout. Each `[[scene.items]]` places one source. `transform` is the
  box on the canvas in pixels, from the top-left corner. `fit = "contain"` scales the window
  to fit inside the box without stretching it.
- **`[[encoder]]`** turns the program into H.264. It never runs faster than the canvas, so
  60 fps out needs `fps = 60` on the canvas too. **`[[output]]`** sends an encoder
  somewhere — here, Twitch over RTMP.
- **`bandwidth_test = true`** pushes to Twitch without putting the channel on air. It stays
  on for the test in step 6, and comes out in step 7.

!!! note "Window capture"
    The first time the engine starts, the desktop shows its "share a window" picker. Pick the
    window you want on stream. The engine saves the choice, so later starts pick the same
    window with no prompt. The picker waits five minutes for an answer, then the engine
    tries again; preflight and the booth say which source is waiting. Window capture was written against KDE Plasma on Wayland. If the picker
    never shows on your desktop, delete the `game` source and its scene item, and carry on
    with just the webcam.

!!! tip "No mic yet"
    This config has no audio source, so the stream is silent. To add a mic, find its
    PipeWire node name — `wpctl status` lists the devices, and `wpctl inspect <id>` shows a
    device's `node.name` — then add a source and put it in the scene:

    ```toml
    [[source]]
    id = "mic"
    name = "Mic"
    kind = "pipewire-audio"
    node = "alsa_input.usb-Your_Mic-00.mono-fallback"
    ```

    ```toml
      [[scene.items]]
      source = "mic"
    ```

    The source goes with the other `[[source]]` blocks, the item under the scene's other
    items. [Audio](audio.md) covers the mixer, headphones and mic filters.

## 4. Store the stream key

The config only says where the key lives: `keyring:castwright/twitch`. Now put the key there.

1. Copy your stream key from Twitch's stream settings in the Creator Dashboard.
2. Run:

    ```bash
    castwright-engine set-stream-key twitch
    ```

3. Paste the key and press Enter. Nothing shows while you paste — that's on purpose.

It answers `stored as "keyring:castwright/twitch"`. The key is now in your desktop's system
keyring, under the service `castwright` and the name `twitch`. The word after
`set-stream-key` is that name, and it has to match the end of `stream_key_ref`.

!!! warning
    Never paste the key into the config file or a chat. `stream_key_ref` only takes a
    reference: `keyring:<service>/<name>` (or `env:<VARIABLE>`, which is for tests).

## 5. Start the engine and open the booth

Pick one way to run the engine. The systemd unit starts it at every login and restarts it if
it crashes. The foreground is handy the first time: the log is right there in the terminal.

=== "systemd"

    Turn the unit on and start it now:

    ```bash
    systemctl --user enable --now castwright-engine
    ```

    Watch its log:

    ```bash
    journalctl --user -u castwright-engine -f
    ```

    Press Ctrl+C to stop watching. The engine keeps running.

    The unit only starts when `~/.config/castwright/castwright.toml` exists. After you edit
    the config by hand, restart it:

    ```bash
    systemctl --user restart castwright-engine
    ```

    To stop it: `systemctl --user stop castwright-engine`.

=== "Foreground"

    Tell the engine where the config is and start it:

    ```bash
    CASTWRIGHT_CONFIG=~/.config/castwright/castwright.toml castwright-engine
    ```

    The log prints in the terminal. Leave the terminal open — closing it stops the engine.
    Ctrl+C stops it cleanly.

    After you edit the config by hand, stop it with Ctrl+C and run the same command
    again.

    !!! warning
        Without `CASTWRIGHT_CONFIG` the engine starts with an empty show and reads no file
        at all.

In the log, look for two lines:

- `config loaded`, with the number of sources and scenes.
- `castwright engine listening`, with `bind=127.0.0.1:4466`.

If the config has a mistake, the engine stops at once and the log says where:
`config isn't valid TOML at line …`, or `config has N problem(s):` followed by a list. Fix the
file and start it again.

If the window picker shows up, pick your window now.

### Open the booth

Open **Castwright Booth** from the app menu, or run `castwright-booth`. It connects to the
engine on this machine (`127.0.0.1:4466`) by itself, with the token the engine wrote to
`~/.local/state/castwright/api-token`. You should see the program picture, a **Main** scene
button, and the **Sources** panel with **Webcam** and **Game window** marked live.

If the booth asks for an address instead, run this and paste the link it prints:

```bash
castwright-engine control-url
```

!!! note "Edits save to the file"
    Changes you make in the booth's scene editor are saved straight into
    `castwright.toml`, with the previous version kept beside it as `castwright.toml.bak`.
    Hand edits need an engine restart; booth edits don't. Don't mix the two: a scene-editor
    edit writes the engine's copy of the config over any hand edit it hasn't loaded yet.
    Mixer levels and mutes save too, but only the keys they change, so they never undo a
    hand edit ([Changes stick](audio.md#changes-stick)).

## 6. Do a test push

With `bandwidth_test = true` still on the Twitch output, going live sends the full stream to
Twitch's ingest, but Twitch never puts the channel on air. No follower notifications, no
go-live post. It's the safe way to check the whole chain.

Going live never happens on its own — not when the engine starts, not when the booth
connects. You ask for it, from the booth or the API.

=== "Booth"

    The button on the right of the top bar reads **Go live**, with **hold** under it. Press and hold it for
    just over a second; a quick click does nothing, so a stray click can't take you live.

    Before it goes live, the engine runs its preflight checks. If something would make the
    stream fail or go out broken — a missing stream key, Twitch unreachable, the program
    scene's picture offline — it refuses, and the problems are listed under the bar in plain
    words. Fix them and hold again. The bandwidth test itself shows as a warning; that's
    expected, and it doesn't stop you.

    Once it's going, the button reads **LIVE** with a running clock. The booth says LIVE
    even in a bandwidth test — the engine is pushing, Twitch just isn't showing it.

=== "API"

    Every API call needs the engine's token. Load it into your shell:

    ```bash
    TOKEN=$(cat ~/.local/state/castwright/api-token)
    ```

    See what preflight thinks first, if you like:

    ```bash
    curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:4466/live/preflight
    ```

    Then go live:

    ```bash
    curl -s -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
      -d '{"live": true}' http://127.0.0.1:4466/live
    ```

    If preflight finds a fatal problem, the engine answers with status 409 and says what's
    wrong, and nothing starts. `{"live": true, "force": true}` goes live anyway — don't, until
    you know why it refused.

### Check it's healthy

Give it 30 seconds, then look.

**In the booth**, the **Destinations** panel lists **Twitch** and the **stream encoder**
feeding it, each with a state pill. Green **live** is what you want. Hover a row that isn't live to
see why. The **Stats** panel has frames lost per output and encoder.

**From the API**, `/live` says whether you're live, since when, and which outputs are
bandwidth tests:

```bash
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:4466/live
```

Look for `"live":true` and `"bandwidth_test":["twitch"]`.

`/status` has every part of the engine. This prints just the Twitch output:

```bash
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:4466/status \
  | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["units"]["twitch"], indent=2))'
```

What to look for:

- **`"state": "live"`** — connected and sending. `starting` is fine for the first few
  seconds. `offline` comes with a `reason`.
- **`"mode": "bandwidth-test"`** — the test is on, so the channel isn't public.
- **`kbps`** — near the encoder's `bitrate_kbps` (6000 here).
- **`frames_dropped`** — should stay at or near zero.
- **`backlog_ms`** — how far behind the push is. It should stay low. A short climb is a
  dropout the engine is riding out; while it's over a second the output reads `"link":
  "congested"`, and the encoder steps its bitrate down to fit. If it's congested most of the
  time, your upload can't carry `bitrate_kbps`: lower it. See
  [Encoders and a shaky uplink](streaming.md).

`/health` needs no token and only says the engine is up, with its version:

```bash
curl -s http://127.0.0.1:4466/health
```

### End the test

In the booth, hold the button (it reads **hold to end**) until it stops. You can have that run an
outro, credits and a raid first: see [Ending the stream](end-stream.md). Or:

```bash
curl -s -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"live": false}' http://127.0.0.1:4466/live
```

## 7. Go live, and stop

1. Open the config and delete the line `bandwidth_test = true` from the Twitch output:

    ```bash
    nano ~/.config/castwright/castwright.toml
    ```

2. Restart the engine so it reads the change: `systemctl --user restart castwright-engine`,
   or Ctrl+C and the same command again in the foreground.

3. Go live the same way as the test: hold **Go live** in the booth, or send
   `{"live": true}` to `POST /live`. Preflight runs again, and the bandwidth-test warning is
   gone.

4. Check `/live` or the booth's **Destinations** panel as before. `/live` no longer lists
   `bandwidth_test`, and the Twitch output in `/status` has no `mode`. You're on air.

5. To stop, hold the button until it ends (**hold to end**), or send `{"live": false}` to
   `POST /live`. The engine stops pushing to Twitch and keeps running, ready for next time.

!!! note
    Stopping the stream doesn't stop the engine. The cameras, scenes and booth stay up. To
    shut the engine down, `systemctl --user stop castwright-engine`, or Ctrl+C in the
    foreground.

## Where next

- [Sources](sources.md) — RTSP cameras, camera controls (exposure, white balance, focus),
  browser sources.
- [Audio](audio.md) — the mixer, headphones and buses, ducking, mic filters.
- [Auto scene switching](auto-switch.md) — rules that switch scenes for you, and transitions.
- [Alerts](alerts.md) — the built-in alert box overlay.
- [Polls](polls.md) — one poll across Twitch and YouTube.
- [YouTube output](youtube-output.md) — streaming to YouTube, with the broadcast set up for
  you.
- [YouTube sign-in](youtube-sign-in.md) — connecting your YouTube account, and the
  [daily quota](youtube-sign-in.md#daily-quota) to know about for long streams.
- [Relay](relay.md) — Ko-fi, Buy Me a Coffee and Patreon tips on stream.
