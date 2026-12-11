# OBS vs Castwright A/B

This compares OBS and Castwright on the bench (the G11), measuring both the same way ([#401](https://github.com/castwright/castwright/issues/401)). Each app runs on its own with its real bench scenes and streams to a loopback RTMP listener. Nothing goes on air.

```bash
scp scripts/bench/obs-ab/*.sh scripts/bench/obs-ab/*.py repair-bench:obs-ab/
ssh repair-bench '~/obs-ab/obs-ab.sh'
```

Close OBS and stop any engine first. The script refuses to start while anything holds 4455 or 4466. A full run is 2 rounds per app, alternating OBS and Castwright, and takes about 30 minutes. For a quick smoke run use `ROUNDS=1 DWELL=10`.

Castwright runs the way the bench streams: sources off VA except the Mevo, which decodes on VA to system memory (#404). `CW_SRT_VA_DECODE=0` puts the Mevo back on the CPU. Any `[auto_switch]` section is dropped so the harness alone picks the scenes.

To compare two Castwright builds instead, name them in `ORDER` as `castwright-<label>` and point `CW_BIN_<label>` at each engine. For example, `ORDER="castwright-old castwright-new" CW_BIN_old=/usr/bin/castwright-engine CW_BIN_new=~/build/castwright-engine KEEP_VIDEO=1`.

## What's the same for both apps

- The scenes: the 10 BENCH scenes, visited in the same order, 30 s each, after a 30 s warm-up. One obs-websocket driver drives both apps.
- The encode: 1080p30 canvas, 720p30 H.264 on VA-API, 4500 kbps, one output. That's OBS's bench profile. `bench.toml` has the stream encoder at 60 fps, so the scratch copy sets it to 30.
- The bench itself: the display stays awake, and benchhud and duplexchat keep running.

## What it measures

| Metric | How |
|---|---|
| Received fps (average and worst 3 s), gaps | Video timestamps of what reached the listener (`ffprobe`), so this is what viewers get |
| App CPU | Every process in the app's tree, from `/proc/<pid>/stat`, as % of one core |
| System CPU | `/proc/stat`, as % of all 8 cores |
| GPU busy | `gpu_busy_percent` for the whole GPU (KWin included) |
| App GFX and encode time | amdgpu `fdinfo` engine time across the app's DRM clients |
| Memory | PSS across the tree; VRAM and GTT from `fdinfo` |
| Self-reported | `GetStats` skipped render and output frames over the measured window |

The results land in `~/obs-ab-runs/<stamp>/`: `report.md`, `summary.json`, and each round's raw samples, driver log and app log.

## The long test

Five-minute rounds with one destination aren't a stream. A real one runs for hours, goes to Twitch and YouTube at once, and something breaks halfway through. OBS ran clean in 7 of 8 short rounds and still fell over on real stream nights, so the long test asks the question the short one can't: **is that failure rare, or a pattern over hours?** And when something does break, what does each app do about it?

```bash
scp scripts/bench/obs-ab/*.sh scripts/bench/obs-ab/*.py repair-bench:obs-ab/
ssh repair-bench 'HOURS=2 FAULTS=1 ~/obs-ab/obs-ab.sh --dry-run'   # the plan: starts nothing
ssh repair-bench 'HOURS=2 FAULTS=1 ~/obs-ab/obs-ab.sh'
```

For a smoke run first, keep it short and put a fault of each kind early: `HOURS=0.2 FAULTS=1 FAULT_PLAN="120:mevo,360:browser" DWELL=20`. That's about 12 minutes per app.

What changes from the short rounds:

- **Two destinations per app, both on loopback.** Two ffmpeg listeners, on 19350 and 19351, each relistening after every connection. Castwright gets two `[[output]]` blocks (`ab` and `ab2`) on the same encoder, and `StartStream` starts both. OBS keeps the bench's Aitum Multistream profile as it is (no second video encoder, its own 128 kbps AAC), with every output rewritten to the second listener and a test key. The driver starts it the way the bench's old go-live script did: `CallVendorRequest` to `aitum-multistream`, `get_outputs`, then `start_output` a few seconds after the main stream, and `stop_output` at the end. `GetOutputList` confirms the `aitum_multi_output_*` output is active, at the start and after every pass through the scenes.
- **One run per app, for the whole duration.** `HOURS=2` (or `CYCLES=N` passes through the scene list) cycles the scenes, OBS for the whole time, then Castwright (`ORDER` flips it). Sampling is the same 1 s as before.
- **Analysed as it arrives.** Each listener writes every video packet's timestamp (`pkts-<n>.txt`) and, from a low-priority decode, the frames `mpdecimate` kept (`kept-<n>.txt`). No video stays on disk unless `KEEP_VIDEO=1`, which keeps it in 10-minute files. The decode costs both apps the same, roughly a tenth of a core per destination; `REPEATS=0` turns it off and loses the repeat counts.
- **Faults, optional, on a fixed schedule** (`FAULTS=1`). The offsets count from the start of the measured window, so both apps get the same fault at the same time. By default there's one every 30 minutes, alternating:
  - **The Mevo drops.** Its SRT traffic, both ways (from the config's SRT URI, 192.168.7.33 udp 4201 on the bench), is dropped for 30 s with an nftables table of its own, `inet obs_ab_fault`, via `sudo -n`. The program sits on `MEVO_SCENE` for it.
  - **A browser page crashes.** The busiest Chromium renderer in the app's process tree gets SIGKILL: OBS's `obs-browser-page` or Castwright's `castwright-browser` with `--type=renderer`, found by walking the app's tree, never by name alone.

  Each fault's start and end go in the drive log. For the 60 s after each one the driver polls the app's own view (stream and output status, skipped frames, the renderer count, Castwright's unit states, OBS's Mevo media state) and keeps the app log lines that mention it.

The report keeps the short-round table as it was and adds a long-run section: per destination fps, frames lost (gaps of 60 ms or more, whole run and outside fault windows), longest gap, exact repeats on camera scenes and reconnections; memory (PSS, VRAM, GTT) at the start and the end and the slope per hour; CPU and frames lost per 10-minute window, with the worst window called out; and per fault the frames lost on each destination until 60 s after it ended, how long until frames flowed again, how long until the camera picture moved again, and what the app itself noticed.

### Knobs

| Variable | Default | What it does |
|---|---|---|
| `HOURS` / `CYCLES` | off | The long test: hours per app, or passes through the scene list |
| `DESTS` | 2 long, 1 short | Destinations per app |
| `RTMP_PORT`, `RTMP_PORT2` | 19350, 19351 | The loopback listeners |
| `FAULTS` | 0 | 1 turns on the fault schedule (long test only) |
| `FAULT_EVERY` | 1800 | Seconds between faults, alternating Mevo and browser |
| `FAULT_PLAN` | — | An exact schedule instead: `"1800:mevo,3600:browser"` (seconds, or `30m`) |
| `FAULT_BLOCK` | 30 | Seconds the Mevo stays blocked |
| `MEVO_SCENE`, `BROWSER_SCENE` | `overhead-camera` | The scene the program holds for each fault |
| `REPEATS` | 1 | Decode as it arrives to count repeated frames |
| `KEEP_VIDEO` | 0 | Keep the received video (10-minute files in the long test) |
| `AITUM_DELAY` | 3 | Seconds between OBS's main stream and its Aitum output |

### What it costs

- **Bench time:** `HOURS` per app, plus about a minute each to start, warm up and settle. `HOURS=2` with both apps is a bit over 4 hours. The dry run prints the estimate.
- **Disk:** without `KEEP_VIDEO`, about 20 MB of timestamps per destination-hour, so under 100 MB for a 2-hour run. With it, about 2.2 GB per destination-hour, so 17 GB for `HOURS=2` with both apps. The preflight checks for room, and a disk watchdog stops the app under test if the disk drops under 2 GiB.

## How it stays off air

- OBS runs from a scratch `XDG_CONFIG_HOME`. Its `global.ini` locations point at the scratch copy, its stream service is custom RTMP to `127.0.0.1`, and its websocket is on 4475 (so `obs-sceneswitch` and `obs-golive` don't find it). With one destination, it has no Aitum Multistream outputs. With two, every Aitum output's server is rewritten to the second listener and every stream key to a test key; anything else that looks like a credential is blanked. If any destination in that file still points anywhere but `rtmp://127.0.0.1:<listener>`, or a real key survives, the copy is deleted and the run refuses to start. Real keys are never printed or kept.
- Before `StartStream`, the driver asks OBS for its stream server and refuses unless the server is `rtmp://127.0.0.1` on one of the listeners' ports. It checks the scratch configs again (the stream service, Aitum, Castwright's outputs) right before going live, and refuses if Aitum's `get_outputs` names anything else.
- Castwright runs a scratch `bench.toml` with only the loopback outputs and no `[relay]`. It also gets `CASTWRIGHT_PLATFORMS=off`, `CASTWRIGHT_KEYRING_SERVICE=castwright-test`, its own API token, and its own API and obs-websocket ports.
- The preflight refuses to start while anything holds 4455, 4466, the listeners' ports, or the harness's own websocket and API ports.
- Sources stay off VA-API (`CASTWRIGHT_SOURCE_VA=off`), as in `start-engine.sh`. A kernel-log watchdog stops whichever app is under test if amdgpu reports a ring timeout or a reset.
- The Mevo block lives in its own nftables table. The run refuses to start if that table is left over from an earlier run, the driver removes it in a `finally`, and the script's exit trap removes it again on any exit, Ctrl-C included. If it ever can't, it says so loudly: `sudo nft delete table inet obs_ab_fault`.

## Testing it without the bench

```bash
python3 -m unittest discover -s scripts/bench/obs-ab/tests -v
OBS_CONF=scripts/bench/obs-ab/tests/fixtures/obs-studio CW_CONF=scripts/bench/obs-ab/tests/fixtures/bench.toml \
  HOURS=2 FAULTS=1 scripts/bench/obs-ab/obs-ab.sh --dry-run
```

The tests prepare both apps' configs from the fixtures (fake keys) and check the refusals, the fault schedule, the long-run analysis on a synthetic run, that the short report is byte for byte what it was, and the driver against a fake obs-websocket playing OBS with Aitum (that last one needs `websockets`). The dry run prints the listeners, both apps' outputs, the fault schedule, the bench time and the disk, from scratch copies of the configs. It starts nothing and needs no sudo.

The first run, with what it found: [docs/benchmarks/obs-vs-castwright.md](../../../docs/benchmarks/obs-vs-castwright.md).
