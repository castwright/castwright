# R4 spike: multistream destination isolation

Phase 0 spike for castwright/castwright#19. It's a throwaway with its own Cargo workspace. CI doesn't build it, and it isn't meant to merge. The failure-injection harness is kept here for reuse.

## What it does

One encoder pipeline runs on test sources: `videotestsrc` 720p30, then `vah264enc` (CBR 4.5 Mbit/s, 2 s GOP), plus AAC, muxed to FLV once. Each video tag is numbered in its buffer offset, so each destination can count the frames it never sent. The encode goes to four RTMP destinations, each an ffmpeg listener on loopback.

`r4-multistream <mode> <secs> name=rtmp://… …` fans it out three ways:

- **`tee`:** one pipeline, `tee`, then a leaky queue and an `rtmp2sink` per destination. This is the shared-fate baseline.
- **`appsink`:** the engine's design (`castwright-media::output`). An `appsink` feeds a hub, and one thread per destination pushes into that destination's own `appsrc ! queue ! rtmp2sink` pipeline, joining on a keyframe with the FLV headers from the caps.
- **`inter`:** `intersink`, then an `intersrc ! queue ! rtmp2sink` pipeline per destination. It uses gst-plugins-rs `inter`, registered statically. Ubuntu's GStreamer doesn't package it.

In `appsink` and `inter`, a supervisor checks each destination every 250 ms, the same way the engine's `DestinationUnit` does. A destination fails on any of:

- a bus error
- a backlog of 1.5 s or more
- more than an ack window unacknowledged
- no bytes out for 3 s

A failed destination is torn down on its own thread and restarted with a 1/2/4/8 s backoff.

`run.sh <mode> <out-dir> [secs]` runs the listeners and injects one fault per destination:

| Destination | Fault |
|---|---|
| a | listener killed at t=15, back at t=35 |
| b | listener stalled (`SIGSTOP`) at t=40, resumed at t=55 |
| c | network dropped at t=60, restored at t=75 (`iptables` DROP on its loopback port, both directions; needs passwordless sudo) |
| d | control, never touched |

`summarize.py <out-dir>` prints a table per fault window. `R4_FAULTS=0 run.sh …` skips the faults and prints the fan-out process's CPU instead.

## Results (G11, 2026-12-08, GStreamer 1.28.2)

Two 100 s runs per isolated mode gave the same picture. Each cell is frames sent per second (frames dropped), then the rate the listener received.

**`appsink`:**

| Window | Encoder fps min/avg | a | b | c | d (control) |
|---|---|---|---|---|---|
| Steady | 29 / 30.0 | 29.5 (0) / 27.0 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 |
| a killed | 29 / 30.1 | 0.1 (486) / 0 | 30.1 (0) / 30.0 | 30.1 (0) / 30.0 | 30.1 (0) / 30.0 |
| b stalled | 30 / 30.1 | 26.1 (299) / 21.0 | 11.3 (0) / 2.0 | 30.1 (0) / 30.0 | 30.1 (0) / 30.0 |
| c net drop | 30 / 30.0 | 30.0 (0) / 30.0 | 24.1 (550) / 18.9 | 8.9 (256) / 0.9 | 30.0 (0) / 30.1 |

**`inter`:**

| Window | Encoder fps min/avg | a | b | c | d (control) |
|---|---|---|---|---|---|
| Steady | 29 / 30.0 | 29.5 (0) / 27.0 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 |
| a killed | 29 / 30.0 | 1.2 (0) / 1.4 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 | 30.0 (0) / 30.0 |
| b stalled | 29 / 30.0 | 30.0 (727) / 25.3 | 10.7 (0) / 1.9 | 30.1 (0) / 30.0 | 30.1 (0) / 30.0 |
| c net drop | 29 / 30.1 | 30.0 (0) / 30.0 | 26.0 (520) / 21.0 | 8.9 (0) / 0.7 | 30.0 (0) / 30.0 |

How to read these tables:

- A destination's drops show up in the window where it comes back. The frame numbering counts the frames it missed while it was down.
- Destination a's 27 fps steady receive rate is an artifact: ffmpeg's first progress line lands mid-second.
- The c drop is caught by the ack watchdog within about 3 s.

**`tee`:** killing a's listener at t=15 errored `rtmp2sink`, and the error stopped the whole pipeline. From then on, all four destinations and the encoder sat at 0 fps for the rest of the run.

| | `appsink` | `inter` | `tee` |
|---|---|---|---|
| Control destination through all three faults | 0 dropped, ≥ 29 fps | 0 dropped, 30 fps | dead at the first fault |
| Encoder | 29–30 fps throughout | 29–30 fps throughout | stopped |
| Back after the fault ended | a 9 s, b 0 s, c 12–13 s | a 7 s, b 10 s, c 12–13 s | never |
| Slowest teardown of a failed destination | 15–22 ms | ≤ 1 ms | n/a |
| Fan-out process CPU, steady, 4 destinations | 64.5 / 64.8 % | 63.6 / 64.6 % | 63.5 / 61.8 % |

- **Recovery time** is mostly the backoff, since the destination had failed several times by then. Restarts were 4–5 per faulted destination.
- **The b stall with `appsink`:** b came straight back on `SIGCONT`, because its newest pipeline was still connecting.
- **CPU** is dominated by the test sources and AAC. The fan-out itself doesn't show.
- **Teardown with `appsink`** is slower because it joins the feeder thread, which polls every 200 ms.

## Pick: `appsink`/`appsrc`

Both isolated designs meet the bar: one encode, and any one destination can die, stall or lose its network without the others or the encoder noticing. `tee` can't.

We stay with `appsink`/`appsrc`, which the engine already ships, for three reasons:

- **Packaging:** `intersink`/`intersrc` come from gst-plugins-rs, which Ubuntu 26.04's GStreamer doesn't package. We'd have to link `gst-plugin-inter` statically on every platform, for no measured gain.
- **Control:** the hub gives us the parts the engine needs. Each destination gets a bounded channel, so a slow one drops tags without blocking the encode. The frame numbering counts dropped frames per destination, and the recording reads the same tap.
- **Same mechanism underneath:** `inter` is `appsink`/`appsrc` packaged as an element (gstreamer-utils `StreamProducer`). Its keyframe join and near-zero teardown are nice, but they don't change isolation.

`inter` stays a fallback if we ever want the hub out of our code.

## Run it

```bash
CARGO_TARGET_DIR=~/.cache/cw-spikes-target cargo build --release
ln -sfn ~/.cache/cw-spikes-target target
./run.sh appsink ~/cw-r4-runs/appsink-1 && ./summarize.py ~/cw-r4-runs/appsink-1
R4_FAULTS=0 ./run.sh inter ~/cw-r4-runs/cpu-inter 40
```

It needs ffmpeg, `bc`, `iptables` with passwordless sudo, and a VA encoder (swap `vah264enc` for `x264enc` elsewhere). It uses ports 19351–19354 on loopback only.
