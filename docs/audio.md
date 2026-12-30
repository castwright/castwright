# Audio: app strips, buses, headphones, the guest send, ducking, mic filters and program loudness

Every source with audio gets a strip in the mixer. Program is the mix the encoders hear —
every strip feeds it, after its fader. Everything on this page is optional, and all of it
changes live, on air, through the API or a config edit.

## One app as its own strip

Music and a Discord call each want their own fader, mute and monitor mode — and Discord usually
wants keeping out of the guest send. An `app-audio` source captures one app's playback and
nothing else. It's Linux-only for now, and needs engine 0.1.102 or later:

```toml
[[source]]
id = "music"
name = "Music"
kind = "app-audio"
app = "spotify"
```

`app` matches the app's PipeWire name or its binary — the whole name, ignoring case, so
`spot` won't find Spotify. An empty `app`, or one with spaces around it, is a config problem. `GET /audio/devices` (or
`audio.devices` over the WebSocket) lists every app with a playback stream right now:

```json
{"kind": "app", "name": "Spotify", "default": false, "app": "spotify", "streams": 1, "playing": true}
```

Use its `app` as is. A few that aren't obvious: Discord's voice stream calls itself
`WEBRTC VoiceEngine`, so it's listed under its binary, `discord`; Chrome is `chrome`.

How it behaves:

- **The app still plays where it did.** The strip listens in beside the app's normal output —
  nothing's rerouted or muted, so your headphones still hear it.
- **Every stream the app opens is in the strip, mixed** — a browser with music in one tab and a
  video in another.
- **Nothing else gets in.** The strip only ever takes the app's own streams, never the default
  input or what the system's playing.
- **It follows the app.** Quit and reopen it and the strip picks the new stream up within a
  second. No config change, no restart.
- **Not playing is silent, not broken.** With the app closed or paused the strip keeps running
  at silence, and its `input` reads `idle`; playing, it's `ok`; `down` means the strip itself
  failed. Each change goes out as `audio.strip`.

The strip shows up in PipeWire tools (`pw-top`, `qpwgraph`) as `castwright-app.<source id>`, with
a link from each of the app's streams. The engine makes those links with `pw-link`, checking
once a second.

This has been tested against recorded PipeWire graphs, not yet on a live desktop. If an app's
strip stays `idle` while it plays, check its name in `GET /audio/devices` and the links in
`qpwgraph`.

## Buses

A `[[bus]]` is another mix of the same strips: headphones, a guest send. Each strip sends to
it from before its fader (`pre`) or after (`post`).

```toml
[[bus]]
id = "phones"
name = "Headphones"
device = "alsa_output.usb-Apple_EarPods-00.analog-stereo"
volume = 0.8     # master level, linear, 0–4 (default 1)
mute = false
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
- **Program can't hold up a bus either.** On engine 0.1.126 and older it could: when an
  overloaded machine let Program's mix fall behind, `post` sends arrived too late to be mixed
  and the bus went silent until Program caught up. `pre` sends weren't affected.
- `program` is built in; no bus can take that id. Buses follow rig profiles like sources do.

Over the API, `audio.get` / `GET /audio` lists the buses (with `peak_db`) and each strip's
`sends`. `peak_db` here and on strips is the loudest sample over the last 300–600 ms
(the current window and the one before), so a steady tone doesn't flicker to silence. `audio.set` / `POST /audio/{source}` takes `sends: {bus: "pre" | "post" | null}`.

A bus's master level and mute: `audio.bus.set` / `POST /buses/{bus}` `{volume?, mute?}`
(scope `audio:write`). Over the WebSocket the bus goes beside them: `{"bus": "phones",
"volume": 0.5}`. It answers with the bus as `audio.get` lists it, and every client hears it
as `audio.bus`. A field it doesn't know is a 400, a bus it doesn't have a 404. The monitor and
the guest send aren't `[[bus]]`es — they keep their own calls, `audio.monitor.set` and
`audio.guest.set`. Level and mute are saved to the `[[bus]]` like the faders. Needs engine
0.1.116 or later.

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

## Guest send (co-streams over Discord)

A guest on a call needs to hear you and the music, but never themselves coming back a beat
late. That's a mix-minus, and `guest` is a built-in bus for it. It carries only the strips
its `sends` name, with its own level and mute — Program doesn't move when you turn the guest
down. Needs engine 0.1.103 or later. It's been tested against a stand-in for PipeWire,
not yet on a real Discord call.

```toml
[audio.guest]
volume = 1.0     # master level, linear, 0–4
mute = false
sends = { mic = "post", music = "post" }
```

- **A strip it doesn't name is left out.** That's the point: the guest's own strip (an
  [`app-audio`](#one-app-as-its-own-strip) source with `app = "discord"`) stays on Program and in your headphones and out of their send. New
  strips start out of it too, so adding a source never echoes anything back by surprise.
- **On Linux it's a mic called "Castwright guest".** The engine starts a `pw-loopback` while
  `[audio.guest]` is there: a sink, `castwright-guest-send`, that the bus plays into, and a
  source, `castwright-guest`, that Discord picks as its input. Take the table out (or stop the
  engine) and both go away. Neither shows up in Castwright's own device pickers — captured
  back into the mix, it would feed itself.
- **It runs as its own unit, `bus:guest`.** Discord quitting, the guest dropping off or
  `pw-loopback` dying fails and retries that unit only; Program carries on.
- **Off Linux there's no mic.** The bus still mixes and meters (watch its `peak_db`), it just
  plays nowhere.
- One engine at a time: a second one with a guest send refuses to start its mic while the
  first one's is there, rather than make two with the same name. An engine that's killed
  (`kill -9`, a crash) can leave its `pw-loopback` behind; the next engine stops that one
  itself (its parent engine is gone) and makes the mic again. That's from engine 0.1.106,
  and it's been tested against a stand-in for PipeWire, not a real `kill -9`.
  On 0.1.105 or older, `pkill -f castwright-guest-send` clears it.
- No `[[bus]]` can take the id `guest`, and a `pipewire-audio` source can't capture
  `castwright-guest`.

### Setting up a co-stream

1. Set up the guest send with the strips the guest should hear — your mic and the music. In the
   booth's mixer, tick them and press **Set up a guest send**, or add `[audio.guest]` to the show
   file.
2. In Discord, **Settings → Voice & Video**: set **Input Device** to **Castwright guest**.
   Turn off Discord's **Noise Suppression**, **Echo Cancellation**, **Automatic Gain
   Control** and **Automatically determine input sensitivity** (set the sensitivity slider
   all the way down instead). Your mic is already processed, and Discord's own processing
   chews up the music.
3. Capture Discord with an `app-audio` source (`app = "discord"`) so the guest is on
   Program, and give it a monitor mode if you want them in your headphones. Leave that strip
   out of `[audio.guest]`.

   ```toml
   [[source]]
   id = "discord"
   name = "Discord"
   kind = "app-audio"
   app = "discord"

   [audio.monitor]
   modes = { discord = "monitor-and-output" }

   [audio.guest]
   sends = { mic = "post", music = "post" }   # no discord
   ```
4. Check it: the guest bus's `peak_db` in `GET /audio` moves with your mic and the music
   and stays still when only the guest talks.

Over the API: `audio.guest.set` / `POST /guest` `{volume?, mute?}` (scope `audio:write`).
`audio.get` / `GET /audio` returns `guest` with its device (`castwright-guest`, or `null` off
Linux), level, mute and `peak_db` — `null` when there's no `[audio.guest]`. A strip joins or
leaves it like any bus, with `audio.set` / `POST /audio/{source}` `{"sends": {"guest":
"post"}}` or `{"sends": {"guest": null}}`. Level, mute and sends are saved back to
`[audio.guest]`.

Adding or removing the whole guest send is an edit, live and undoable like any other:
`edit.apply` / `POST /edit` (scope `scenes:edit`) with
`{"op": "add-guest", "guest": {"sends": {"mic": "post"}}}` or `{"op": "remove-guest"}`. Adding
is refused while there's one already. Needs engine 0.1.137 or later.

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
  { type = "compressor", threshold_db = -24, ratio = 4, makeup_db = 6 },
]
```

| Type | Settings (default) | What it does |
|---|---|---|
| `noise-gate` | `open_db` (-40), `close_db` (-48), `attack_ms` (5), `hold_ms` (250), `release_ms` (150) | Opens above `open_db`, closes once below `close_db` for `hold_ms`, and fades rather than cuts. |
| `noise-suppression` | `voice_threshold` (0, range 0–1) | RNNoise: steady noise — fans, a fume extractor — out of a voice. Above 0 it also mutes what isn't voice. |
| `compressor` | `threshold_db` (-20, -60–0), `ratio` (4, 1–20), `attack_ms` (10, 1–500), `release_ms` (150, 20–5000), `makeup_db` (0, 0–30) | Evens a voice out: above the threshold the level rises only 1/`ratio` as fast. `makeup_db` adds back what it took, so a quiet mic sits up in the mix. |

Put the compressor after the gate: compressing room noise just lifts it.

`[audio.filters_off]` keeps switched-off filters with their settings, the same idea as video
`filters_off`. `audio.filters` / `GET /audio/filters` lists the kinds with their ranges.
`audio.set` takes `filters` and `filters_off`.

**The mic never goes silent because of a filter.** One that can't be built is left out,
logged, and named in the strip's `filters_dropped`, and the rest of the chain runs. RNNoise
comes from gst-plugins-rs, which Ubuntu doesn't package, so the engine `.deb` carries it
(`libgstrsaudiofx.so`, in `/usr/lib/castwright/gstreamer-1.0`). An engine built from source
doesn't have it: install gst-plugins-rs's `audiofx` plugin yourself, or `noise-suppression`
shows up in `filters_dropped` as not installed.

## Program loudness

Program has a master section between the mix and the encoders:

```text
strips → mix → master gain → loudness control → true-peak limiter → encoders
```

It needs engine 0.1.89 or later. All of it is off by default — the mix goes out as it is, about 5 ms later (see the limiter,
below). Turn it on in `[audio.program]`:

```toml
[audio.program]
gain_db = 12         # master gain, -30 – +30
loudness = true      # ride the gain toward target_lufs
target_lufs = -14    # -30 – -5
max_boost_db = 20    # the most the loudness control adds, 0–30
gate_lufs = -60      # quieter than this, it holds; -80 – -20
speed_s = 20         # how slowly it moves, 1–120
# limiter = true     # unset: on whenever gain or loudness is
ceiling_dbtp = -1    # -12 – 0
```

Those are the defaults, except `gain_db` and `loudness`, which default to 0 and off.

- **Why -14 LUFS.** YouTube and Twitch both normalize toward about -14. YouTube only turns
  loud content *down* — a quiet stream stays quiet — and Twitch plays it as sent. A program
  that peaks at -40 dBFS plays back very quietly on both.
- **It lands where it should.** On a bench test stream on 2026-12-18 (engine 0.1.92,
  `gain_db = 20`, `max_boost_db = 20`, the -14 target and a -1 dBTP ceiling), YouTube's
  "Stats for nerds" read `Volume / Normalized 100%/100% (live -14.4dB)`: no turn-down, music
  and all.
- **Master gain** is plain gain, in dB, and ramps across one buffer when it changes, so it
  doesn't click.
- **The loudness control** measures Program after the master gain the way EBU R128 / ITU-R
  BS.1770 does (K-weighted, 100 ms blocks) and moves a gain toward the target. It steers by the
  last 10 s, gated the R128 way — blocks under -70 LUFS are silence, and blocks more than
  10 LU under the rest are pauses — so the gaps between sentences don't pull it up. It moves
  with a 20 s time constant going up and a quarter of that coming down, and adds at most
  `max_boost_db` (it takes off at most 20 dB). While the momentary loudness is under
  `gate_lufs` it holds where it is, so a long pause or room tone never gets pumped up.
- **The limiter** sits last and holds the *true* peak — including the peaks between samples
  that a decoder rebuilds — at `ceiling_dbtp`, so no gain here ever clips. It looks 5 ms
  ahead, so the gain is already down when a peak arrives, and lets go over about 150 ms.
- **5 ms, always.** The master section delays Program's audio by 5 ms whether anything is on
  or not, so switching the limiter, gain or loudness on air never skips or clicks — an off
  limiter just lets go at its release rate.
- **Set the gain first.** The loudness control is for drift — a louder song, a guest who
  talks quietly — not for a program 30 dB down. Raise `gain_db` until the meter reads in the
  -20s (on the bench, where Program sat around -50 to -58 LUFS, that's about +20 dB), then
  turn `loudness` on.
- **A loud music bed** pulls the whole program down, mic included. Duck the music under the
  mic and put a compressor on the mic, so the mic carries the loudness.

Over the API, `audio.get` / `GET /audio` returns `program`: the settings above, `limiter_on`,
`momentary_lufs` (the last 400 ms) and `short_term_lufs` (the last 3 s) of what goes out,
`true_peak_db` (the loudest true peak of the last 3 s), `auto_gain_db` (what the loudness
control adds right now), `gain_applied_db` (that plus `gain_db`) and `limiter_db` (how far the
limiter has it down right now). Loudness and peak readings are `null` in silence.
`audio.program.set` / `POST /program/audio` takes any of the settings (`limiter: null` puts the
limiter back on automatic) and needs the `audio:write` scope. Changes made there are saved to
`[audio.program]` like the faders (below).

To check a recording: `ffmpeg -i recording.mkv -af ebur128=peak=true -f null -` prints the
integrated loudness and true peak at the end.

## Meters

Every WebSocket client with `state:read` gets `audio.meters` ten times a second. Each strip's
peak sits under its source id, as it always has. The rest of the mix — enough to draw a whole
mixer without polling `audio.get` — sits beside them under `@mix`, from engine 0.1.116:

```json
{
  "mic": -12.4,
  "music": null,
  "@mix": {
    "program": {"momentary_lufs": -15.1, "short_term_lufs": -14.6, "true_peak_db": -2.3,
                "auto_gain_db": 1.5, "limiter_db": -0.4},
    "buses": {"phones": -18.0},
    "monitor": -20.2,
    "guest": null,
    "ducked_db": {"mic": 0.0, "music": -11.8},
    "gate_open": {"mic": true}
  }
}
```

- **Levels are dBFS peaks, `null` for silence** — the same `peak_db` `audio.get` reports.
  Program's readings are the ones under `program` in `audio.get`.
- **`monitor` and `guest` are left out** when there's no such bus, `program` when there's no
  master section. `null` means silent, not missing.
- **`ducked_db`** is how far ducking has each strip down right now, 0 when it isn't.
- **`gate_open`** names only strips with a noise gate running: `true` while it lets sound
  through (fading out counts), `false` while it's shut. `audio.get` has the same reading as
  each strip's `gate_open`.
- **`@mix` is taken.** No source can have it as its id — a show file that tries is refused,
  so a strip can never land on top of the mix.

`audio.get` also gives each strip its source's `kind`, as the show file writes it:
`pipewire-audio` (a mic, or what an output plays — its `node` tells which), `app-audio`,
`audio-input`, `browser`, `media` and so on. A desk can sort mics from apps without reading
the config.

## Changes stick

A fader moved in the booth or over the API goes back into the show file the engine loaded,
about a second after the last change — and straight away when the engine stops (Ctrl-C or
SIGTERM). Restart it and the levels are where you left them. This needs engine 0.1.85 or
later; an older engine forgets mixer changes when it restarts.

- **Only the changed keys are written.** Comments, key order and everything else in the file
  stay as they are, including a hand edit made while the engine ran.
- **Where they land:** a strip's level, mute and sync offset are `volume`, `mute` and
  `offset_ms` on its `[[source]]`; a bus's level and mute are `volume` and `mute` on its
  `[[bus]]`, and sends go in its `sends`; monitor modes,
  ducking, filters, the monitor's device, level and mute, the guest send's level, mute and
  sends, and Program's master section go in `[audio]` as above.
- The file it replaces is kept as `<file>.bak`. A read-only or missing show file gets one
  warning in the log, and the mixer carries on — the changes just won't survive a restart.

## A field it doesn't know is an error

`audio.set`, `audio.duck` and `audio.monitor.mode` refuse a field they don't know with a 400
that names it. Before, they answered as if the change worked and changed nothing. The same
goes for their HTTP bodies: `POST /audio/{source}`, `/audio/{source}/ducking` and
`/audio/{source}/monitor`. Needs engine 0.1.94 or later.

- **Fields go flat beside `source`:** `{"source": "mic", "volume": 0.5}`. A nested
  `{"source": "mic", "change": {…}}` is refused, and so is a typo like `volum`.
- **What each one takes:** `audio.set` takes `volume`, `mute`, `offset_ms`, `sends`,
  `ducking`, `filters` and `filters_off`. `audio.duck` takes `enabled`. `audio.monitor.mode`
  takes `mode`. Over the WebSocket, each also takes `source`, and leaving it out is a 400 too.

## Audio stays in step with video

Audio crosses from pipeline to pipeline on its way out — a source into its strip, the mix into
the encoders — and each crossing has a small buffer. If one end stalls and catches up in a
burst, or an encoder starts after the mix is already running, audio piles up in that buffer.
Left alone it would stay there for good, and every hitch would put the sound a little further
behind the picture.

Since engine 0.1.91, every crossing keeps itself short:

- **It aims for 40 ms** and never holds more than 200 ms.
- **Once it's held over 80 ms for a whole second, it trims back.** Ordinary running never
  trims; a device that hands over audio in bursts still drains the buffer between them.
- **A trim isn't heard.** With sound playing it takes out at most 1 ms per 10 ms of audio,
  with a 5 ms crossfade, so a 190 ms backlog clears in about 1.5–2.5 seconds as a time
  squeeze too small to pick out. In near-silence it cuts faster, since cutting silence can't
  be heard.
- **After a stall, expect audio up to about 130 ms behind the picture** until it settles a
  few seconds later. It doesn't grow from one stall to the next.
- **If Program's mix falls more than 200 ms behind, the oldest audio goes.** You hear a short
  silence on the stream instead of late sound. It takes an overloaded machine to get there.
  Engine 0.1.126 and older kept it all and played it late.

`[[source]]`'s `offset_ms` is still how to line up a source that's late or early on its own —
a camera's picture that lags its mic, say. The trimming only takes out delay the engine
itself added.

### A picture that's ahead of its sound

`offset_ms` only holds audio back. When it's the other way round — the camera's picture
arrives before the mic's sound — hold the picture with `video_delay_ms` on that `[[source]]`:

```toml
[[source]]
id = "cam"
# ...
video_delay_ms = 130   # 0 (the default) is off; 2000 at most
```

- **Find the number with a clap.** Record, clap on camera, and compare the frame where the
  hands meet with where the clap starts in the audio. The gap is the value. On the bench, a
  PIXY camera ran 120–150 ms ahead of a DJI mic; an OBSBOT Tiny 2 was in sync.
- **Over 2000 is refused** when the config loads: "source `cam` has video_delay_ms 3000; it
  must be 0–2000".
- **It works on sources that run in a source host:** cameras, SRT and RTSP feeds, media files,
  and window and screen captures. Browser, text and image sources ignore it. With source hosts
  off (`CASTWRIGHT_SOURCE_HOSTS=0`, or on Windows) nothing's delayed, and the log says so.
- **It costs CPU and memory.** Each held frame is a copy, so a delayed source keeps about the
  delay's worth of frames around. Sources without a delay are unchanged.
- It's OBS's Render Delay filter. `import-obs` doesn't bring that filter across yet.

Needs engine 0.1.96 or later.

To see it: `GET /stats` has an `audio` section with `latency_ms` (from a source's audio
arriving to the encoder taking it, for the slowest strip), `strip_buffered_ms` and
`program_buffered_ms` (what's waiting in the strips' channels and in Program's — each encoder
reads its own channel of Program, and this is the fullest one), and
`strip_trimmed_ms` (everything trimmed from the strips' channels together) and
`program_trimmed_ms` (the most trimmed from any one of Program's channels) since they started. Each strip
in `GET /audio` has its own `buffered_ms` and `trimmed_ms`. On a steady run, how fast the
trimmed totals grow is the clock drift between the pipelines. The log says
`trimmed X ms from <channel> in the last minute`, at most once a minute per channel.

## When a mic sends nothing

A mic that's open but sends exact digital zero for 15 seconds gets a preflight warning:
"Mic has sent pure silence for 20 s, not even background noise: is its transmitter on?" A
real mic always picks up some noise, so exact zero means the device is there and its signal
isn't — a wireless receiver whose transmitter is off, say. It's a warning, so it never blocks
going live.

```toml
[preflight]
mic_silence_s = 30   # how long before it warns; the default is 15, 0 turns it off
```

- **Only inputs are checked:** `audio-input` and `pipewire-audio` sources. Music files can be
  exact zero, so they aren't.
- **Desktop audio is left out.** A `pipewire-audio` source on `@DEFAULT_MONITOR@` or a
  `<sink>.monitor` node is exact zero whenever nothing plays. Needs engine 0.1.95 or later;
  an older engine warns about it too.

## Mic batteries

A strip whose device reports a battery shows it in `GET /audio` and `audio.get`:

```json
"battery": {"percent": 42, "charging": false, "source": "upower", "level": "ok"}
```

`level` is `warning` under 30% and `critical` under 15%. Dropping under 15% sends one
`audio.alert` (`"alert": "battery-low"`) to swap or charge it. It won't fire again until the
battery's back to 20% or charging, so a level that wobbles around 15% doesn't nag. The field's
left out when nothing reports a battery.

Batteries come from UPower and BlueZ over the system D-Bus, read every 30 seconds, so for now
that's Bluetooth mics on Linux (`bluez_input.…` nodes). `charging` is `null` when only BlueZ
knows the device. The DJI receiver isn't covered: it doesn't report a battery anywhere the OS
can see. Needs engine 0.1.99 or later.

## When a mic is lost

Every `pipewire-audio` strip has `input`: `ok`, `lost` or `down`. An `app-audio` strip uses
the same field with `idle` in place of `lost`: `ok`, `idle` or `down` (see
[One app as its own strip](#one-app-as-its-own-strip)). `lost` is a wireless
receiver that's plugged in with its transmitter gone — on the DJI, usually a dead TX battery. `down` is any other way the
input's missing, unplugged included. It holds through the retries below, so it doesn't flicker
while the engine keeps trying.

A mic that goes missing sends `audio.alert` with `"alert": "input-lost"`, and coming back sends
`"input-back"`. Engine 0.1.125 widened what counts as missing — older ones only alert on `lost`,
not on a mic that's been unplugged. Each change to `battery` or `input` also goes out as `audio.strip`. Needs
engine 0.1.99 or later.

`audio.alert` is a WebSocket event under the `state:read` scope. It's for the booth and the
deck, not a stream event: it never shows on stream. Each one carries `source`, `name`,
`alert`, `level` (`critical`, or `ok` for `input-back`) and a ready-to-show `message`, like
"Mic is lost: its receiver is plugged in but the transmitter is gone. Check the TX battery".
A `battery-low` alert also carries the `battery` object, and an `input-lost` one the
`reason`.

While a strip's mic is gone, the strip also has `lost`:

```json
"lost": {"reason": "the DJI receiver is plugged in but has no audio input: …", "since_unix": 1766600000}
```

That's a transmitter lost (`input: lost`), the DJI receiver pulled, or any input whose device
has vanished from PipeWire (`input: down`) — a USB mic unplugged mid-show counts. `since_unix`
is when it went, and holds through the retries and a change of reason. It's left out while
the mic is there and for failures that aren't the device going away, and it's never a guess
from silence: someone not talking isn't a lost mic. `input-lost` fires for all of these, and
`input-back` when it plays again; the booth [turns the strip red and shows a
banner](booth.md#when-a-mic-is-lost) until then. `lost` and `reason` need engine 0.1.125 or later.
CI covers it with made-up failures — nobody's pulled a real receiver on it yet.

A mic that's open but sending exact zero is a different case: see
[When a mic sends nothing](#when-a-mic-sends-nothing).

## Talking into a muted mic

You talk, chat hears nothing, and nobody says so for minutes. While live or recording, the
engine watches every mic strip's level *before* its mute — the mixer meters each strip after
its filters and before its volume, and Program still gets a muted strip silent. A muted strip
that's above -40 dBFS for 1.5 s of the last 3 s, with the level coming and going like speech
(loud, then a pause 12 dB or more under that, then loud again), raises it. Steady music doesn't
dip like that and a cough is over too soon. It clears the moment the strip is unmuted, after
3 s with nothing over the threshold, or when the stream and recording stop.

**Engines up to 0.1.143 can get music wrong.** Steady music that starts from silence into a muted mic
raises it there, because the quiet before it counted as a pause. From 0.1.144, a pause only counts
after something loud.

Mics are watched by default: `pipewire-audio` input nodes (the DJI receiver is one) and
`audio-input`. Not an output's `.monitor` or `@DEFAULT_MONITOR@`, not app audio, media or
browsers — they're muted on purpose for long stretches. Turn a strip on or off, or tune it:

```toml
[audio.talk_while_muted]
music = true                                 # opt a strip in
desk = false                                 # or a mic out
mic = { threshold_db = -35, for_ms = 1000 }  # on, with its own numbers
```

Needs engine 0.1.139 or later; booth 0.1.25 and later show it as a
[banner with an Unmute button](booth.md#when-youre-talking-into-a-muted-mic). It's been
checked on the bench with a virtual mic, not yet with a real one.

`threshold_db` is -80 to 0 and `for_ms` 100 to 3000. A table without `enabled = false` turns
the strip on.

What it raises:

- `audio.alert` with `"alert": "muted-talking"`, `level: critical` and `message: "Mic muted:
  you're talking"`; when it's over, `"muted-talking-over"`, `level: ok`, with `reason`:
  `unmuted`, `quiet` or `disarmed` (off air, or the strip stopped being watched).
- `muted_talking: {"since_unix": …}` on the strip in `audio.get`, sent as `audio.strip`, left
  out otherwise.
- `muted_talking: [{source, name, since_unix}]` in `status`.
- The data key `mic.muted_talking`, `{"active": bool, "sources": [source id…]}`, for a deck
  key. It's not on the default on-air whitelist: viewers never see it.

It can also play a short sound in your headphones when the warning goes up: two quick tones,
high then low, about a third of a second. Off unless you turn it on:

```toml
[audio.monitor]
muted_talking_cue = true
```

Only the headphones (the monitor bus) hear it, never Program, so viewers don't. It follows the
headphones' level, and muted headphones don't get it.

Needs an engine newer than 0.1.149. It hasn't been tried with real headphones yet.

## When a mic won't open

A Linux audio input (`pipewire-audio`) that keeps failing for the same reason — a wireless
receiver whose transmitter is off, say — backs off further than other sources: it tries again
after 1, 2, 4, 8, 16, 32 and 64 seconds, then every 2 minutes. So once the transmitter is back
on, the mic can take up to 2 minutes to return. There's no button or API call to make it try at once.

A different failure drops back to the usual schedule, which tops out at 8 seconds, and so does
a mic that's stayed up for 30 seconds. Cameras, outputs and the mixer always keep the 8-second
cap. While it waits, the source shows `offline` with the reason and `retry_in_ms`, and each
wait over 8 seconds gets one log line.
