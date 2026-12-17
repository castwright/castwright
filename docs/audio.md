# Audio: buses, headphones, ducking and mic filters

Every source with audio gets a strip in the mixer. Program is the mix the encoders hear —
every strip feeds it, after its fader. Everything on this page is optional, and all of it
changes live, on air, through the API or a config edit.

## Buses

A `[[bus]]` is another mix of the same strips: headphones, a guest send. Each strip sends to
it from before its fader (`pre`) or after (`post`).

```toml
[[bus]]
id = "phones"
name = "Headphones"
device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
sends = { music = "post", mic = "pre" }
```

- **`device`** is where it plays: a PipeWire node name on Linux, a CoreAudio device's unique
  ID on macOS. Without one the bus mixes and meters but plays nowhere.
- **`pre`** is taken before volume and mute, so the fader doesn't move it. **`post`** is what
  Program gets from the strip, sync offset included.
- **A bus can't hold up Program.** Sends leave through a leaky queue, and a bus with a device
  plays through a unit of its own, so pulling the headphones fails and retries that unit
  only. On Linux it never falls back to another output — headphone audio must not land on the
  room speakers.
- `program` is built in; no bus can take that id. Buses follow rig profiles like sources do.

Over the API, `audio.get` / `GET /audio` lists the buses (with `peak_db`) and each strip's
`sends`. `peak_db` here and on strips is the loudest sample over the last 300–600 ms
(the current window and the one before), so a steady tone doesn't flicker to silence. `audio.set` / `POST /audio/{source}` takes `sends: {bus: "pre" | "post" | null}`.

## Headphones (the monitor)

`monitor` is a built-in bus for headphones, the same idea as OBS's audio monitoring. Each
strip has a monitor mode:

| Mode | Headphones | Stream |
|---|---|---|
| `off` (default) | no | yes |
| `monitor-only` | yes | no |
| `monitor-and-output` | yes | yes |

```toml
[audio.monitor]
device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
volume = 0.8     # master level, linear, 0–4
mute = false
modes = { music = "monitor-and-output", alerts = "monitor-and-output" }
```

- **Leave the mic `off`.** Hearing yourself late is worse than not hearing yourself at all.
- **A mode is a post-fader send to `monitor`,** so the strip's fader, mute and ducking all
  carry into the headphones. `monitor-only` also takes the strip out of Program.
- **`device`** works like a bus's: a PipeWire node name on Linux, a CoreAudio unique ID on
  macOS. Without one the monitor mixes and meters but plays nowhere.
- **The headphones run as their own unit, `bus:monitor`.** Unplug them and that unit retries
  with backoff while Program carries on. On Linux it never falls back to the room speakers.
  Changing the device restarts only that unit.
- No `[[bus]]` can take the id `monitor`.

Over the API: `audio.monitor.set` / `POST /monitor` `{device?, volume?, mute?}`
(`device: null` plays nowhere), and `audio.monitor.mode` / `POST /audio/{source}/monitor`
`{mode}`. Both need the `audio:monitor` scope. `audio.get` / `GET /audio` returns `monitor`
with its device, level, mute and `peak_db`, and each strip's `monitor` mode.

## Ducking

The music drops while the mic is talking, and comes back once it's been quiet for the hold
time. No sidechain needed:

```toml
[audio.ducking.music]
triggers = ["mic"]
amount_db = 12      # how far it drops; 0–60
threshold_db = -40  # a trigger above this, in dBFS, counts as talking
attack_ms = 100
hold_ms = 500
release_ms = 800
```

Those are the defaults; only `triggers` is needed. `enabled = false` keeps the settings and
leaves the strip at its fader. The gain ramps sample by sample, so it doesn't click.

- **Triggers are heard after their fader.** A muted mic ducks nothing.
- **It ducks with the fader:** Program and post-fader sends duck, pre-fader sends don't.
- **A deck key can flip it.** `audio.duck` / `POST /audio/{source}/ducking` `{enabled?}`
  (toggles when left out) needs only the `audio:duck` scope. The settings themselves go
  through `audio.set` as `ducking: {…}` (`null` clears), under `audio:write`. Each strip
  reports `ducking` and `ducked_db`, how far down it is right now.

## Mic filters

An ordered chain per strip, off unless set. It sits before the strip's fader, so meters,
sends and ducking triggers all hear the processed mic.

```toml
[audio.filters]
mic = [
  { type = "noise-suppression" },
  { type = "noise-gate", open_db = -38, close_db = -45 },
]
```

| Type | Settings (default) | What it does |
|---|---|---|
| `noise-gate` | `open_db` (-40), `close_db` (-48), `attack_ms` (5), `hold_ms` (250), `release_ms` (150) | Opens above `open_db`, closes once below `close_db` for `hold_ms`, and fades rather than cuts. |
| `noise-suppression` | `voice_threshold` (0, range 0–1) | RNNoise: steady noise — fans, a fume extractor — out of a voice. Above 0 it also mutes what isn't voice. |

`[audio.filters_off]` keeps switched-off filters with their settings, the same idea as video
`filters_off`. `audio.filters` / `GET /audio/filters` lists the kinds with their ranges.
`audio.set` takes `filters` and `filters_off`.

**The mic never goes silent because of a filter.** One that can't be built is left out,
logged, and named in the strip's `filters_dropped`, and the rest of the chain runs. RNNoise
comes from gst-plugins-rs, which Ubuntu doesn't package, so the engine `.deb` carries it
(`libgstrsaudiofx.so`, in `/usr/lib/castwright/gstreamer-1.0`). An engine built from source
doesn't have it: install gst-plugins-rs's `audiofx` plugin yourself, or `noise-suppression`
shows up in `filters_dropped` as not installed.

## Changes stick

A fader moved in the booth or over the API goes back into the show file the engine loaded,
about a second after the last change — and straight away when the engine stops (Ctrl-C or
SIGTERM). Restart it and the levels are where you left them. This needs engine 0.1.85 or
later; an older engine forgets mixer changes when it restarts.

- **Only the changed keys are written.** Comments, key order and everything else in the file
  stay as they are, including a hand edit made while the engine ran.
- **Where they land:** a strip's level, mute and sync offset are `volume`, `mute` and
  `offset_ms` on its `[[source]]`; sends go in the `[[bus]]`'s `sends`; monitor modes,
  ducking, filters and the monitor's device, level and mute go in `[audio]` as above.
- The file it replaces is kept as `<file>.bak`. A read-only or missing show file gets one
  warning in the log, and the mixer carries on — the changes just won't survive a restart.

## When a mic won't open

A Linux audio input (`pipewire-audio`) that keeps failing for the same reason — a wireless
receiver whose transmitter is off, say — backs off further than other sources: it tries again
after 1, 2, 4, 8, 16, 32 and 64 seconds, then every 2 minutes. So once the transmitter is back
on, the mic can take up to 2 minutes to return. Restart the source to try at once.

A different failure drops back to the usual schedule, which tops out at 8 seconds, and so does
a mic that's stayed up for 30 seconds. Cameras, outputs and the mixer always keep the 8-second
cap. While it waits, the source shows `offline` with the reason and `retry_in_ms`, and each
wait over 8 seconds gets one log line.
