# OBS vs Castwright on the bench

Castwright exists because OBS kept falling over mid-stream. "It's better" needs more than a feeling, so we ran both apps on the same machine, with the same scenes and the same encode, and measured both the same way.

**Short version:** in four rounds (two per app), Castwright delivered every camera frame. OBS had one clean round and one where it fell behind for the whole round. Its stream still showed 30 fps, but it was repeating a fifth of its camera frames to fill the gaps. Castwright paid for that with more CPU and encoder time than OBS. Two rounds each isn't a verdict, but it's measured data where before we had only a hunch.

Everything here is reproducible. The harness is in [`scripts/bench/obs-ab/`](../../scripts/bench/obs-ab/), and the raw data from this run is in [`data/2026-12-09-obs-ab/`](data/2026-12-09-obs-ab/).

## Why bother

Until this run, the only comparison we had was from Phase 1: Castwright measured at 26–30 fps, and OBS judged by eye to "barely hold 20 fps" on the same bench. One side was measured and the other wasn't, so that's a hunch, not a result. Castwright's whole pitch is that the stream stays up, so it should be tested the same way against what it replaces.

## The rig

- **Machine:** the repair bench, a GMKtec G11 mini PC (AMD Ryzen with integrated Vega 8 graphics, 8 cores), Ubuntu 26.04, KDE Plasma on Wayland, kernel 7.0. The desktop runs on a 4K screen and stays awake the whole time.
- **Versions:** OBS Studio 33.0.0 and Castwright 0.1.35.
- **Sources:** the real stream setup. A Mevo camera pulled over SRT (HEVC), a PIXY USB camera (MJPEG), the benchhud v4l2loopback feed, screen captures of the bench tools, browser overlays (chat, alerts, meters, the now-playing panel) and two logo images.
- **Scenes:** all 10 BENCH scenes. Castwright's copy was imported from OBS's scene collection, so the layouts match.
- **Background load:** benchhud runs the whole time (about 1.5 cores on its own) along with the desktop compositor. Both apps share the bench with them, as they would on a real stream.

## How it works

1. Run one app at a time, alternating: OBS, Castwright, OBS, Castwright. Wait 15 seconds between rounds.
2. Give both apps the same encode. That's OBS's bench profile: 1080p30 canvas, scaled to 720p30, H.264 on the GPU's video encoder (VA-API) at 4500 kbps CBR, 2-second keyframes, no B-frames.
3. Stream to a listener on the bench itself (`ffmpeg -listen` on 127.0.0.1). Nothing goes on air.
4. Drive both apps with one script over obs-websocket. Start the stream, wait 30 seconds, then visit each of the 10 scenes for 30 seconds. That's 5 minutes of measured time per round.
5. Measure both apps the same way:
   - **What arrived.** Video timestamps at the listener give average fps, the worst 3-second window, and gaps longer than 1.5 frames.
   - **Repeated frames.** Decode what arrived and count frames identical to the one before. On a live camera the picture always moves, so an exact repeat there is a frame the app failed to render.
   - **Each app's CPU, GPU and memory.** CPU comes from `/proc`, summed over the app's whole process tree, browser processes included. GPU and video-encoder time per app come from amdgpu's `fdinfo`. Memory is PSS, plus VRAM and GTT.
   - **What each app reports about itself.** obs-websocket `GetStats` gives skipped render and output frames.

Some things were set up on purpose:
- **OBS ran from a scratch copy of its config**, with custom RTMP to loopback and no multistream outputs. Its scene collection still read the Mevo from a relay we've retired, so the scratch copy pulls it straight over SRT with the same 500 ms latency Castwright uses. Otherwise OBS would have run without its main camera.
- **Castwright ran a copy of `bench.toml`** with only the loopback output, Twitch and YouTube sign-ins off, and a test keyring.
- **The GPU's overall busy % is useless here.** The desktop compositor driving the 4K screen keeps it at 99% before either app starts, so the per-app GPU times are the GPU numbers to compare.

## Results

Run `2026-12-09`, 22:41–23:07. Each cell gives OBS round 1 / round 2, then Castwright round 1 / round 2.

### What viewers get

| | OBS r1 | OBS r2 | Castwright r1 | Castwright r2 |
|---|---|---|---|---|
| Received fps, average | 30.0 | 30.0 | 29.99 | 29.97 |
| Received fps, worst 3 s | 30.0 | 30.0 | 29.0 | 28.3 |
| Gaps over 1.5 frames | 0 | 0 | 3 | 8 |
| Longest gap | 34 ms | 34 ms | 67 ms | 100 ms |
| **Repeated frames on camera scenes** | **20.6%** | 0.0% | 0.0% | 0.0% |
| Repeated frames, all scenes | 47.9% | 8.1% | 8.6% | 8.6% |
| Self-reported skipped (render / output) | 1225 / 7764 | 21 / 28 | 1 / 3 | 1 / 7 |

The "all scenes" row includes the Ending card, a still image, which repeats about 90% of its frames in every round for both apps. That's expected. The camera row is the one to read.

### What it costs

| | OBS r1 | OBS r2 | Castwright r1 | Castwright r2 |
|---|---|---|---|---|
| App CPU, % of one core | 122 | 139 | 233 | 227 |
| System CPU, % of all 8 cores | 71 | 66 | 68 | 64 |
| App video-encoder time, % of wall | 18.9 | 20.2 | 38.8 | 38.8 |
| App GPU (GFX) time, % of wall | 14.6 | 17.9 | 20.6 | 18.9 |
| App memory (PSS) | 1134 MiB | 1007 MiB | 1209 MiB | 1206 MiB |
| App VRAM | 444 MiB | 456 MiB | 282 MiB | 282 MiB |
| Processes | 18 | 18 | 31 | 31 |

## What it means

**OBS is fine until it isn't.** In round 2, OBS rendered each frame in 2.5–6 ms and dropped almost nothing. In round 1 the same OBS, with the same scenes and the same config, took 22–44 ms per frame for the entire round. That's over the 33 ms a 30 fps frame allows. Its own fps reading sat at 22–28 on most scenes, and it skipped 7,764 output frames. We found no outside cause: nothing else was running, and the only extra processes were OBS's own browser helpers. The Phase 1 "barely holds 20" was most likely a round like this one.

**A "30 fps" stream can hide a lot.** Through all of round 1, OBS kept sending frames at exactly 30 fps, with 0 gaps and a 34 ms longest gap. It filled the timeline by sending the same picture again, 20% of the time on camera scenes. A timestamp-only fps meter says that round was perfect. You have to decode the video to see it wasn't.

**Castwright was the same both times.** Both rounds matched to within a few tenths on nearly every number, and no camera frame was repeated. It isn't perfect. It had a handful of short hitches per round (the longest 100 ms) and a worst 3-second window of 28.3 fps. Those are small, but they're real, and they're on the list.

**Castwright costs more, and we know where.** It used about one core more than OBS. Almost all of that is one decision: since a GPU hang in December, Castwright decodes the Mevo's HEVC on the CPU, about a full core. OBS decodes it on the GPU. Without that decode, the two apps use about the same CPU. Castwright also spends twice OBS's video-encoder time on what's meant to be the same encode, which points at an encoder default rather than a design cost. It uses less VRAM (282 vs about 450 MiB) and runs more processes (31 vs 18). That's by design: every source runs in its own process, so a crash in one can't take down the stream.

**One more thing the numbers turned up:** OBS's browser sources used about 1.1–1.3 cores per round. Castwright's used about 0.06, because its browser helper repaints a page only when it changes instead of every frame.

## What's next

- **The Mevo decode back on the GPU**, without bringing back the hang ([#404](https://github.com/castwright/castwright/issues/404)).
- **The encoder-time gap** ([#405](https://github.com/castwright/castwright/issues/405)): line up `vah264enc`'s defaults with OBS's encode, and fix `bench.toml`'s stream encoder, which is set to 60 fps on a 30 fps canvas.
- **Still images re-sent 30 times a second** ([#403](https://github.com/castwright/castwright/issues/403)): the two logos cost about 7% of a core for pictures that never change.
- **Castwright's short hitches** ([#406](https://github.com/castwright/castwright/issues/406)): the engine counts these as skipped output frames itself, so they're dropped on purpose somewhere between the compositor and the stream.
- **More rounds.** Two per app can't say how often OBS falls over. Six or more would.

## Running it yourself

The harness runs on the bench and refuses to start while OBS or an engine is running. It stops only processes it started, and a kernel-log watchdog stops the app under test if the GPU reports a hang.

```bash
scp scripts/bench/obs-ab/* repair-bench:obs-ab/
```

```bash
ssh repair-bench '~/obs-ab/obs-ab.sh'
```

`ROUNDS`, `DWELL`, `WARMUP` and `ORDER` change the run, and `KEEP_VIDEO=1` keeps the recordings. Results land in `~/obs-ab-runs/<stamp>/report.md`. The [harness README](../../scripts/bench/obs-ab/README.md) has the details, including how it stays off air.
