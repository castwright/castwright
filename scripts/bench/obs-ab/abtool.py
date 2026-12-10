#!/usr/bin/env python3
"""OBS vs Castwright A/B on the bench (castwright/castwright#401): the pieces obs-ab.sh runs.

  abtool.py prep-obs  <src obs-studio dir> <dst obs-studio dir> <rtmp server> <ws port> <ws password>
  abtool.py prep-cw   <src bench.toml> <dst toml> <rtmp url>
  abtool.py sample    <root pid> <out.jsonl>                 # 1 Hz until the root pid exits
  abtool.py drive     <ws port> <ws password> <out.jsonl> --warmup S --dwell S [--scenes a,b,c]
  abtool.py received  <recording.flv> <out.json>
  abtool.py report    <run dir>

Python 3.11+ standard library, plus `websockets` for drive. Nothing here talks to anything
but 127.0.0.1 and /proc, /sys.
"""
import argparse
import asyncio
import base64
import glob
import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import time

# The bench's scenes, in the order the driver visits them (names normalised: lower case,
# runs of anything but letters and digits become "-"). Both apps' names normalise to these.
DEFAULT_SCENES = [
    "starting-soon", "overhead-camera", "scope-camera", "browser", "terminal",
    "overhead-background", "chip-programmer", "board-view", "logic-analyzer", "ending",
]


# Scenes whose picture always moves (live cameras), where an exact repeat means a missed frame.
CAMERA_SCENES = ["overhead-camera", "scope-camera"]


def norm(name):
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


# ---------------------------------------------------------------- prep

def prep_obs(src, dst, server, ws_port, ws_password, mevo=None):
    """A scratch copy of OBS's config: custom RTMP to the loopback listener, websocket on its
    own port (so obs-sceneswitch / obs-golive never find it), no Aitum Multistream outputs."""
    if os.path.exists(dst):
        shutil.rmtree(dst)
    shutil.copytree(src, dst, symlinks=True, ignore=shutil.ignore_patterns(
        "logs", "crashes", "profiler_data", ".sentinel", "*.bak", "*.pre-*", "Singleton*"))
    # global.ini's [Locations] names where OBS reads profiles and scene collections from. Left
    # alone, it points back at the real ~/.config, i.e. the real Twitch profile. Point every
    # location at the scratch copy, and refuse if any still names the real config.
    gini = os.path.join(dst, "global.ini")
    scratch_root = os.path.dirname(os.path.abspath(dst))
    real_root = os.path.dirname(os.path.abspath(src))
    text = open(gini).read()
    text = re.sub(r"(?m)^(Configuration|SceneCollections|Profiles|PluginManagerSettings)=.*$",
                  lambda m: f"{m.group(1)}={scratch_root}", text)
    open(gini, "w").write(text)
    for line in text.splitlines():
        if line.startswith("/") or "=" in line and line.split("=", 1)[1].startswith(real_root + "/obs-studio"):
            sys.exit(f"prep-obs: {gini} still points at the real config: {line}")
        if "=" in line and line.split("=", 1)[1].rstrip("/") == real_root:
            sys.exit(f"prep-obs: {gini} still points at the real config: {line}")
    for prof in glob.glob(os.path.join(dst, "basic", "profiles", "*")):
        with open(os.path.join(prof, "service.json"), "w") as f:
            json.dump({"type": "rtmp_custom",
                       "settings": {"server": server, "key": "ab", "use_auth": False}}, f)
    ws = os.path.join(dst, "plugin_config", "obs-websocket", "config.json")
    os.makedirs(os.path.dirname(ws), exist_ok=True)
    cfg = json.load(open(ws)) if os.path.exists(ws) else {}
    cfg.update({"server_enabled": True, "server_port": int(ws_port), "auth_required": True,
                "server_password": ws_password, "alerts_enabled": False, "first_load": False})
    json.dump(cfg, open(ws, "w"))
    shutil.rmtree(os.path.join(dst, "plugin_config", "aitum-multistream"), ignore_errors=True)
    # The collection still reads the Mevo from the retired mevo-relay (udp://127.0.0.1:4202).
    # Castwright pulls it straight over SRT; give OBS the same feed so both have the Mevo.
    if mevo:
        uri, latency_ms = mevo
        url = f"{uri}?mode=caller&latency={int(latency_ms) * 1000}"
        for scenes in glob.glob(os.path.join(dst, "basic", "scenes", "*.json")):
            d = json.load(open(scenes))
            hit = False
            for s in d.get("sources", []):
                st = s.get("settings", {})
                if s.get("id") == "ffmpeg_source" and str(st.get("input", "")).startswith("udp://127.0.0.1:4202"):
                    st["input"] = url
                    hit = True
            if hit:
                json.dump(d, open(scenes, "w"))


def prep_cw(src, dst, url):
    """A scratch copy of bench.toml: every [[output]], [relay] and [auto_switch] dropped, one loopback RTMP
    output added, and the stream encoder at 30 fps to match OBS (bench.toml has 60)."""
    text = open(src).read()
    blocks = re.split(r"(?m)^(?=\[)", text)
    out = []
    for b in blocks:
        head = b.split("\n", 1)[0].strip()
        if head in ("[[output]]", "[output.youtube]", "[relay]") or head.startswith("[relay."):
            continue
        # No native scene switching mid-round (#415): the harness drives the scenes.
        if head == "[auto_switch]" or head.startswith("[auto_switch."):
            continue
        if head == "[[encoder]]":
            b = re.sub(r"(?m)^fps\s*=.*$", "fps = 30", b)
        out.append(b)
    enc = re.findall(r'(?ms)^\[\[encoder\]\]\s*\nid\s*=\s*"([^"]+)"', text)
    if not enc:
        sys.exit("prep-cw: no [[encoder]] in " + src)
    out.append(
        "\n[[output]]\n"
        'id = "ab"\nname = "A/B loopback"\n'
        f'encoder = "{enc[0]}"\nkind = "rtmp"\nurl = "{url}"\n'
        'stream_key_ref = "env:CW_AB_KEY"\n')
    open(dst, "w").write("".join(out))


# ---------------------------------------------------------------- sample

CLK = os.sysconf("SC_CLK_TCK")


def read(path, default=""):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return default


def tree(root):
    kids = {}
    for d in os.listdir("/proc"):
        if d.isdigit():
            st = read(f"/proc/{d}/stat")
            if st:
                ppid = int(st.rsplit(")", 1)[1].split()[1])
                kids.setdefault(ppid, []).append(int(d))
    seen, todo = [], [root]
    while todo:
        p = todo.pop()
        seen.append(p)
        todo.extend(kids.get(p, []))
    return seen


def proc_ticks(pid):
    st = read(f"/proc/{pid}/stat")
    if not st:
        return 0
    f = st.rsplit(")", 1)[1].split()
    return int(f[11]) + int(f[12])  # utime + stime


def proc_pss_kib(pid):
    m = re.search(r"(?m)^Pss:\s+(\d+)", read(f"/proc/{pid}/smaps_rollup"))
    return int(m.group(1)) if m else 0


def drm_clients(pids):
    """amdgpu fdinfo, one entry per DRM client (several fds can share one)."""
    clients = {}
    for pid in pids:
        for fd in glob.glob(f"/proc/{pid}/fdinfo/*"):
            t = read(fd)
            if "drm-client-id" not in t:
                continue
            kv = dict(re.findall(r"(?m)^(drm-[\w-]+):\s+(\d+)", t))
            cid = kv.get("drm-client-id")
            if cid:
                clients[cid] = kv
    gfx = sum(int(v.get("drm-engine-gfx", 0)) for v in clients.values())
    enc = sum(int(v.get("drm-engine-enc", 0)) + int(v.get("drm-engine-enc_1", 0))
              for v in clients.values())
    dec = sum(int(v.get("drm-engine-dec", 0)) for v in clients.values())
    vram = sum(int(v.get("drm-memory-vram", 0)) for v in clients.values())
    gtt = sum(int(v.get("drm-memory-gtt", 0)) for v in clients.values())
    return gfx, enc, dec, vram, gtt


def sys_ticks():
    f = [int(x) for x in read("/proc/stat").split("\n", 1)[0].split()[1:]]
    idle = f[3] + f[4]
    return sum(f), idle


def gpu_busy():
    for p in glob.glob("/sys/class/drm/card*/device/gpu_busy_percent"):
        v = read(p).strip()
        if v.isdigit():
            return int(v)
    return None


def sample(root, out):
    root = int(root)
    ncpu = os.cpu_count()
    prev = None
    with open(out, "a") as f:
        while os.path.exists(f"/proc/{root}"):
            t = time.time()
            pids = tree(root)
            ticks = sum(proc_ticks(p) for p in pids)
            stot, sidle = sys_ticks()
            gfx, enc, dec, vram, gtt = drm_clients(pids)
            cur = (t, ticks, stot, sidle, gfx, enc, dec)
            if prev:
                dt = t - prev[0]
                rec = {
                    "t": round(t, 3),
                    "procs": len(pids),
                    "cpu_core_pct": round(100 * (ticks - prev[1]) / CLK / dt, 1),
                    "sys_cpu_pct": round(100 * (1 - (sidle - prev[3]) / max(1, stot - prev[2])), 1),
                    "gpu_busy_pct": gpu_busy(),
                    # fdinfo engine times are ns; a share of wall time, can exceed 100 with
                    # several queues
                    "app_gfx_pct": round(100 * (gfx - prev[4]) / 1e9 / dt, 1),
                    "app_enc_pct": round(100 * (enc - prev[5]) / 1e9 / dt, 1),
                    "app_dec_pct": round(100 * (dec - prev[6]) / 1e9 / dt, 1),
                    "pss_mib": round(sum(proc_pss_kib(p) for p in pids) / 1024, 1),
                    "vram_mib": round(vram / 1024, 1),  # fdinfo reports KiB
                    "gtt_mib": round(gtt / 1024, 1),
                    "ncpu": ncpu,
                }
                f.write(json.dumps(rec) + "\n")
                f.flush()
            prev = cur
            time.sleep(max(0, 1 - (time.time() - t)))


# ---------------------------------------------------------------- drive

async def drive(port, password, out, warmup, dwell, scenes):
    import websockets

    async with websockets.connect(f"ws://127.0.0.1:{port}", max_size=None) as ws:
        hello = json.loads(await ws.recv())["d"]
        ident = {"rpcVersion": 1, "eventSubscriptions": 0}
        auth = hello.get("authentication")
        if auth:
            secret = base64.b64encode(hashlib.sha256((password + auth["salt"]).encode()).digest())
            ident["authentication"] = base64.b64encode(
                hashlib.sha256(secret + auth["challenge"].encode()).digest()).decode()
        await ws.send(json.dumps({"op": 1, "d": ident}))
        msg = json.loads(await ws.recv())
        if msg.get("op") != 2:
            sys.exit(f"drive: identify failed: {msg}")
        n = 0

        async def req(kind, data=None):
            nonlocal n
            n += 1
            rid = str(n)
            await ws.send(json.dumps({"op": 6, "d": {"requestType": kind, "requestId": rid,
                                                     "requestData": data or {}}}))
            while True:
                m = json.loads(await ws.recv())
                if m.get("op") == 7 and m["d"].get("requestId") == rid:
                    st = m["d"]["requestStatus"]
                    if not st.get("result"):
                        raise RuntimeError(f"{kind}: {st}")
                    return m["d"].get("responseData") or {}

        log = open(out, "a")

        def note(ev, **kw):
            log.write(json.dumps({"t": round(time.time(), 3), "ev": ev, **kw}) + "\n")
            log.flush()

        have = {norm(s["sceneName"]): s["sceneName"]
                for s in (await req("GetSceneList"))["scenes"]}
        plan = [have[s] for s in scenes if s in have]
        missing = [s for s in scenes if s not in have]
        note("scenes", plan=plan, missing=missing, available=sorted(have))
        if missing:
            print(f"drive: these scenes aren't in this app, skipped: {missing}", file=sys.stderr)
        # Never go live anywhere but loopback: OBS reports its stream server; refuse unless it's
        # 127.0.0.1. (Castwright may not implement this request; its scratch config has only the
        # loopback output, which prep-cw wrote.)
        try:
            svc = await req("GetStreamServiceSettings")
        except RuntimeError:
            svc = None
        note("service", service=svc and {"type": svc.get("streamServiceType"),
                                          "server": (svc.get("streamServiceSettings") or {}).get("server")})
        if svc is not None:
            server = (svc.get("streamServiceSettings") or {}).get("server", "")
            if not server.startswith("rtmp://127.0.0.1:"):
                sys.exit(f"drive: refusing to start: stream server is {server!r}, not loopback")
        await req("SetCurrentProgramScene", {"sceneName": plan[0]})
        await req("StartStream")
        note("start")
        await asyncio.sleep(warmup)
        note("measure", stats=await req("GetStats"))
        for name in plan:
            await req("SetCurrentProgramScene", {"sceneName": name})
            note("scene", scene=norm(name))
            await asyncio.sleep(dwell)
            note("scene_end", scene=norm(name), stats=await req("GetStats"),
                 stream=await req("GetStreamStatus"))
        await req("StopStream")
        note("stop")


# ---------------------------------------------------------------- received

def received(rd, nominal=30.0):
    """What reached the listener, over the measured window only (after the warm-up): video
    timestamps, plus repeated frames found by decoding (an app that lags can keep its
    timestamps even by sending the same picture again)."""
    flvs = sorted(glob.glob(os.path.join(rd, "received*.flv")), key=os.path.getsize)
    if not flvs or os.path.getsize(flvs[-1]) == 0:
        return None
    flv = flvs[-1]
    ev = jl(os.path.join(rd, "drive.jsonl"))
    t_start = next((e["t"] for e in ev if e["ev"] == "start"), None)
    t_meas = next((e["t"] for e in ev if e["ev"] == "measure"), None)
    t_end = next((e["t"] for e in reversed(ev) if e["ev"] == "scene_end"), None)
    r = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
         "packet=pts_time", "-of", "csv=p=0", flv], capture_output=True, text=True, check=True)
    ts = sorted(float(x) for x in r.stdout.split() if x and x != "N/A")
    # The stream's first timestamp is close to the driver's "start"; cut to the measured window.
    first = ts[0] if ts else 0.0
    if ts and t_start and t_meas and t_end:
        lo, hi = ts[0] + (t_meas - t_start), ts[0] + (t_end - t_start)
        ts = [t for t in ts if lo <= t <= hi]
    else:
        lo = hi = None
    res = {"file": os.path.basename(flv), "frames": len(ts)}
    if len(ts) > 2:
        span = ts[-1] - ts[0]
        gaps = [b - a for a, b in zip(ts, ts[1:])]
        win, worst, j = 3.0, None, 0
        # worst 3 s: slide a 3 s window by 1 s steps over the timeline
        start = ts[0]
        while start + win <= ts[-1]:
            while j < len(ts) and ts[j] < start:
                j += 1
            k = j
            while k < len(ts) and ts[k] < start + win:
                k += 1
            fps = (k - j) / win
            worst = fps if worst is None else min(worst, fps)
            start += 1.0
        res.update({
            "seconds": round(span, 2),
            "avg_fps": round((len(ts) - 1) / span, 2) if span else None,
            "worst_3s_fps": round(worst, 2) if worst is not None else None,
            "gaps_over_1_5x": sum(1 for g in gaps if g > 1.5 / nominal),
            "longest_gap_ms": round(max(gaps) * 1000, 1),
        })
    if lo is not None and len(ts) > 2:
        # Exact repeats: a frame whose decoded picture is identical to the one before it
        # (mpdecimate keeps a frame when any 8x8 block differs at all). On a camera scene the
        # picture always moves, so a repeat there is a frame the app didn't render anew.
        d = subprocess.run(
            ["ffmpeg", "-hide_banner", "-nostats", "-threads", "2", "-i", flv, "-an",
             "-vf", "mpdecimate=hi=1:lo=1:frac=0", "-loglevel", "debug", "-f", "null", "-"],
            capture_output=True, text=True)
        marks = [(m.group(1), float(m.group(2))) for m in re.finditer(
            r"mpdecimate.* (keep|drop) pts:\S+ pts_time:([0-9.]+)", d.stderr)]
        per = {}
        scene_ev = [e for e in ev if e["ev"] in ("scene", "scene_end")]
        windows, cur = [], None
        for e in scene_ev:
            if e["ev"] == "scene":
                cur = (e["scene"], e["t"])
            elif cur and e["scene"] == cur[0]:
                # skip the first 2 s after a switch: transitions and sources waking up
                windows.append((cur[0], first + (cur[1] + 2 - t_start), first + (e["t"] - t_start)))
        for kind, pt in marks:
            for name, w0, w1 in windows:
                if w0 <= pt <= w1:
                    k, dr = per.get(name, (0, 0))
                    per[name] = (k + (kind == "keep"), dr + (kind == "drop"))
        res["repeats_by_scene_pct"] = {n: round(100 * dr / (k + dr), 1) for n, (k, dr) in per.items() if k + dr}
        cams = [per[n] for n in CAMERA_SCENES if n in per]
        if cams:
            k = sum(x[0] for x in cams); dr = sum(x[1] for x in cams)
            res["camera_repeats_pct"] = round(100 * dr / (k + dr), 2) if k + dr else None
        inw = [kind for kind, pt in marks if lo <= pt <= hi]
        if inw:
            res["repeated_frames_pct"] = round(100 * inw.count("drop") / len(inw), 1)
    json.dump(res, open(os.path.join(rd, "received.json"), "w"), indent=1)
    return res


# ---------------------------------------------------------------- report

def jl(path):
    try:
        return [json.loads(l) for l in open(path) if l.strip()]
    except OSError:
        return []


def pct(vals, p):
    vals = sorted(v for v in vals if v is not None)
    if not vals:
        return None
    return vals[min(len(vals) - 1, int(round(p / 100 * (len(vals) - 1))))]


def mean(vals):
    vals = [v for v in vals if v is not None]
    return round(statistics.fmean(vals), 1) if vals else None


def summarise(rd):
    ev = jl(os.path.join(rd, "drive.jsonl"))
    t0 = next((e["t"] for e in ev if e["ev"] == "measure"), None)
    t1 = next((e["t"] for e in reversed(ev) if e["ev"] == "scene_end"), None)
    smp = [s for s in jl(os.path.join(rd, "samples.jsonl"))
           if t0 is None or (t0 <= s["t"] <= (t1 or 1e18))]
    rec = json.load(open(os.path.join(rd, "received.json"))) if os.path.exists(
        os.path.join(rd, "received.json")) else {}
    first = next((e.get("stats") for e in ev if e["ev"] == "measure"), {}) or {}
    last = next((e.get("stats") for e in reversed(ev) if e["ev"] == "scene_end"), {}) or {}

    def delta(k):
        if k in first and k in last:
            return last[k] - first[k]
        return None

    col = lambda k: [s.get(k) for s in smp]
    return {
        "recv_avg_fps": rec.get("avg_fps"),
        "recv_worst_3s": rec.get("worst_3s_fps"),
        "recv_gaps": rec.get("gaps_over_1_5x"),
        "recv_longest_gap_ms": rec.get("longest_gap_ms"),
        "recv_repeated_pct": rec.get("repeated_frames_pct"),
        "recv_camera_repeats_pct": rec.get("camera_repeats_pct"),
        "app_cpu_core_pct": mean(col("cpu_core_pct")),
        "app_cpu_core_p95": pct(col("cpu_core_pct"), 95),
        "sys_cpu_pct": mean(col("sys_cpu_pct")),
        "gpu_busy_pct": mean(col("gpu_busy_pct")),
        "gpu_busy_p95": pct(col("gpu_busy_pct"), 95),
        "app_gfx_pct": mean(col("app_gfx_pct")),
        "app_enc_pct": mean(col("app_enc_pct")),
        "pss_mib": mean(col("pss_mib")),
        "vram_mib": mean(col("vram_mib")),
        "gtt_mib": mean(col("gtt_mib")),
        "procs": pct(col("procs"), 50),
        "render_skipped": delta("renderSkippedFrames"),
        "render_total": delta("renderTotalFrames"),
        "output_skipped": delta("outputSkippedFrames"),
        "output_total": delta("outputTotalFrames"),
        "samples": len(smp),
    }


ROWS = [
    ("Received fps (avg)", "recv_avg_fps", "higher"),
    ("Received fps (worst 3 s)", "recv_worst_3s", "higher"),
    ("Received gaps > 1.5 frames", "recv_gaps", "lower"),
    ("Longest gap (ms)", "recv_longest_gap_ms", "lower"),
    ("Exact repeated frames, camera scenes (%)", "recv_camera_repeats_pct", "lower"),
    ("Exact repeated frames, all scenes (%)", "recv_repeated_pct", None),
    ("App CPU, % of one core (mean)", "app_cpu_core_pct", "lower"),
    ("App CPU, % of one core (p95)", "app_cpu_core_p95", "lower"),
    ("System CPU, % of all cores", "sys_cpu_pct", "lower"),
    ("GPU busy % (whole GPU incl. KWin, mean)", "gpu_busy_pct", "lower"),
    ("GPU busy % (p95)", "gpu_busy_p95", "lower"),
    ("App GFX time, % of wall", "app_gfx_pct", "lower"),
    ("App encode time, % of wall", "app_enc_pct", "lower"),
    ("App memory, PSS MiB", "pss_mib", "lower"),
    ("App VRAM MiB", "vram_mib", "lower"),
    ("App GTT MiB", "gtt_mib", "lower"),
    ("Processes", "procs", None),
    ("Self-reported render skipped", "render_skipped", "lower"),
    ("Self-reported output skipped", "output_skipped", "lower"),
]


def report(run):
    rounds = {}
    for rd in sorted(glob.glob(os.path.join(run, "*-r[0-9]*"))):
        app = os.path.basename(rd).rsplit("-r", 1)[0]
        rounds.setdefault(app, []).append(summarise(rd))
    json.dump(rounds, open(os.path.join(run, "summary.json"), "w"), indent=1)
    apps = [a for a in ("obs", "castwright") if a in rounds] + sorted(
        a for a in rounds if a not in ("obs", "castwright"))
    lines = [f"# OBS vs Castwright A/B: {os.path.basename(run.rstrip('/'))}", "",
             "Mean over rounds; each round's value in brackets.", "",
             "| Metric | " + " | ".join(apps) + " |", "|---|" + "---|" * len(apps)]
    for label, key, _ in ROWS:
        cells = []
        for a in apps:
            vals = [r[key] for r in rounds[a]]
            m = mean(vals)
            cells.append("—" if m is None else f"{m} ({', '.join('—' if v is None else str(v) for v in vals)})")
        lines.append(f"| {label} | " + " | ".join(cells) + " |")
    text = "\n".join(lines) + "\n"
    open(os.path.join(run, "report.md"), "w").write(text)
    print(text)


# ---------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prep-obs"); [p.add_argument(x) for x in ("src", "dst", "server", "port", "password")]
    p.add_argument("--mevo-from", help="a Castwright config: give OBS its srt source's uri and latency")
    p = sub.add_parser("prep-cw"); [p.add_argument(x) for x in ("src", "dst", "url")]
    p = sub.add_parser("sample"); [p.add_argument(x) for x in ("root", "out")]
    p = sub.add_parser("drive"); [p.add_argument(x) for x in ("port", "password", "out")]
    p.add_argument("--warmup", type=float, default=30)
    p.add_argument("--dwell", type=float, default=30)
    p.add_argument("--scenes", default=",".join(DEFAULT_SCENES))
    p = sub.add_parser("received"); p.add_argument("rd")
    p = sub.add_parser("report"); p.add_argument("run")
    a = ap.parse_args()
    if a.cmd == "prep-obs":
        mevo = None
        if a.mevo_from:
            import tomllib
            srt = [x for x in tomllib.load(open(a.mevo_from, "rb")).get("source", []) if x.get("kind") == "srt"]
            if srt:
                mevo = (srt[0]["uri"], srt[0].get("latency_ms", 500))
        prep_obs(a.src, a.dst, a.server, a.port, a.password, mevo)
    elif a.cmd == "prep-cw":
        prep_cw(a.src, a.dst, a.url)
    elif a.cmd == "sample":
        sample(a.root, a.out)
    elif a.cmd == "drive":
        asyncio.run(drive(a.port, a.password, a.out, a.warmup, a.dwell,
                          [norm(s) for s in a.scenes.split(",") if s]))
    elif a.cmd == "received":
        print(json.dumps(received(a.rd)))
    elif a.cmd == "report":
        report(a.run)


if __name__ == "__main__":
    main()
