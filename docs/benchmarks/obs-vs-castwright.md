# OBS vs Castwright on the bench

Castwright exists because OBS kept falling over mid-stream. "It's better" needs more than a feeling, so we ran both apps on the same machine, with the same scenes and the same encode, and measured both the same way.

**Short version:** the first run found that Castwright held its camera frames where OBS didn't, but at almost twice OBS's CPU and encoder time. We fixed what it found and ran it again, which turned up one more problem: a handful of dropped frames per round. We fixed that too. **In the third run, Castwright matched OBS on what viewers get and on CPU, while using less VRAM and leaving the rest of the bench lighter.** It still spends a little more encoder time.

Since then, Castwright has run for an hour on loopback and two and a half hours live on Twitch and YouTube, losing one 24-frame burst on YouTube. Those runs turned up problems around the video instead: YouTube not going on air, memory held by the allocator, and YouTube viewer delay. They're all fixed, and the memory fix held flat through a live hour. See [Since then](#since-then-longer-runs-and-real-platforms).

**A fourth run against OBS, overnight on 2026-12-16,** included two hours per app to two destinations with crashed browser renderers. Neither app lost a frame, and Castwright kept its CPU and VRAM lead. It also turned up one question: Castwright's camera picture held still between keyframes for that whole run. The same two-hour run on 0.1.77 that afternoon came back clean (0.0% repeats, no frames lost), so it was most likely the 0.1.70 build. See [Fourth run](#fourth-run-overnight-2026-12-16).

**A fifth run, on 0.1.89 on 2026-12-18,** came back the same: no frames lost by either app, Castwright's camera repeats at 0.0%, the bench about 21–23 points lighter, and VRAM flat where OBS's climbed. OBS started with less memory and VRAM than Castwright this time, but the two apps weren't running the same browser pages that night. A matched rerun that afternoon, with 9 pages each, put Castwright's memory about 97 MiB over OBS's, spread across processes with no single cause, and its VRAM about 13 MiB over, with the same CPU and the bench 21 points lighter. See [Fifth run](#fifth-run-0189-2026-12-18) and [the matched rerun](#matched-rerun-0191-2026-12-18).

**A sixth run, at 1080p on 2026-12-24, is the first one where Castwright cost clearly more.** Engine 0.1.114, 13 browser pages in each app, both sending 1080p30. Castwright used 2.14 cores to OBS's 1.30 and about 310 MiB more memory, and the bench wasn't any lighter with it. It used about half the VRAM. On the picture, Castwright lost one frame in two rounds; OBS lost none, but fell behind for one whole round and repeated 16% of its camera frames. The gap was widest on the scene with the avatars and emotes, about 3.5 cores against 1.7, and [painting those two pages on the GPU](#follow-up-painting-the-overlays-on-the-gpu) takes about 1.1 cores off it. See [Sixth run](#sixth-run-1080p-2026-12-24).

**A seventh run, on 0.1.132 on 2026-12-27, closed most of that CPU gap.** With those two pages on the GPU, a frame rate set on one camera and a faster conversion for the other, Castwright used 1.40 cores to OBS's 1.30 at 1080p, and 1.38 to 1.25 at 720p. It lost nothing in four rounds. OBS fell behind in all four, repeating 17–26% of its camera frames. Castwright still used about 340 MiB more memory, and its VRAM lead is gone. See [Seventh run](#seventh-run-1080p-and-720p-2026-12-27).

The table is the first three runs, all at 720p:

| | First run (12-09) | Second run (12-10) | Third run (12-10) |
|---|---|---|---|
| Castwright frames lost, per 5½-min round | 3–8 gaps | 11–16 | **0, 1, 1** |
| OBS frames lost, per round | 0 (one round repeating 20% of camera frames) | 0 | 0 |
| Castwright CPU, cores | 2.30 | 1.40 | **1.40** |
| OBS CPU, cores | 1.31 | 1.43 | 1.41 |
| Whole bench, % of all cores (Castwright / OBS) | 66 / 69 | 52 / 67 | **52 / 67** |
| Castwright encoder time, % of wall | 38.8 | 24.2 | 24.1 |
| OBS encoder time, % of wall | 19.5 | 20.1 | 20.1 |
| VRAM (Castwright / OBS) | 282 / 450 MiB | 367 / 462 MiB | **367 / 457 MiB** |

Everything here is reproducible. The harness is in [`scripts/bench/obs-ab/`](../../scripts/bench/obs-ab/), and the raw data is in [`data/2026-12-09-obs-ab/`](data/2026-12-09-obs-ab/), [`data/2026-12-10-obs-ab/`](data/2026-12-10-obs-ab/) and [`data/2026-12-10b-obs-ab/`](data/2026-12-10b-obs-ab/); later runs link their own.

## Why bother

Until this run, the only comparison we had was from Phase 1: Castwright measured at 26–30 fps, and OBS judged by eye to "barely hold 20 fps" on the same bench. One side was measured and the other wasn't, so that's a hunch, not a result. Castwright's whole pitch is that the stream stays up, so it should be tested the same way against what it replaces.

## The rig

- **Machine:** the repair bench, a GMKtec G11 mini PC (AMD Ryzen with integrated Vega 8 graphics, 8 cores), Ubuntu 26.04, KDE Plasma on Wayland, kernel 7.0. The desktop runs on a 4K screen and stays awake the whole time.
- **Versions:** OBS Studio 33.0.0 every time. Castwright 0.1.35 in the first run, a build of main at 0.1.39 (`beda040`) in the second, and the same plus [#424](https://github.com/castwright/castwright/pull/424) in the third.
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

## First run: 2026-12-09

Run `2026-12-09`, 22:41–23:07, two rounds per app.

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

### What it meant

**OBS is fine until it isn't.** In round 2, OBS rendered each frame in 2.5–6 ms and dropped almost nothing. In round 1 the same OBS, with the same scenes and the same config, took 22–44 ms per frame for the entire round. That's over the 33 ms a 30 fps frame allows. Its own fps reading sat at 22–28 on most scenes, and it skipped 7,764 output frames. We found no outside cause: nothing else was running, and the only extra processes were OBS's own browser helpers. The Phase 1 "barely holds 20" was most likely a round like this one.

**A "30 fps" stream can hide a lot.** Through all of round 1, OBS kept sending frames at exactly 30 fps, with 0 gaps and a 34 ms longest gap. It filled the timeline by sending the same picture again, 20% of the time on camera scenes. A timestamp-only fps meter says that round was perfect. You have to decode the video to see it wasn't.

**Castwright was the same both times.** Both rounds matched to within a few tenths on nearly every number, and no camera frame was repeated. It isn't perfect. It had a handful of short hitches per round (the longest 100 ms) and a worst 3-second window of 28.3 fps. Those are small, but they're real, and they're on the list.

**Castwright costs more, and we know where.** It used about one core more than OBS. Almost all of that is one decision: since a GPU hang in December, Castwright decodes the Mevo's HEVC on the CPU, about a full core. OBS decodes it on the GPU. Without that decode, the two apps use about the same CPU. Castwright also spends twice OBS's video-encoder time on what's meant to be the same encode, which points at an encoder default rather than a design cost. It uses less VRAM (282 vs about 450 MiB) and runs more processes (31 vs 18). That's by design: every source runs in its own process, so a crash in one can't take down the stream.

**One more thing the numbers turned up:** OBS's browser sources used about 1.1–1.3 cores per round. Castwright's used about 0.06, because its browser helper repaints a page only when it changes instead of every frame.

## What we fixed

The first run turned up three costs. All three are fixed:

- **The encoder ran a pass OBS doesn't** ([#405](https://github.com/castwright/castwright/issues/405)). GStreamer's `vah264enc` always sends the driver a quality level, and Mesa's AMD driver reads that level as on/off flags. The default turns on a pre-encode pass that doubles the encoder's work, and ffmpeg (what OBS uses) sends no level at all. `target-usage=2` skips the pass: 12.95 → 7.20 ms of encoder time per frame, with slightly better picture quality (SSIM 0.9949 → 0.9954). The `bench.toml` 60 fps setting turned out to cost nothing: the engine already caps the encode at the canvas's 30 fps.
- **The Mevo decoded on the CPU** ([#404](https://github.com/castwright/castwright/issues/404)). It now decodes on the GPU the way OBS does it: the decoder hands each frame straight back to system memory, with no post-processing pass on the GPU's graphics ring, which is where the December hang was. It soaked clean for an hour on the live camera. That's about 0.8 of a core back. *Undone on 2026-12-21:* the VA decode hung the G11's gfx ring twice when the Mevo's feed dropped ([#757](https://github.com/castwright/castwright/issues/757)), so the Mevo decodes on the CPU again. The second through fifth runs below had it on the GPU.
- **Logos were re-sent 30 times a second** ([#403](https://github.com/castwright/castwright/issues/403)). An image is now decoded once in the engine and redrawn only when the file changes, instead of running in its own process at 30 fps.

Two things changed in the setup as well. The Mevo's SRT buffer went from 500 ms to 150 ms for both apps (the link's round trip is 4–7 ms). The scene switcher moved from an external script into the engine, but the harness turns it off for these runs.

## Second run: 2026-12-10

Run `2026-12-10`, 13:46–14:26, three rounds per app, alternating, with the same method as the first run. OBS's first round started while the bench was still busy finishing a build (load average 12.5). It ran clean anyway.

### What viewers get

| | OBS r1 | OBS r2 | OBS r3 | Castwright r1 | Castwright r2 | Castwright r3 |
|---|---|---|---|---|---|---|
| Received fps, average | 30.0 | 30.0 | 30.0 | 29.95 | 29.96 | 29.97 |
| Received fps, worst 3 s | 30.0 | 30.0 | 30.0 | 26.3 | 28.0 | 28.0 |
| Frames lost (gaps of 60 ms or more) | 0 | 0 | 0 | 16 | 12 | 11 |
| Longest gap | 34 ms | 34 ms | 34 ms | 68 ms | 67 ms | 67 ms |
| **Repeated frames on camera scenes** | 0.06% | 0.0% | 0.06% | 0.0% | 0.0% | 0.0% |
| Self-reported skipped (render / output) | 50 / 62 | 17 / 32 | 60 / 75 | 0 / 16 | 0 / 12 | 0 / 10 |

"Frames lost" counts timestamp gaps of 60 ms or more, so 50–56 ms timestamp jitter isn't counted. Every Castwright loss was a single frame.

### What it costs

| | OBS r1 | OBS r2 | OBS r3 | Castwright r1 | Castwright r2 | Castwright r3 |
|---|---|---|---|---|---|---|
| App CPU, % of one core | 145 | 143 | 142 | 140 | 141 | 139 |
| App CPU, p95 | 177 | 162 | 162 | 195 | 197 | 196 |
| System CPU, % of all 8 cores | 68 | 67 | 66 | 52 | 52 | 52 |
| App video-encoder time, % of wall | 20.1 | 20.0 | 20.2 | 24.2 | 24.2 | 24.1 |
| App GPU (GFX) time, % of wall | 19.9 | 19.6 | 19.6 | 18.1 | 18.3 | 18.1 |
| App memory (PSS) | 1060 MiB | 1055 MiB | 1017 MiB | 1146 MiB | 1154 MiB | 1149 MiB |
| App VRAM | 469 MiB | 459 MiB | 459 MiB | 367 MiB | 367 MiB | 367 MiB |
| Processes | 19 | 19 | 19 | 30 | 30 | 30 |

### What it means

**The CPU gap is gone.** Castwright went from 2.3 cores to 1.4, which is OBS's number. The whole machine ran 15 points lighter with Castwright than with OBS (52% of all cores against 67%). Part of that is the browser sources: Castwright repaints a page only when it changes, and OBS repaints every one every frame. Castwright's p95 CPU is higher, so it's spikier than OBS while averaging the same.

**The encoder gap is mostly gone.** 38.8% of wall time down to 24.2%, against OBS's 20.1%. Our own encoder tests had the fix at 21.5–22.1%, but in those the Mevo still decoded on the CPU. Now that the Mevo decodes on the GPU, it shares the same video block with the encoder, and that most likely accounts for the extra 2 points. OBS does the same decode, so the 4-point gap that's left is real, but it's small.

**OBS didn't fall over this time.** It ran three clean rounds: no lost frames, no meaningful repeats, even with the bench busy at the start. It did report skipping 17–60 rendered frames per round and covered for them without a visible repeat. The first run's bad round didn't happen again in three tries, so that kind of failure is rare, not routine. That makes sense: if it happened every time, nobody would use OBS.

**Castwright still dropped single frames.** It lost 11–16 frames per five-minute round, each one alone, with a worst 3-second window of 26–28 fps. It never repeated a camera frame. Nobody watching would notice a single missing frame, but a stream should lose none, and OBS lost none here.

## The dropped frames

GStreamer's `appsrc`, the element that takes each finished frame into the encoder, caps its queue by size as well as by count. The size cap defaults to 200,000 bytes, and one 720p frame is 1.4 MB. We'd set it to hold 2 frames, so it really held 1. Every time the compositor handed over two frames back to back (after a late render), the first was still waiting and got thrown away. The encoder sat idle the whole time. GStreamer's own debug log gave it away: "queue filled (queued 1384448 bytes, max 200000 bytes…)".

The fix is one setting, `max-bytes=0` ([#406](https://github.com/castwright/castwright/issues/406), [#424](https://github.com/castwright/castwright/pull/424)). We got there by measuring, not guessing: a deeper queue behind it changed nothing, which is what pointed at `appsrc`.

## Third run: 2026-12-10

Run `2026-12-10b`, 15:59–16:39, three rounds per app, on a quiet bench (load average 3.6 at the start). The build is the second run's plus the `appsrc` fix.

### What viewers get

| | OBS r1 | OBS r2 | OBS r3 | Castwright r1 | Castwright r2 | Castwright r3 |
|---|---|---|---|---|---|---|
| Received fps, average | 30.0 | 30.0 | 30.0 | 30.0 | 30.0 | 30.0 |
| Received fps, worst 3 s | 30.0 | 30.0 | 30.0 | 30.0 | 29.7 | 29.7 |
| Frames lost (gaps of 60 ms or more) | 0 | 0 | 0 | 0 | 1 | 1 |
| Longest gap | 34 ms | 34 ms | 34 ms | 49 ms | 66 ms | 66 ms |
| Repeated frames on camera scenes | 0.0% | 0.0% | 0.12% | 0.0% | 0.0% | 0.0% |
| Self-reported skipped (render / output) | 39 / 62 | 29 / 42 | 46 / 59 | 0 / 0 | 0 / 1 | 0 / 0 |

### What it costs

| | OBS r1 | OBS r2 | OBS r3 | Castwright r1 | Castwright r2 | Castwright r3 |
|---|---|---|---|---|---|---|
| App CPU, % of one core | 142 | 141 | 141 | 140 | 140 | 140 |
| App CPU, p95 | 167 | 160 | 161 | 199 | 196 | 199 |
| System CPU, % of all 8 cores | 66 | 66 | 67 | 52 | 52 | 52 |
| App video-encoder time, % of wall | 20.1 | 20.0 | 20.1 | 24.2 | 24.1 | 24.1 |
| App GPU (GFX) time, % of wall | 19.2 | 19.2 | 19.2 | 18.0 | 18.0 | 18.1 |
| App memory (PSS) | 1047 MiB | 1049 MiB | 1087 MiB | 1150 MiB | 1150 MiB | 1144 MiB |
| App VRAM | 457 MiB | 457 MiB | 457 MiB | 367 MiB | 367 MiB | 367 MiB |
| Processes | 19 | 19 | 19 | 30 | 30 | 30 |

### What it means

**What viewers get is now a match.** Castwright lost 2 frames in three rounds, against 11–16 per round before the fix. OBS lost none, but it reported skipping 29–62 frames per round internally and covered each one with a repeat. Castwright reported skipping none.

**Everything else held from the second run.** Same CPU as OBS, the whole bench 15 points lighter, about 90 MiB less VRAM, and about 4 points more encoder time.

**The last two lost frames came from somewhere else.** Neither was counted at the encoder's input, so they're upstream of it, most likely in how frames are paced onto the 30 fps grid. One a round is rare enough to leave for now.

## Fourth run: overnight, 2026-12-16

The first OBS rounds since the third run, on Castwright 0.1.70. Two runs back to back, 02:15–06:58, with nobody at the bench:

- **Short:** the usual three 5-minute rounds per app (`2026-12-16-obs-ab-short`).
- **Long:** two hours per app, streaming to two loopback destinations at once, with a browser renderer killed at 30, 60 and 90 minutes (`2026-12-16-obs-ab-long`). It's the longest head-to-head yet.

### What viewers get

The short run's received-side numbers were lost to a harness bug: it crashed writing each round's `received.json` ([#585](https://github.com/castwright/castwright/pull/585), fixed). The long run measures what arrives separately, so it's unaffected.

| Long run, 2 hours | OBS | Castwright |
|---|---|---|
| Received fps, average (both destinations) | 30.0 | 30.0 |
| Received fps, worst 3 s | 30.0 | 30.0 |
| Frames lost, whole run (destination 1 / 2) | 0 / 0 | 0 / 0 |
| Frames lost in the 60 s after each renderer kill | 0 | 0 |
| Second destination up at every check | 24/24 | 24/24 |
| Repeated frames on camera scenes (destination 1 / 2) | 0.07% / 0.48% | **93.3% / 93.3%** |
| Self-reported skipped (render / output) | 814 / 1147 | 6 / 0 |

**The 93% was never pinned down.** Between keyframes, Castwright's camera picture stopped changing: only the first few frames after each 2-second keyframe differed. A frozen picture can't be a dropped frame, so it doesn't show up in the frames-lost rows. But a viewer would see a still camera, so it counts.

Two rechecks at 07:12 and 07:19 the same morning didn't reproduce it, on 0.1.77:
- **One 5-minute round:** 0.0% repeated camera frames, 0 frames lost.
- **Ten minutes of the long run's mode** (two destinations, repeats counted as frames arrive): 0.0%, 0 lost.

The bench's lights are on around the clock, so the scene the cameras saw didn't change between the runs. That left the build as the main suspect: something in 0.1.70 that 0.1.77 no longer does. 0.1.66 couldn't load the current bench config, so a straight build-to-build comparison wasn't possible. Data for the rechecks is in [`data/2026-12-16-recheck/`](data/2026-12-16-recheck/).

### The long run again, on 0.1.77

The same long run, 13:09–17:12 that afternoon: two hours per app, two destinations, three renderer kills per app, Castwright 0.1.77. Data in [`data/2026-12-16-long-0.1.77/`](data/2026-12-16-long-0.1.77/).

| Long run on 0.1.77, 2 hours | OBS | Castwright |
|---|---|---|
| Received fps, average / worst 3 s (both destinations) | 30.0 / 30.0 | 30.0 / 30.0 |
| Frames lost, whole run (destination 1 / 2) | 0 / 0 | 0 / 0 |
| Frames lost in fault windows | 0 | 0 |
| Repeated frames on camera scenes (destination 1 / 2) | 0.09% / 0.33% | **0.0% / 0.0%** |
| Self-reported skipped (render / output) | 866 / 1221 | 1 / 0 |
| App CPU, % of one core | 129.1 | 127.4 |
| System CPU, % of all 8 cores | 66.4 | **44.0** |
| App memory (PSS) | 1052 → 991 MiB | 959 → 922 MiB |
| App VRAM | 449 → 485 MiB | 367 MiB, flat |

Every 10-minute window of Castwright's run had 0.0% camera repeats. That's three clean rechecks on 0.1.77 — five minutes, ten minutes of long mode, and now two hours — against one bad run on 0.1.70. The repeats didn't come back, and the build is the likely cause, though it was never pinned to a change.

OBS crashed with a core dump as it shut down, in both long runs ("GPU process isn't usable", from its browser source). That's after the measured window, so the numbers stand.

### What it costs

| | OBS, short | Castwright, short | OBS, long | Castwright, long |
|---|---|---|---|---|
| App CPU, % of one core | 135.9 | 137.1 | 129.6 | 129.2 |
| App CPU, p95 | 160.7 | 160.7 | — | — |
| System CPU, % of all 8 cores | 59.8 | **40.2** | 66.0 | **43.3** |
| App video-encoder time, % of wall | 20.0 | 24.2 | — | — |
| App GPU (GFX) time, % of wall | 18.7 | 16.0 | — | — |
| App memory (PSS) | 1064 MiB | 998 MiB | 1058 → 996 MiB | 987 → 971 MiB |
| App VRAM | 454 MiB | 367 MiB | 453 → 483 MiB | 367 MiB, flat |

### What it means

**Two hours, two destinations, three crashed renderers, and neither app lost a frame.** That's the bar a stream has to clear, and both cleared it.

**The cost picture held.** Same CPU as OBS, the bench about 20 points lighter, about 90 MiB less VRAM, and VRAM flat where OBS's crept up 30 MiB. Castwright's p95 CPU now matches OBS's. In the third run it was about 35 points higher. The encoder gap is still there, at 24% against 20%.

**The repeated camera frames didn't survive a rerun.** Two clean hours on 0.1.77 put them down to the 0.1.70 build.

## Fifth run: 0.1.89, 2026-12-18

Same harness and settings as the fourth run, on Castwright 0.1.89, 03:38–05:52 with nobody at the bench: the usual three 5-minute rounds per app, then 45 minutes per app to two destinations with a browser renderer killed at 10 and 30 minutes. Data in [`data/2026-12-18-obs-ab-short/`](data/2026-12-18-obs-ab-short/) and [`data/2026-12-18-obs-ab-long/`](data/2026-12-18-obs-ab-long/).

### What viewers get

| | OBS, short | Castwright, short | OBS, long | Castwright, long |
|---|---|---|---|---|
| Received fps, average | 30.0 | 30.0 | 30.0 | 30.0 |
| Received fps, worst 3 s | 30.0 | 29.8 | 30.0 | 30.0 |
| Frames lost (gaps of 60 ms or more) | 0 | 0 | 0 / 0 | 0 / 0 |
| Frames lost in fault windows | — | — | 0 | 0 |
| Repeated frames on camera scenes | 0.1% | **0.0%** | 0.05% / 0.17% | **0.0% / 0.0%** |
| Self-reported skipped (render / output) | 31 / 40 per round | **0 / 0** | 367 / 523 | **0 / 0** |

The short run's received-side numbers are back now that the harness bug is fixed. Long-run pairs are destination 1 / 2. Both apps held one connection per destination for the whole run, and the second destination was up at all 9 checks.

### What it costs

| | OBS, short | Castwright, short | OBS, long | Castwright, long |
|---|---|---|---|---|
| App CPU, % of one core | 138.4 | 142.0 | 135.0 | 134.3 |
| App CPU, p95 | 162.0 | 160.3 | — | — |
| System CPU, % of all 8 cores | 63.6 | **42.5** | 69.4 | **46.5** |
| App video-encoder time, % of wall | 20.1 | 24.3 | — | — |
| App GPU (GFX) time, % of wall | 18.0 | 15.3 | — | — |
| App memory (PSS) | 911 MiB | 1074 MiB | 917 → 929 MiB | 1078 → 1036 MiB |
| App VRAM | 355 MiB | 367 MiB | 354 → 394 MiB | 367 MiB, flat |

### What it means

**Nothing regressed.** No frames lost by either app, no camera repeats from Castwright, and the same CPU as OBS with the bench about 21–23 points lighter. Both apps' system CPU came in a few points over the fourth run's (OBS 59.8 → 63.6, Castwright 40.2 → 42.5 on the short run), by about the same amount, which reads as background load on the bench rather than either app.

**The 12-18 memory figures compare different scene sets.** Both apps read the bench's live configs, and those drifted apart after the fourth run. OBS's scene collection lost its two "Alerts YouTube" and "Alerts Twitch" browser sources on 12-16, leaving it 9 browser pages, down from 11. Castwright's config gained a Twitch alerts page (800×600) and a system-audio capture, so it ran 11. That fits what moved: OBS's PSS fell from 1064 to 911 MiB and its VRAM from 454 to 355 MiB on the same OBS 33.0.0, while Castwright's PSS rose from 998 to 1074 MiB and its process count from 28 to 31. The [matched rerun](#matched-rerun-0191-2026-12-18) below takes the page counts out of it. Within each app the long run still says something: Castwright's VRAM stayed flat at 367 MiB, while OBS's climbed 40 MiB in 45 minutes. The gaps that held on both nights: the bench about 21 points lighter with Castwright, 0 skipped frames against OBS's 26–40 a round, and app CPU within about 3% of a core.

**Neither app replaces a crashed browser renderer.** Each kill took one renderer away for good in both apps, as in the fourth run, and cost no frames either way. OBS dumped core on shutdown once more, after round 1 of the short run, outside the measured window.

### Matched rerun: 0.1.91, 2026-12-18

To get a like-for-like memory number, both apps ran from frozen copies of their configs with the same 9 browser pages. Castwright's copy drops its own alerts and poll pages and the system-audio capture, and its Twitch alerts page matches OBS's "Alerts Twitch Native". Otherwise it's the usual three 5-minute rounds per app, on engine 0.1.91 and OBS 33.0.0, 10:24–11:04. Data in [`data/2026-12-18-obs-ab-matched/`](data/2026-12-18-obs-ab-matched/).

| | OBS | Castwright |
|---|---|---|
| Frames lost / longest gap | 0 / 34 ms | 0 / 34 ms |
| Repeated frames on camera scenes | 0.0% | 0.0% |
| Self-reported skipped (render / output), per round | 24.3 / 34.0 | **0 / 0** |
| App CPU, % of one core (p95) | 137.4 (156.6) | 137.5 (159.0) |
| System CPU, % of all 8 cores | 62.6 | **41.1** |
| App video-encoder time, % of wall | 20.1 | 24.2 |
| App GPU (GFX) time, % of wall | 17.8 | 14.6 |
| App memory (PSS) | **894 MiB** | 992 MiB |
| App VRAM | **354 MiB** | 367 MiB |
| App GTT | **71 MiB** | 105 MiB |
| Processes | 17 | 28 |

Castwright's worst 3-second fps reads 29.67 in every round. That's how the window lines up with the frames, not a lost frame: 0 gaps and 0 frames lost in each round.

**On matched pages, OBS uses less memory.** Taking the two extra pages and the system-audio capture out brought Castwright's PSS from 1074 to 992 MiB, but that still leaves it about 97 MiB over OBS's, with about 13 MiB more VRAM and 34 MiB more GTT. It isn't the process split. A one-round rerun on the same matched configs took a per-process memory snapshot every 30 seconds (11:34–11:48, totals 913 MiB for OBS and 997 for Castwright). Mid-round, it breaks down like this:

| PSS, MiB | OBS | Castwright |
|---|---|---|
| Main process | 530 (sources, compositor, encoder and the browser's main process, all in one) | 143 (engine) |
| Source hosts | — | 222 (9 processes, much of it shared frame buffers) |
| Browser main process | inside `obs` | 150 |
| Renderers, zygotes, GPU and storage | about 327 (GPU 65, zygotes 22, storage 7, renderers about 233) | 389 |
| Network and audio services | 56 | 70 |
| duplexchat | — | 20 |

OBS's renderer figure is inferred: the snapshot couldn't read those processes, so it's the harness total minus everything it could read. Castwright's 389 MiB is one row because the snapshot can't tell those processes apart: everything Chromium forks from its zygote keeps the zygote's command line. A 5-minute round also catches Castwright mid-warm-up. The engine's PSS climbed from 65 to 189 MiB, but its private memory levelled off at 72 MiB by 11:44 and the rest is shared frame buffers, mapped as each scene's sources show up for the first time. The long runs are the steady state, and there Castwright's memory drifted down: 959 → 922 MiB over two hours on 12-16, and 1078 → 1036 over 45 minutes on 12-18. Both apps run the same browser: asking Chromium itself over DevTools (a later matched round, 13:47) showed 9 pages and 10 renderers in Castwright, the same as OBS — Chromium keeps one spare renderer warm. So there's no single cause for the gap. Castwright's engine and source hosts together (365 MiB) come in under OBS's one main process, but its browser's main process runs on its own (150 MiB) where OBS's sits inside `obs` and shares its libraries, duplexchat adds 20 MiB, and the rest is a few MiB per process. Data in [`data/2026-12-18-obs-ab-psnap/`](data/2026-12-18-obs-ab-psnap/).

**Everything else held.** Same app CPU as OBS, the bench 21 points lighter, no skipped frames where OBS skipped a few dozen a round, and the encoder-time gap unchanged at 24% against 20%. [#649](https://github.com/castwright/castwright/pull/649) makes the harness list each app's browser pages in `env.txt` and the report, and warn when the counts differ, so a drift like this one shows up in the run itself.

## Sixth run: 1080p, 2026-12-24

Two things are new. Both apps sent the full 1080p30 at 6000 kbps instead of scaling to 720p, and both showed the same [Spritewright](https://github.com/castwright/spritewright) avatars and emote effects: version 0.15.0's demo, 20 chatters, started fresh each round. Two rounds of 3½ minutes per app on engine 0.1.114 and OBS 33.0.0, 14:45–15:06, with 13 browser pages in each. The bench's own plugins were off. Data in [`data/2026-12-24-obs-ab-1080p/`](data/2026-12-24-obs-ab-1080p/).

**Don't line these numbers up with the earlier runs.** The stream is bigger, the overlays are different, and the bench was at its 25 W power limit when we checked soon after, running at about 1.8 GHz. OBS against Castwright within this run is the fair comparison.

### What viewers get

| | OBS r1 | OBS r2 | Castwright r1 | Castwright r2 |
|---|---|---|---|---|
| Received fps, average | 30.0 | 30.0 | 30.0 | 30.0 |
| Frames lost | 0 | 0 | 0 | 1 |
| Longest gap | 34 ms | 34 ms | 34 ms | 66 ms |
| Repeated frames on camera scenes | **15.9%** | 0.0% | 0.0% | 0.0% |
| Self-reported skipped (render / output) | 176 / 2103 | 0 / 0 | 3 / 0 | 4 / 1 |

### What it costs

| | OBS r1 | OBS r2 | Castwright r1 | Castwright r2 |
|---|---|---|---|---|
| App CPU, % of one core (p95) | **133** (168) | **128** (182) | 215 (365) | 213 (361) |
| System CPU, % of all 8 cores | 77.9 | 64.1 | 71.2 | 71.3 |
| App video-encoder time, % of wall | 40.8 | 40.6 | 47.4 | 47.4 |
| App GPU (GFX) time, % of wall | 17.2 | 13.7 | 15.9 | 16.0 |
| App memory (PSS) | **892 MiB** | **895 MiB** | 1209 MiB | 1197 MiB |
| App VRAM | 482 MiB | 486 MiB | **252 MiB** | **252 MiB** |
| Processes | 21 | 21 | 33 | 33 |

### What it means

**Castwright cost more CPU here.** It took about 0.84 of a core more than OBS in both rounds, with p95 at twice OBS's. In every run since the second, the two were level. This run changed the stream size, the overlays and the engine version all at once, so it can't say which one did it. The gap is there on every scene, and it's biggest on Overhead Camera, the one with the avatars and emote effects: about 3.5 cores against 1.7. On the other six it's 0.5 to 0.9 of a core. [#833](https://github.com/castwright/castwright/issues/833) tracks it.

**The bench wasn't lighter either.** Whole-system CPU averages out the same, 71.0% against 71.2%, but OBS's two rounds are 14 points apart. In the round where OBS kept up, the bench ran 7 points lighter with OBS.

**OBS fell behind for a whole round again.** By its own count it skipped 2,103 of 6,326 output frames in round 1, and viewers would've seen 30 fps with 16% of the camera frames repeated. Round 2 was clean. That's the same failure as in the first run.

**What this run didn't cover:**
- **Scenes with a captured window.** Both apps ran the same seven scenes. The ones that capture a window are out, because the desktop portal cancelled OBS's window captures.
- **No Mevo.** It was offline for both apps.
- **Empty chat, alert and poll pages.** They loaded in both apps but had nothing to show, so a busy chat would cost more than this.
- **Two short rounds.** That's enough to show a CPU gap this steady, and not enough to say how often either app drops a frame.

### Follow-up: painting the overlays on the GPU

Castwright paints browser pages on the CPU unless a source sets [`paint = "gpu"`](../sources.md#browser-sources), and every page in the sixth run was on the CPU. So later that day, 16:21–16:41, we ran Castwright on its own with the two Spritewright pages painted different ways. Same engine, same 1080p30 stream to loopback, same seeded demo. Two rounds of each, 40 seconds a scene. Data in [`data/2026-12-24-paint-gpu/`](data/2026-12-24-paint-gpu/).

| Overhead Camera (r1, r2) | App CPU, cores | Whole bench, % of all cores | App GPU (GFX), % of wall | App VRAM | App memory (PSS) |
|---|---|---|---|---|---|
| Both pages on the CPU (the default) | 3.37, 3.43 | 82, 82 | 26, 26 | 252 MiB | 1320 MiB |
| **Both pages on the GPU** | **2.28, 2.33** | **64, 66** | 28, 29 | 478 MiB | 1368 MiB |
| Only the avatars on the GPU | 3.21, 3.35 | 79, 82 | 27, 28 | 343 MiB | 1434 MiB |
| Both pages swapped for blank ones | 1.82, 1.76 | 59, 55 | 19, 17 | 252 MiB | 1218 MiB |

**Painting both pages on the GPU takes about 1.1 cores off that scene.** It costs about 225 MiB of VRAM and a little GPU time. Moving only the avatars saves about 0.1 of a core, so most of the saving needs the full-screen emote page moved too.

**The picture held up.** No stream frames were lost or repeated in any of the eight rounds. The GPU rounds dropped three single page frames between them, where the browser took more than 45 ms to finish drawing one.

**It doesn't explain the whole gap.** Overhead Mat, which has neither page, stayed at 1.73–1.79 cores every time. Reading the two USB cameras is the biggest part of that scene, at about 0.8 of a core, so that's the next place to look.

**It isn't a new OBS comparison.** OBS wasn't run alongside, and the sixth run's numbers stand as they are. We also haven't tried this at 720p, over a long run, or with a real crowd. The CPU is still the default.

## Seventh run: 1080p and 720p, 2026-12-27

The sixth run again, after the fixes it led to, and then once more at 720p. Engine 0.1.132 against OBS 33.0.0, 20:10–20:51, from frozen copies of both live configs. Same seven scenes, same 13 browser pages in each app, two rounds of 3½ minutes per app at each size. 1080p30 went out at 6000 kbps and 720p30 at 4500, both to loopback. Data in [`data/2026-12-27-obs-ab-1080p/`](data/2026-12-27-obs-ab-1080p/) and [`data/2026-12-27-obs-ab-720p/`](data/2026-12-27-obs-ab-720p/).

Three things changed on Castwright's side:

- **`paint = "gpu"` on the avatar and emote pages.** OBS already paints its pages on the GPU, so now both do.
- **`fps = 30` on the PIXY**, which had been sending 60.
- **A faster conversion for raw USB cameras** ([#836](https://github.com/castwright/castwright/pull/836)), in 0.1.129 and later.

The engine also moved on 18 releases, and the Spritewright demo went from 0.15.0 to 0.18.0.

### What viewers get

| | OBS 1080p (r1, r2) | Castwright 1080p | OBS 720p | Castwright 720p |
|---|---|---|---|---|
| Received fps, average | 30.0, 30.0 | 30.0, 30.0 | 30.0, 30.0 | 30.0, 30.0 |
| Frames lost | 0, 0 | 0, 0 | 0, 0 | 0, 0 |
| **Repeated frames on camera scenes** | **21.6%, 25.6%** | 0.0%, 0.0% | **21.5%, 17.2%** | 0.0%, 0.0% |
| Self-reported output frames skipped | 3900, 2732 | 0, 0 | 2042, 1417 | 0, 0 |

### What it costs

| | OBS 1080p | Castwright 1080p | OBS 720p | Castwright 720p |
|---|---|---|---|---|
| App CPU, % of one core (p95) | **130** (156) | 140 (192) | **125** (157) | 138 (209) |
| System CPU, % of all 8 cores | 81.4 | **67.2** | 82.8 | **70.4** |
| App video-encoder time, % of wall | 41.0 | 47.5 | 18.9 | 21.8 |
| App GPU (GFX) time, % of wall | 18.2 | 16.6 | 17.9 | 19.9 |
| App memory (PSS) | **887 MiB** | 1236 MiB | **884 MiB** | 1219 MiB |
| App VRAM + GTT | 578 MiB | 577 MiB | **527 MiB** | 599 MiB |

VRAM and GTT are added together here because at 1080p both apps had a round where a chunk of one moved to the other. GTT is ordinary memory the GPU borrows.

CPU by scene at 1080p, in cores, both rounds:

| Scene | OBS | Castwright |
|---|---|---|
| Overhead Camera | 1.47, 1.54 | 1.83, 1.96 |
| Starting Soon | 1.33, 1.40 | 1.50, 1.61 |
| Overhead Mat | 1.27, 1.32 | 1.33, 1.35 |
| Scope Camera | 1.28, 1.32 | 1.28, 1.35 |
| Movable Cam | 1.29, 1.29 | 1.23, 1.31 |
| Overhead Background | 1.14, 1.15 | 1.12, 1.15 |
| Ending | 1.17, 1.19 | 1.19, 1.28 |

### What it means

**The CPU gap went from 0.84 of a core to 0.10.** Four of the seven scenes are level, give or take a few hundredths. Most of what's left is on Overhead Camera (about 0.4 of a core) and Starting Soon (about 0.2), the two scenes with full-screen animated pages. On Overhead Camera the browser is the biggest part of what Castwright uses, at about 0.8 of a core.

**Stream size wasn't the problem.** Dropping to 720p barely moved either app's CPU. It cut video-encoder time by more than half.

**OBS fell behind in every round.** By its own count it skipped 62% and 43% of its output frames at 1080p, and 32% and 22% at 720p. The stream still showed 30 fps, with the last frame repeated in the gaps. So read OBS's CPU as the cost of a picture that was stuttering, and the lighter bench under Castwright the same way: in the sixth run, the one round where OBS kept up was the lightest of the four.

**The GPU painting isn't free.** In the sixth run Castwright used about half of OBS's VRAM. That lead is gone, and it still used about 340 MiB more memory.

**What this run didn't cover:** a long run, a busy chat, captured windows, or OBS on a bench where it keeps up.

## Since then: longer runs and real platforms

The A/B answers one question: is Castwright as good as OBS for five minutes on loopback? A real stream runs for hours, on Twitch and YouTube. So the next runs were longer, and two of them went live for real. They're Castwright only, with no OBS round, so nothing in this section is a comparison.

### One hour on loopback: 2026-12-13

Build `abf2bb8`, run `ov471-20261213-193335`. The native alert and poll overlays were drawing, chat ran under synthetic load, and the stream went to two loopback destinations. No faults were injected.

| | Result |
|---|---|
| Frames lost (destination 1 / 2) | 0 / 0 |
| Longest gap | 0 ms |
| Received fps | 30.0 on both |
| Self-reported skipped (render / output) | 8 / 0 |
| App CPU, % of one core | 141 |
| System CPU, % of all 8 cores | 52.4 (benchhud was using about 2 cores that hour) |
| App memory (PSS) | 936 → 1122 MiB over the first 11 minutes of warm-up, then about 20 MiB an hour |
| App VRAM | flat at 367 MiB |

An hour with alerts drawing and chat flowing, and not one frame lost.

### Thirty minutes live: 2026-12-14

Castwright 0.1.58 on the real setup: the real cameras and overlays, going out to real Twitch and YouTube with a TEST STREAM title. The run covered every scene, native polls on both platforms, every alert kind, and the browser sources reloading when their scene comes on program.

| | Result |
|---|---|
| Program fps, average (worst minute) | 30.1 (29.3) |
| Frames missed by the compositor | 0 |
| Frames dropped, Twitch / YouTube | 0 / 0 |
| Bitrate, average | 4.85 Mbps |
| Engine CPU, average | 45% of one core |

The video was clean. It turned up two problems that loopback can't show:

- **YouTube stayed on its waiting screen.** Twitch viewers saw everything, and YouTube viewers saw "starting soon" for the whole run. There were two causes:
  - The engine gave up putting the broadcast on air after two minutes ([#512](https://github.com/castwright/castwright/issues/512), fixed in 0.1.59).
  - Castwright started sending video before it attached the new broadcast to the stream. YouTube's auto-start only fires when video arrives at a broadcast that's already attached, so it never fired ([#523](https://github.com/castwright/castwright/issues/523), fixed in 0.1.63).

  Now a brand-new broadcast goes live by itself 11–13 seconds after go-live, in three runs out of three.
- **Memory climbed about 8 MiB a minute,** from 443 to 730 MiB in 30 minutes. That led to the next run.

### Sixty minutes live: 2026-12-15

Castwright 0.1.62, which reports how much of its heap is actually in use, and how much is freed but still held by the memory allocator ([#521](https://github.com/castwright/castwright/pull/521)). Same real setup, sampled once a minute.

| | 18:57 | 19:12 | 19:27 | 19:42 | 19:57 |
|---|---|---|---|---|---|
| Engine memory (RSS) | 439 MiB | 555 MiB | 612 MiB | 708 MiB | 747 MiB |
| Heap in use | 46 MiB | 48 MiB | 48 MiB | 48 MiB | 49 MiB |
| Freed but held | 94 MiB | 203 MiB | 260 MiB | 355 MiB | 394 MiB |

Program averaged 30.1 fps (worst 29.3) with 0 frames missed and 0 dropped on either platform, at an average of 41% of one core.

**It's not a leak.** Memory in use held flat at 46–49 MiB for the whole hour. All of the growth was glibc's allocator keeping memory it had freed, about 5 MiB a minute, and it hadn't levelled off after an hour.

- **The stopgap:** a `MALLOC_ARENA_MAX=2` line in the bench's start script. With it, freed-but-held memory stayed at 24–29 MiB through the short live checks that followed.
- **The proper fix:** the engine now caps the allocator's arenas itself and hands freed memory back on a timer, so no setting is needed ([#530](https://github.com/castwright/castwright/issues/530), in 0.1.70).

### Sixty minutes live, memory fix: 2026-12-16

Castwright 0.1.77, which has #530 built in, with the `MALLOC_ARENA_MAX` line taken out of the start script. Same real setup, Twitch and YouTube, 07:31–08:32, sampled once a minute.

| | 07:32 | 07:47 | 08:02 | 08:17 | 08:31 |
|---|---|---|---|---|---|
| Engine memory (RSS) | 248 MiB | 260 MiB | 249 MiB | 240 MiB | 246 MiB |
| Heap in use | 39 MiB | 42 MiB | 43 MiB | 44 MiB | 50 MiB |
| Freed but held | 22 MiB | 31 MiB | 30 MiB | 33 MiB | 35 MiB |

**Memory stayed flat.** It held at 236–261 MiB for the whole hour, against 439 → 747 MiB before the fix. Freed-but-held memory stayed under 40 MiB.

Program averaged 30.0 fps with no frames missed during the run. Twitch dropped none. YouTube dropped 24 frames in one hitch at 08:19, when both outputs went about a second without new frames ([#588](https://github.com/castwright/castwright/issues/588)). It's the first dropped frame in two and a half hours live, and the cause isn't known yet. The new YouTube broadcast went on air 6 seconds after video arrived.

### YouTube viewer delay

This isn't a performance number, but it's what YouTube viewers feel. Castwright created its broadcasts at YouTube's normal latency, which put the YouTube player 22–27 seconds behind: that's how long a chat message took to show on the overlay as seen on YouTube. New broadcasts now default to ultra-low latency ([#536](https://github.com/castwright/castwright/issues/536), in 0.1.66), and the same check came in at 6 seconds.

### What it means

**Across an hour on loopback and two and a half hours live, Castwright lost one burst of 24 frames, on one platform.** What the longer, live runs mostly turned up was everything around the video: YouTube going on air, memory over time, and how far behind YouTube viewers are. All three are fixed, and the memory fix has now held for a live hour.

## What's next

- **A multi-hour live run.** The longest live run so far is an hour.
- **The one-second output stall** from the memory-fix run ([#588](https://github.com/castwright/castwright/issues/588)).
- **The CPU gap at 1080p** ([#833](https://github.com/castwright/castwright/issues/833)): down from 0.84 of a core to 0.10. What's left is mostly the browser, on the two scenes with full-screen animated pages.
- **Memory:** about 340 MiB more than OBS with 13 browser pages each.
- **The encoder-time gap that's left:** 22% against OBS's 19% at 720p, 47% against 41% at 1080p, with the same encode on the same video block.
- **More OBS rounds** to put a number on how often it falls over. Six bad rounds in twenty-three so far, plus four and three-quarter clean hours. Four of the six were on one evening, so something about the bench that night may matter.

## Running it yourself

The harness runs on the bench and refuses to start while OBS or an engine is running. It stops only processes it started, and a kernel-log watchdog stops the app under test if the GPU reports a hang.

```bash
scp scripts/bench/obs-ab/*.sh scripts/bench/obs-ab/*.py repair-bench:obs-ab/
```

```bash
ssh repair-bench '~/obs-ab/obs-ab.sh'
```

`ROUNDS`, `DWELL`, `WARMUP` and `ORDER` change the run, and `KEEP_VIDEO=1` keeps the recordings. `HOURS=2 FAULTS=1` is the long test: hours per app, two destinations, and scheduled faults (a browser page crashing; the Mevo fault is off by default). Results land in `~/obs-ab-runs/<stamp>/report.md`. The [harness README](../../scripts/bench/obs-ab/README.md) has the details, including how it stays off air.
