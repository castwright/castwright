#!/usr/bin/env python3
"""R12 soak: Mevo HEVC over SRT -> tsdemux -> vah265dec with copy-back to system memory.

The audio track is never linked, so it's dropped without being parsed or decoded.

Every 10 s it prints one JSON line:
- fps, the longest gap between frames, reconnects
- this process's CPU
- GPU busy % (average of 250 ms samples; it reads 99 on the G11 whatever runs, so ignore it there)
- the decoder's VCN time and VRAM, from DRM fdinfo
- SRT stats: RTT, packets lost and retransmitted, receive rate

A stall (no frame for 2 s) or a pipeline error restarts the pipeline with 1/2/4 s backoff,
as the engine's source host does.

Options:
  --secs N         run length (default 7200)
  --pgm PATH       write the first decoded frame's luma plane as a PGM (to see what the camera sees)
  --luma X,Y,W,H   log the mean luma of that box for every frame, with the arrival time
                   (CLOCK_REALTIME), to --luma-log; for glass-to-pipeline latency against a flash
                   shown on a screen in view
"""
import argparse, glob, json, os, sys, threading, time
import gi
gi.require_version("Gst", "1.0"); gi.require_version("GstApp", "1.0")
from gi.repository import Gst, GstApp  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("--uri", default="srt://192.168.7.33:4201?mode=caller")
ap.add_argument("--latency", type=int, default=300)
ap.add_argument("--secs", type=int, default=7200)
ap.add_argument("--pgm")
ap.add_argument("--luma")
ap.add_argument("--luma-log", default="luma.log")
a = ap.parse_args()
Gst.init(None)
DRM = sorted(glob.glob("/sys/class/drm/card*/device/gpu_busy_percent"))[0]

DESC = (f"srtsrc name=srt uri={a.uri} latency={a.latency} wait-for-connection=false "
        "! queue max-size-time=1000000000 ! tsdemux name=d "
        "d. ! queue ! h265parse ! vah265dec ! video/x-raw,format=NV12 "
        "! appsink name=v sync=false max-buffers=2 drop=true emit-signals=false")

lock = threading.Lock()
st = dict(frames=0, max_gap=0.0, last=None, first_caps=None)
luma_box = tuple(int(x) for x in a.luma.split(",")) if a.luma else None
luma_f = open(a.luma_log, "a") if luma_box else None
pgm_done = [a.pgm is None]


def on_sample(sink):
    s = sink.pull_sample()
    now = time.monotonic()
    with lock:
        if st["last"] is not None:
            st["max_gap"] = max(st["max_gap"], now - st["last"])
        st["last"] = now
        st["frames"] += 1
    if luma_box or not pgm_done[0]:
        caps = s.get_caps().get_structure(0)
        w, h = caps.get_value("width"), caps.get_value("height")
        buf = s.get_buffer()
        ok, m = buf.map(Gst.MapFlags.READ)
        if ok:
            try:
                y = m.data  # NV12: the first w*h bytes are luma (stride == width for these sizes)
                if not pgm_done[0]:
                    with open(a.pgm, "wb") as f:
                        f.write(f"P5 {w} {h} 255\n".encode() + bytes(y[: w * h]))
                    pgm_done[0] = True
                if luma_box:
                    x0, y0, bw, bh = luma_box
                    tot = 0
                    for r in range(y0, y0 + bh, 4):
                        row = y[r * w + x0: r * w + x0 + bw: 4]
                        tot += sum(row) / max(len(row), 1)
                    luma_f.write(f"{time.clock_gettime(time.CLOCK_REALTIME):.4f} {tot / max(len(range(y0, y0 + bh, 4)), 1):.1f}\n")
            finally:
                buf.unmap(m)
    return Gst.FlowReturn.OK


def fdinfo():
    """VRAM (MiB) and cumulative decode-engine ns for this process's amdgpu clients."""
    seen, vram, dec = set(), 0, 0
    for f in glob.glob("/proc/self/fdinfo/*"):
        try:
            t = open(f).read()
        except OSError:
            continue
        if "amdgpu" not in t:
            continue
        kv = dict(l.split(":", 1) for l in t.splitlines() if ":" in l)
        cid = kv.get("drm-client-id", "").strip()
        if cid in seen:
            continue
        seen.add(cid)
        vram += int(kv.get("drm-memory-vram", "0 KiB").split()[0])
        for k, v in kv.items():
            if k.startswith("drm-engine-dec") or k.startswith("drm-engine-vcn") or k.startswith("drm-engine-enc"):
                dec += int(v.split()[0])
    return vram // 1024, dec


class Run:
    def __init__(self):
        self.pipe = None
        self.reconnects = -1
        self.backoff = 1
        self.retry_at = 0.0

    def start(self):
        self.pipe = Gst.parse_launch(DESC)
        sink = self.pipe.get_by_name("v")
        sink.set_property("emit-signals", True)
        sink.connect("new-sample", on_sample)
        self.pipe.set_state(Gst.State.PLAYING)
        self.started = time.monotonic()
        self.reconnects += 1
        with lock:
            st["last"] = None

    def stop(self):
        if self.pipe:
            self.pipe.set_state(Gst.State.NULL)
            self.pipe = None

    def check(self):
        now = time.monotonic()
        if self.pipe is None:
            if now >= self.retry_at:
                self.start()
            return None
        err = None
        bus = self.pipe.get_bus()
        while True:
            m = bus.pop()
            if not m:
                break
            if m.type == Gst.MessageType.ERROR:
                err = m.parse_error()[0].message
        with lock:
            last = st["last"]
        if err is None and (now - (last or self.started)) > 2.0 and now - self.started > 5:
            err = "stall: no frame for 2 s"
        if err:
            self.stop()
            self.retry_at = now + self.backoff
            self.backoff = min(self.backoff * 2, 4)
            return err
        if last and now - self.started > 30:
            self.backoff = 1
        return None

    def srt_stats(self):
        if not self.pipe:
            return {}
        s = self.pipe.get_by_name("srt").get_property("stats")
        if not s:
            return {}
        out = {}
        for k in ("rtt-ms", "packets-received-lost", "packets-retransmitted", "packets-received-dropped",
                  "receive-rate-mbps", "bytes-received-total", "packets-received"):
            if s.has_field(k):
                out[k] = s.get_value(k)
        return out


r = Run()
r.start()
t0 = time.monotonic()
c_prev, w_prev = os.times(), t0
v_prev = fdinfo()[1]
f_prev = 0
busy = []
errors = []
next_rep = t0 + 10
while time.monotonic() - t0 < a.secs:
    time.sleep(0.25)
    e = r.check()
    if e:
        errors.append(e)
    if True:  # 4 samples a second
        try:
            busy.append(int(open(DRM).read()))
        except OSError:
            pass
    if time.monotonic() >= next_rep:
        next_rep += 10
        now = time.monotonic()
        c = os.times()
        vram, dec = fdinfo()
        with lock:
            fr, gap = st["frames"], st["max_gap"]
            st["max_gap"] = 0.0
        row = dict(
            t=round(now - t0), fps=round((fr - f_prev) / (now - w_prev), 2), max_gap_ms=round(gap * 1000),
            reconnects=r.reconnects, errors=errors[-3:],
            cpu=round(100 * ((c.user - c_prev.user) + (c.system - c_prev.system)) / (now - w_prev), 1),
            gpu_busy=round(sum(busy) / len(busy), 1) if busy else None,
            vcn_pct=round((dec - v_prev) / 1e9 / (now - w_prev) * 100, 1) if dec else None,
            vram_mib=vram, srt=r.srt_stats())
        print(json.dumps(row), flush=True)
        errors.clear(); busy.clear()
        c_prev, w_prev, v_prev, f_prev = c, now, dec, fr
r.stop()
