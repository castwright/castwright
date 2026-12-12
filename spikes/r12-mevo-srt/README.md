# R12 spike: Mevo HEVC over SRT with VAAPI decode

Phase 0 spike for castwright/castwright#13. It's a throwaway, and it isn't meant to merge. The engine already ships this path: a `srt` source with `codec = "hevc"` and `audio = "drop"`. This harness measures the path on its own, without the compositor.

## What it does

`soak.py` runs `srtsrc` (caller) ! `tsdemux`, then `h265parse ! vah265dec` with copy-back to NV12 in system memory, into an `appsink`. That's the copy-back path the engine uses on the G11. VA DMA-BUF import is opt-in, and it's off here.

- The demuxer's audio pad is never linked, so AAC is dropped without being parsed or decoded.
- A pipeline error, or 2 s with no frame, restarts the pipeline with 1/2/4 s backoff.
- Every 10 s it prints one JSON line:
  - fps, and the longest gap between frames
  - reconnects
  - its own CPU
  - VCN decode-engine time and its own VRAM, from DRM fdinfo
  - SRT stats

`run.sh <out-dir> [soak.py args]` refuses to start if amdgpu logged a ring timeout or reset in the last 10 minutes. It runs a kernel-log watchdog that kills `soak.py` by PID on the first one. `summarize.py <out-dir>` prints the totals.

`gpu_busy_percent` reads 99 on the G11 whatever is running, so use the fdinfo numbers instead.

## Results (G11, Mevo 1080p30 HEVC over the LAN, 2026-12-08)

### 2 h 10 min soak at the engine's 300 ms SRT latency (18:52–21:02 PST)

The soak shared the bench with one other job: a `nice -n 19 -j4` engine build from about 18:53 to 19:12.

| | |
|---|---|
| Decoded | 1920×1080 NV12, 29.09 fps average |
| 10 s windows below 29 fps | 177 of 780 (41 below 25, worst 14.1) |
| Longest gap between frames, per 10 s window | p50 97 ms, p99 734 ms, max 1362 ms; 29 windows had a gap over 500 ms |
| Reconnects / pipeline errors | 0 / 0 |
| CPU | 18.3 % of one core on average, max 20.1 % |
| VCN decode engine (fdinfo) | 24.0 % on average, max 25.5 % |
| VRAM (own) | 84 MiB, flat for the whole run |
| amdgpu messages in `journalctl -k` | none; the watchdog never fired |
| SRT | 5.6 GB, 4.7 M packets. 2.1 % lost on the way; 66 k (1.4 %) arrived after the 300 ms window and were dropped. RTT p50 19 ms, p99 100 ms, max 246 ms |

The dips are the network, not the decoder. The link's RTT spikes to around 100 ms, and SRT wants a latency of about 4× RTT. At 300 ms, packets that a retransmit would have saved still arrive too late.

### SRT latency: 1000 ms against 300 ms

Two 10-minute runs, one straight after the other:

| | 1000 ms | 300 ms |
|---|---|---|
| fps avg / min (10 s windows) | 29.96 / 29.38 | 29.47 / 26.79 |
| Windows below 29 fps | 0 of 60 | 13 of 60 |
| Longest gap | p99 115 ms, max 115 ms | p99 419 ms, max 419 ms |
| Packets dropped too late | 165 | 3968 |
| Packets lost on the way (all retransmitted or dropped) | 6931 | 7800 |
| CPU / VCN | 18.7 % / 25.2 % | 18.9 % / 24.5 % |

**At 1000 ms, the picture is clean.** That costs 700 ms more delay on the Mevo source. The engine's source has `latency_ms`, so this is a config change.

### Latency inside the pipeline

This is a 60 s run with GStreamer's `latency` tracer: 1653 frames from `srtsrc`'s output to the `appsink` (demux, parse, VA decode, copy-back).

- **Pipeline latency:** p50 13.4 ms, p95 15.3 ms, p99 20.9 ms, max 48.4 ms.
- **Glass to pipeline:** the camera's capture and encode time, plus the network, plus the SRT latency (300 or 1000 ms), plus these ~13 ms.

The camera's own share isn't measured. The Mevo looks straight down at the bench mat, and no screen is in its view. Measuring it needs a flashing timer or a phone held in the frame for a minute. `soak.py --luma X,Y,W,H` logs the brightness of that box per frame, with wall-clock times, for that test.

## Run it

```bash
./run.sh ~/cw-r12-runs/soak --secs 7800            # the 2 h soak
./run.sh ~/cw-r12-runs/look --secs 25 --pgm frame.pgm  # what the camera sees
GST_TRACERS="latency(flags=pipeline)" GST_DEBUG="GST_TRACER:7" ./run.sh ~/cw-r12-runs/latency --secs 60
./summarize.py ~/cw-r12-runs/soak
```
