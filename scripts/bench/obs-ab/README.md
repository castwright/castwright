# OBS vs Castwright A/B

This compares OBS and Castwright on the bench (the G11), measuring both the same way ([#401](https://github.com/castwright/castwright/issues/401)). Each app runs on its own with its real bench scenes and streams to a loopback RTMP listener. Nothing goes on air.

```bash
scp scripts/bench/obs-ab/* repair-bench:obs-ab/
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

## How it stays off air

- OBS runs from a scratch `XDG_CONFIG_HOME`. Its `global.ini` locations point at the scratch copy, its stream service is custom RTMP to `127.0.0.1`, its websocket is on 4475 (so `obs-sceneswitch` and `obs-golive` don't find it), and it has no Aitum Multistream outputs.
- Before `StartStream`, the driver asks OBS for its stream server and refuses unless the server is `rtmp://127.0.0.1`.
- Castwright runs a scratch `bench.toml` with only the loopback output and no `[relay]`. It also gets `CASTWRIGHT_PLATFORMS=off`, `CASTWRIGHT_KEYRING_SERVICE=castwright-test`, and its own API and obs-websocket ports.
- Sources stay off VA-API (`CASTWRIGHT_SOURCE_VA=off`), as in `start-engine.sh`. A kernel-log watchdog stops whichever app is under test if amdgpu reports a ring timeout or a reset.

The first run, with what it found: [docs/benchmarks/obs-vs-castwright.md](../../../docs/benchmarks/obs-vs-castwright.md).
