# VA encode cost

`encbench.sh` checks what an encoder setting costs on the bench's GPU, without running the engine. It decodes part of a clip once to raw 720p30 NV12, encodes that same input with each variant, and reports per variant:
- VCN time per frame (amdgpu fdinfo)
- speed
- SSIM against the input, so a cheaper setting that looks worse shows up

```bash
scp scripts/bench/enc/encbench.sh repair-bench:encbench/
ssh repair-bench '~/encbench/encbench.sh ~/some-stream.flv 60 60'
```

The variants are a list at the top of the script; edit them for the question at hand. It runs VA encode only (the work the engine does on every stream), under a kernel-log watchdog.

## What it found (#405)

720p30 at 4500 kbps on the G11, one minute of the A/B's real stream:

| Encoder | VCN ms / frame | SSIM |
|---|---|---|
| `vah264enc`, Castwright before #405 (`target-usage` 4, the default) | 12.95 | 0.9949 |
| `vah264enc target-usage=2` (now) | 7.20 | 0.9954 |
| ffmpeg `h264_vaapi` as OBS sets it (no quality level) | 6.20 | 0.9950 |
| `vah265enc`, any `target-usage` | 6.66 | 0.9935 |

**Why:** `vah264enc` always sends a quality level, and Mesa's radeonsi reads it as bits. Levels 1 and 4–7 turn on a pre-encode pass that doubles the VCN time, while 0, 2 and 3 don't. ffmpeg sends no quality level unless you ask for one. `ref-frames` and macroblock rate control made no difference.
