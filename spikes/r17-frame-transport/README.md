# R17: frames between processes

This is a throwaway spike for castwright/castwright#113. It is not part of the engine workspace.

The binary takes two roles. The parent (engine side) spawns a child (source host) from the same binary, and they talk over a `SOCK_SEQPACKET` socket:

- **DMA-BUF kinds** (`mevo`, `pixy`): each decoder buffer's fd crosses once with `SCM_RIGHTS`, then each frame is a small descriptor. The engine imports each buffer into Vulkan once and releases the previous frame when the next one lands. The host drops frames rather than block once the engine holds 3.
- **CPU kinds** (`cpu1080`, `cpu720`): a 4-slot memfd ring. The host copies each frame into a slot, and the engine uploads it to a texture.

```bash
cargo build --release
./target/release/r17-frame-transport <mevo|pixy|cpu1080|cpu720> [--seconds N] [--kill-at S]
```

At the end it prints a `RESULT` line (fps, delivery and fence latency, CPU on both sides, fds, VRAM), and the child prints a `CHILD` line. `--kill-at S` SIGKILLs the child at S seconds while a frame is held. It then checks the held frame still reads back, drops it, checks VRAM, respawns the child and times the first frame, and prints a `KILL` line.

`mevo` expects an MPEG-TS on `udp://127.0.0.1:4202`. `pixy` and `cpu720` expect the bench's PIXY at its `/dev/v4l/by-id` path.

Results and the decision are in the working folder's `research.md`, under R17.
