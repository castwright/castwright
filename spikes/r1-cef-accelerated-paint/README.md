# R1 finish: CEF accelerated paint on the G11

This is a throwaway spike for castwright/castwright#114. It is not part of the engine workspace.

It opens every browser source in a Castwright config (by default the BENCH import, 11 pages) with the same CEF setup as `castwright-browser`. Each page's paints land in a wgpu texture:

- **`--r1-paint cpu`:** `OnPaint` BGRA, uploaded with `write_texture`. This is Phase 1's way.
- **`--r1-paint gpu`:** `OnAcceleratedPaint` DMA-BUFs, imported into Vulkan once per buffer and copied on the GPU into the page's texture before the callback returns.

CEF's buffers on this box have an implicit, AMD-tiled layout (`DRM_FORMAT_MOD_INVALID`). They are imported as an `OPTIMAL` image on a dedicated import of the fd, so RADV applies the buffer's tiling metadata. `R1_AS_LINEAR=1` imports them as linear instead, which is wrong and kept to show why.

```bash
CEF_PATH=<an extracted CEF 158 linux64 dist> cargo build --release
./target/release/r1-cef-accelerated-paint --r1-paint cpu [--r1-seconds N] [--r1-no-invalidate]
DISPLAY=:0 XAUTHORITY=<session xauth> ./target/release/r1-cef-accelerated-paint \
  --r1-paint gpu --r1-ozone x11 --r1-switch enable-native-gpu-memory-buffers
```

Other options:

- `--r1-config <toml>`: the config to read pages from.
- `--r1-only N`: open only the first N pages.
- `--r1-switch k[=v]`: pass an extra Chromium switch.
- `--r1-no-invalidate`: repaint on change, instead of forcing a repaint at each page's frame rate.
- `R1_DUMP=<dir>`: write each page's final frame as PAM.

At the end it prints one line per page (paint rate, buffer layout, mean alpha) and a `RESULT` line with CPU for the whole CEF process tree, GPU busy and VRAM. Page URLs are never printed, because they can carry tokens.

Results and the decision are in the working folder's `research.md`, under R1 finish.
