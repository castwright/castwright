# R16: wgpu DMA-BUF import and export on the G11

This is a throwaway spike for castwright/castwright#112. It is not part of the engine workspace.

The spike builds a 1920x1080 canvas at 30 fps:

- **Inputs:** the Mevo stream (HEVC over UDP into `vah265dec`) and the PIXY (MJPEG into `vajpegdec`), imported into wgpu as DMA-BUFs with no copy, plus 11 BGRA overlays uploaded every frame.
- **Composite:** all layers go into an RGBA canvas.
- **Outputs:** the canvas is written as NV12 into VA-allocated frames, which go to `vah264enc` (720p) and `vah265enc` (1080p) with no readback.

It prints fps, GPU busy %, VRAM and encoded frame counts every second, then a `RESULT` line at the end.

```bash
cargo build --release
./target/release/r16-wgpu-dmabuf [--import dmabuf|upload] [--export dmabuf|none] [--uncapped] \
  [--seconds N] [--overlays N] [--png canvas.ppm]
```

Environment switches:

- `R16_TRACE=1`: per-stage trace.
- `R16_OUT_ALLOC=vulkan`: use the Vulkan-allocated output path, which leaks inside the GStreamer 1.28 VA encoders.
- `R16_SELFTEST=<pipeline>`: run a pipeline in this process and exit.

The Mevo input expects an MPEG-TS on `udp://127.0.0.1:4202`. The PIXY input expects the bench's `/dev/v4l/by-id` path.

Results and the decision are in the working folder's `research.md`, under R16.
