#!/usr/bin/env python3
"""OBS vs Castwright A/B on the bench (castwright/castwright#401): the pieces obs-ab.sh runs.

  abtool.py prep-obs  <src obs-studio dir> <dst obs-studio dir> <rtmp server> <ws port> <ws password>
                      [--aitum-server URL]      # keep Aitum Multistream, pointed at loopback
                      [--spritewright PORT]     # Spritewright pages go to the harness's own copy
  abtool.py prep-cw   <src bench.toml> <dst toml> <rtmp url> [--url2 URL]
                      [--overlays API_PORT]    # native alert + poll pages for the alert browsers
                      [--spritewright PORT]
  abtool.py spritewright <obs-studio dir> <bench.toml>      # the Spritewright pages in either config
  abtool.py check     [--obs DIR] [--cw TOML] --ports P,P   # refuse anything that isn't loopback
  abtool.py schedule  <duration s> [--every S] [--plan SPEC] [--block S] ...  # fault schedule JSON
  abtool.py plan      ...                                   # the dry run's summary
  abtool.py sample    <root pid> <out.jsonl>                 # 1 Hz until the root pid exits
  abtool.py drive     <ws port> <ws password> <out.jsonl> --warmup S --dwell S [--scenes a,b,c]
                      [--duration S | --cycles N] [--dests 2] [--faults JSON] ...
  abtool.py received  <round dir> [--sub dest2]
  abtool.py renderers <app pid>                    # read-only: what the browser fault would pick
  abtool.py mevo-check | mevo-block <ip> <port> | mevo-unblock   # the fault's nftables table
  abtool.py report    <run dir>

Python 3.11+ standard library, plus `websockets` for drive. Nothing here talks to anything
but 127.0.0.1 and /proc, /sys. The one exception is on purpose: mevo-block drops the bench's
own traffic to and from the Mevo (sudo nft), and mevo-unblock puts it back.
"""
import argparse
import asyncio
import base64
import bisect
import glob
import hashlib
import ipaddress
import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time
import urllib.parse
import urllib.request

# The bench's scenes, in the order the driver visits them (names normalised: lower case,
# runs of anything but letters and digits become "-"). Both apps' names normalise to these.
DEFAULT_SCENES = [
    "starting-soon", "overhead-camera", "scope-camera", "browser", "terminal",
    "overhead-background", "chip-programmer", "board-view", "logic-analyzer", "ending",
]


# Scenes whose picture always moves (live cameras), where an exact repeat means a missed frame.
CAMERA_SCENES = ["overhead-camera", "scope-camera"]
# Per-scene numbers leave out this many seconds after each switch: transitions and sources
# waking up.
SCENE_SETTLE = 2


def norm(name):
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


# ---------------------------------------------------------------- prep

# Spritewright's pages: `plugin://spritewright/…` in bench.toml, its default address in OBS.
SPRITEWRIGHT = re.compile(r"^(?:plugin://spritewright|http://(?:127\.0\.0\.1|localhost):3232)(?=[/?#]|$)")


def spritewright_url(url, port):
    """`url` on the harness's own Spritewright if it's one of Spritewright's pages, else as is.
    The live one is a plugin the real engine runs, so it's down whenever the harness runs."""
    return SPRITEWRIGHT.sub(f"http://127.0.0.1:{int(port)}", str(url))


def prep_obs(src, dst, server, ws_port, ws_password, mevo=None, aitum_server=None, aitum_key="ab2",
             spritewright=None):
    """A scratch copy of OBS's config: custom RTMP to the loopback listener, websocket on its
    own port (so obs-sceneswitch / obs-golive never find it). Aitum Multistream's outputs are
    dropped, or with `aitum_server`, kept and pointed at that second loopback listener."""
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
    aitum_dir = os.path.join(dst, "plugin_config", "aitum-multistream")
    if aitum_server:
        prep_aitum(os.path.join(aitum_dir, "config.json"), aitum_server, aitum_key)
    else:
        shutil.rmtree(aitum_dir, ignore_errors=True)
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
    if spritewright:
        for scenes in glob.glob(os.path.join(dst, "basic", "scenes", "*.json")):
            d = json.load(open(scenes))
            for s in d.get("sources", []):
                if s.get("id") == "browser_source" and "url" in s.get("settings", {}):
                    s["settings"]["url"] = spritewright_url(s["settings"]["url"], spritewright)
            json.dump(d, open(scenes, "w"))


# Where a destination can hide in a config: any string under one of these keys, or any string
# that is itself a streaming URL. Everything found must be rtmp://127.0.0.1:<one of our ports>.
DEST_KEYS = re.compile(r"(?i)(server|url|uri|endpoint|ingest)")
DEST_URL = re.compile(r"(?i)^\s*(rtmps?|srt|rist|whip)://")
# Secrets in an Aitum output: stream keys become the test key, anything else that looks like a
# credential is blanked. Real values are never printed.
KEY_FIELDS = {"stream_key", "key"}
SECRET_FIELD = re.compile(r"(?i)(key|token|password|passphrase|secret|auth)")


class Unsafe(Exception):
    """A config that could put something on air. The message never contains a secret."""


def loopback_ok(url, ports=None):
    m = re.match(r"^rtmp://127\.0\.0\.1:(\d+)(/|$)", str(url))
    return bool(m) and (not ports or int(m.group(1)) in ports)


def aitum_outputs(cfg):
    """(profile name, output dict) for every Aitum Multistream output. `profiles` is a list on
    the bench; a dict keyed by profile name is handled too."""
    profs = cfg.get("profiles", [])
    items = profs.items() if isinstance(profs, dict) else enumerate(profs)
    for pk, prof in items:
        if not isinstance(prof, dict):
            continue
        pname = prof.get("name", pk)
        for o in prof.get("outputs", []) or []:
            if isinstance(o, dict):
                yield str(pname), o


def walk(node, path=""):
    if isinstance(node, dict):
        for k, v in node.items():
            yield from walk(v, f"{path}.{k}" if path else str(k))
    elif isinstance(node, list):
        for i, v in enumerate(node):
            yield from walk(v, f"{path}[{i}]")
    else:
        yield path, node


def dest_problems(node, ports, where):
    """Every destination-looking string in `node` that isn't one of our loopback listeners."""
    bad = []
    for path, v in walk(node):
        if not isinstance(v, str) or not v.strip():
            continue
        leaf = re.split(r"[.\[]", path)[-1]
        if (DEST_KEYS.search(leaf) and "://" in v) or DEST_URL.match(v):
            if not loopback_ok(v, ports):
                # the scheme and host only: a URL can carry a key in its path
                u = urllib.parse.urlsplit(v.strip())
                bad.append(f"{where}: {path} points at {u.scheme}://{u.hostname}:{u.port or ''}")
    return bad


def prep_aitum(path, server, key):
    """Keep the bench's Aitum Multistream profile as it is, but point every output at the
    second loopback listener with a test key. Refuses (Unsafe) if a destination survives."""
    if not os.path.exists(path):
        raise Unsafe(f"no Aitum Multistream config at {path}; a second destination needs one")
    cfg = json.load(open(path))
    outs = list(aitum_outputs(cfg))
    if not outs:
        raise Unsafe(f"{path} has no profiles[].outputs[]")
    secrets = []
    for _, o in outs:
        for p, v in list(walk(o)):
            leaf = re.split(r"[.\[]", p)[-1]
            if isinstance(v, str) and v and SECRET_FIELD.search(leaf):
                secrets.append(v)
        _scrub(o, key)
        o["stream_server"] = server
    port = int(re.match(r"^rtmp://127\.0\.0\.1:(\d+)", server).group(1))
    bad = dest_problems(cfg, {port}, os.path.basename(path))
    text = json.dumps(cfg, indent=1)
    if any(s != key and len(s) >= 12 and s in text for s in secrets):
        bad.append(f"{os.path.basename(path)}: a real secret is still in it")
    if bad:
        os.remove(path)  # never leave it behind half-rewritten
        raise Unsafe("; ".join(bad))
    with open(path, "w") as f:
        f.write(text)
    return [(p, o.get("name", "?")) for p, o in outs]


def _scrub(node, key):
    if isinstance(node, dict):
        for k, v in node.items():
            if isinstance(v, (dict, list)):
                _scrub(v, key)
            elif isinstance(v, str) and k in KEY_FIELDS:
                node[k] = key
            elif isinstance(v, str) and v and SECRET_FIELD.search(k):
                node[k] = ""
    elif isinstance(node, list):
        for v in node:
            _scrub(v, key)


def check_obs(dst, ports):
    """Problems with a prepared OBS config: every profile's stream service and every Aitum
    output must be one of our loopback listeners."""
    bad = []
    profs = glob.glob(os.path.join(dst, "basic", "profiles", "*", "service.json"))
    if not profs:
        bad.append(f"{dst}: no profiles")
    for svc in profs:
        s = json.load(open(svc)).get("settings", {})
        if not loopback_ok(s.get("server", ""), ports):
            bad.append(f"{svc}: stream server isn't a loopback listener")
    ait = os.path.join(dst, "plugin_config", "aitum-multistream", "config.json")
    if os.path.exists(ait):
        bad += dest_problems(json.load(open(ait)), ports, "aitum-multistream/config.json")
    return bad


def check_cw(path, ports):
    """Problems with a prepared Castwright config: only loopback RTMP outputs, no relay."""
    import tomllib
    cfg = tomllib.load(open(path, "rb"))
    bad = []
    if "relay" in cfg:
        bad.append(f"{path}: has a [relay]")
    outs = cfg.get("output", [])
    if not outs:
        bad.append(f"{path}: no [[output]]")
    for o in outs:
        if o.get("kind") != "rtmp" or not loopback_ok(o.get("url", ""), ports):
            bad.append(f"{path}: output {o.get('id')!r} isn't a loopback RTMP listener")
        if "youtube" in o:
            bad.append(f"{path}: output {o.get('id')!r} manages a YouTube broadcast")
    return bad


# The third-party alert browsers bench.toml stacks in one corner: StreamElements for each
# platform and Twitch's own alert box (#471).
ALERT_BROWSERS = ("alerts-youtube", "alerts-twitch", "alerts-twitch-native")


def native_overlays(text, port, token):
    """`text` with every ALERT_BROWSERS source and scene item gone, and Castwright's own alert
    and poll pages, served by the test engine on `port` with its API token, in each scene that
    had one (#471). A scene item is its [[scene.items]] block plus the [scene.items.*] tables
    after it."""
    base = f"http://127.0.0.1:{port}/overlays"
    pages = {"cw-alerts": ("Castwright alerts", f"{base}/alerts?token={token}&text=on"),
             "cw-poll": ("Castwright poll", f"{base}/poll?token={token}")}
    blocks = re.split(r"(?m)^(?=\[)", text)
    out, dropping, added = [], False, set()
    for b in blocks:
        head = b.split("\n", 1)[0].strip()
        sid = re.search(r'(?m)^(?:id|source)\s*=\s*"([^"]+)"', b)
        sid = sid.group(1) if sid else None
        # A dropped block takes its own sub-tables with it ([source.*], [scene.items.*]).
        if not (head.startswith("[source.") or head.startswith("[scene.items.")):
            dropping = False
        if head in ("[[source]]", "[[scene.items]]") and sid in ALERT_BROWSERS:
            dropping = True
            if head == "[[scene.items]]":
                scene = sum(1 for x in out if x.startswith("[[scene]]"))
                if scene not in added:  # the native pages take the first alert item's place
                    added.add(scene)
                    for pid in pages:
                        out.append(f'[[scene.items]]\nsource = "{pid}"\n\n'
                                   "[scene.items.transform]\nx = 0.0\ny = 0.0\n"
                                   "width = 1920.0\nheight = 1080.0\n\n")
            continue
        if dropping:
            continue
        out.append(b)
    first_scene = next((i for i, b in enumerate(out) if b.startswith("[[scene]]")), len(out))
    srcs = "".join(f'[[source]]\nid = "{pid}"\nname = "{name}"\nkind = "browser"\nurl = "{u}"\n'
                   "width = 1920\nheight = 1080\nfps = 30\naudio = \"drop\"\n\n"
                   for pid, (name, u) in pages.items())
    out.insert(first_scene, srcs)
    return "".join(out)


def prep_cw(src, dst, url, url2=None, overlays=None, spritewright=None):
    """A scratch copy of bench.toml: every [[output]], [relay], [auto_switch] and
    [[scene.switch]] dropped, one loopback RTMP
    output added (two with `url2`), and the stream encoder at 30 fps to match OBS (bench.toml
    has 60). With `overlays` (the test engine's API port), the alert browsers become
    Castwright's own alert and poll pages, with the token from CW_AB_API_TOKEN."""
    text = open(src).read()
    if overlays:
        token = os.environ.get("CW_AB_API_TOKEN", "")
        if not token:
            sys.exit("prep-cw: --overlays needs CW_AB_API_TOKEN")
        text = native_overlays(text, overlays, token)
    if spritewright:
        text = re.sub(r'(?m)^(url\s*=\s*")([^"]*)(")',
                      lambda m: m[1] + spritewright_url(m[2], spritewright) + m[3], text)
    blocks = re.split(r"(?m)^(?=\[)", text)
    out = []
    for b in blocks:
        head = b.split("\n", 1)[0].strip()
        if head in ("[[output]]", "[output.youtube]", "[relay]") or head.startswith("[relay."):
            continue
        # No native scene switching mid-round (#415): the harness drives the scenes.
        # A scene's own [[scene.switch]] rules go too: one that names a detector [auto_switch]
        # sets up is refused without it, and the engine won't start.
        if head in ("[auto_switch]", "[[scene.switch]]") or head.startswith(("[auto_switch.", "[scene.switch.")):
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
    if url2:
        out.append(
            "\n[[output]]\n"
            'id = "ab2"\nname = "A/B loopback 2"\n'
            f'encoder = "{enc[0]}"\nkind = "rtmp"\nurl = "{url2}"\n'
            'stream_key_ref = "env:CW_AB_KEY2"\n')
    open(dst, "w").write("".join(out))
    if url2:  # the long test's config is checked here; the short one as it always was
        ports = {int(re.match(r"^rtmp://127\.0\.0\.1:(\d+)", u).group(1)) for u in (url, url2)}
        bad = check_cw(dst, ports)
        if bad:
            os.remove(dst)
            raise Unsafe("; ".join(bad))


# ---------------------------------------------------------------- pages

def obs_browsers(conf):
    """The browser sources in the scene collection OBS opens from `conf`: SceneCollectionFile
    in user.ini (OBS 31 and later), else in global.ini."""
    m = None
    for ini in ("user.ini", "global.ini"):
        path = os.path.join(conf, ini)
        if not m and os.path.exists(path):
            with open(path, encoding="utf-8-sig") as f:
                m = re.search(r"(?m)^SceneCollectionFile=(.+)$", f.read())
    if not m:
        sys.exit(f"pages: no SceneCollectionFile in {conf}/user.ini or global.ini")
    name = m.group(1).strip().removesuffix(".json")  # user.ini keeps the extension
    with open(os.path.join(conf, "basic", "scenes", name + ".json")) as f:
        d = json.load(f)
    return [s for s in d.get("sources", []) if s.get("id") == "browser_source"]


def cw_browsers(path):
    """The browser sources in a Castwright config."""
    import tomllib
    cfg = tomllib.load(open(path, "rb"))
    return [s for s in cfg.get("source", []) if s.get("kind") == "browser"]


def obs_pages(conf):
    """OBS's browser sources: (name, width, height) each."""
    return sorted((s.get("name", ""), s.get("settings", {}).get("width"), s.get("settings", {}).get("height"))
                  for s in obs_browsers(conf))


def cw_pages(path):
    """Castwright's browser sources: (id, width, height) each."""
    return sorted((s.get("id", ""), s.get("width"), s.get("height")) for s in cw_browsers(path))


def page_urls(obs_conf, cw_conf):
    """(app, page, url) for every browser page in either config. URLs can hold tokens: never print one."""
    return ([("obs", s.get("name", ""), str(s.get("settings", {}).get("url", ""))) for s in obs_browsers(obs_conf)]
            + [("castwright", s.get("id", ""), str(s.get("url", ""))) for s in cw_browsers(cw_conf)])


def spritewright_pages(obs_conf, cw_conf):
    return [f"{app}: {name}" for app, name, url in page_urls(obs_conf, cw_conf) if SPRITEWRIGHT.match(url)]


def listening(port):
    import socket
    with socket.socket() as s:
        s.settimeout(1)
        return s.connect_ex(("127.0.0.1", port)) == 0


def dead_pages_lines(obs_conf, cw_conf, up=listening):
    """A warning per local port that pages load from and nothing answers on. They
    aren't alike: OBS leaves such a page blank, and Castwright draws Chromium's error page.
    Spritewright's are left out, since the harness runs its own."""
    by_port = {}
    for app, name, url in page_urls(obs_conf, cw_conf):
        m = re.match(r"^http://(?:127\.0\.0\.1|localhost):(\d+)(?=[/?#]|$)", url)
        if m and not SPRITEWRIGHT.match(url):
            by_port.setdefault(int(m[1]), []).append(f"{app}: {name}")
    return [f"pages: WARNING: nothing answers on 127.0.0.1:{port}, so these don't load (OBS: blank, Castwright: an error page): {', '.join(names)}"
            for port, names in sorted(by_port.items()) if not up(port)]


def pages_lines(obs_conf, cw_conf):
    """What each app's config renders in Chromium, for env.txt and the report. Every browser
    page is its own renderer (15-55 MiB PSS on the bench), so two configs with different
    pages aren't a like-for-like memory or CPU comparison: the 12-18 run had OBS at 9 pages
    and Castwright at 11, after both live configs drifted."""
    o, c = obs_pages(obs_conf), cw_pages(cw_conf)
    def fmt(ps):
        return ", ".join(n if w is None or h is None else f"{n} {w}x{h}" for n, w, h in ps)
    lines = [f"pages: obs {len(o)}: {fmt(o)}", f"pages: castwright {len(c)}: {fmt(c)}"]
    if len(o) != len(c):
        lines.append(f"pages: WARNING: obs renders {len(o)} browser pages and castwright {len(c)}; "
                     "memory and CPU aren't like-for-like")
    return lines


# ---------------------------------------------------------------- sample

CLK = os.sysconf("SC_CLK_TCK")


def read(path, default=""):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return default


def tree(root, proc="/proc"):
    """`root` and every process descended from it, by the real parent links (the ppid in
    /proc/<pid>/stat), whatever session or process group they're in."""
    kids = {}
    for d in os.listdir(proc):
        if d.isdigit():
            st = read(f"{proc}/{d}/stat")
            if st:
                ppid = int(st.rsplit(")", 1)[1].split()[1])
                kids.setdefault(ppid, []).append(int(d))
    seen, todo = [], [int(root)]
    while todo:
        p = todo.pop()
        if p in seen:
            continue
        seen.append(p)
        todo.extend(kids.get(p, []))
    return seen


def proc_ticks(pid, proc="/proc"):
    st = read(f"{proc}/{pid}/stat")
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


def proc_group(pid, root, pp, proc="/proc"):
    """Which CPU group a process in the app's tree counts under:

    - the app's own process: `obs`, or `engine` for castwright-engine.
    - `source-<name>`: a source host, `castwright-engine source-host <name>`.
    - `browser-gpu`: a Castwright browser helper's GPU process. Its argv says
      --type=gpu-process, or (as mapped on the bench) it's the one child of the helper's
      --no-zygote-sandbox zygote and kept that zygote's argv.
    - `browser`: every other castwright-browser process, and every obs-browser-page (OBS's
      CEF children aren't split further).
    - `other`: anything else."""
    if pid == int(root):
        return "obs" if exe_name(pid, proc).startswith("obs") else "engine"
    args = cmdline(pid, proc)
    if "source-host" in args:
        i = args.index("source-host")
        return f"source-{args[i + 1]}" if i + 1 < len(args) else "source-?"
    exe = exe_name(pid, proc)
    # A sandboxed page's exe link often can't be read and its argv[0] is /proc/self/exe, so a
    # process that doesn't name itself counts as the browser helper it descends from.
    up = pp.get(pid)
    while exe not in RENDERER_EXES and up is not None and up != int(root):
        name = exe_name(up, proc)
        if name in RENDERER_EXES:
            exe = name
        up = pp.get(up)
    if exe == "castwright-browser":
        par = pp.get(pid)
        if (proc_type(pid, proc) == "gpu-process" or
                (par is not None and par != int(root) and "--no-zygote-sandbox" in cmdline(par, proc))):
            return "browser-gpu"
        return "browser"
    if exe == "obs-browser-page":
        return "browser"
    return "other"


def split_ticks(root, pids, proc="/proc"):
    """{pid: (group, utime + stime)} for the app's tree."""
    pp = ppid_map(proc)
    return {p: (proc_group(p, root, pp, proc), proc_ticks(p, proc)) for p in pids}


def split_cores(before, after, dt):
    """CPU per group in cores between two `split_ticks` readings. Per process, so one that
    exits drops out instead of pulling its group negative; one that's new counts from zero."""
    out = {}
    for p, (g, t) in after.items():
        d = t - before[p][1] if p in before else t
        out[g] = out.get(g, 0) + max(0, d)
    return {g: round(v / CLK / dt, 3) for g, v in sorted(out.items())}


def sample(root, out):
    root = int(root)
    ncpu = os.cpu_count()
    prev = None
    prev_split = {}
    with open(out, "a") as f:
        while os.path.exists(f"/proc/{root}"):
            t = time.time()
            pids = tree(root)
            split = split_ticks(root, pids)
            ticks = sum(t for _, t in split.values())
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
                    # CPU per process group, in cores (see proc_group)
                    "cpu_split": split_cores(prev_split, split, dt),
                }
                f.write(json.dumps(rec) + "\n")
                f.flush()
            prev, prev_split = cur, split
            time.sleep(max(0, 1 - (time.time() - t)))


# ---------------------------------------------------------------- faults

# The nftables table the Mevo fault adds. Its own table, so a leftover is easy to spot and
# removing it can't touch anything else.
NFT_TABLE = "obs_ab_fault"
FAULT_LEAD = 5  # seconds on the fault's scene before the fault
# CEF subprocess executables: OBS's obs-browser and Castwright's browser helper.
RENDERER_EXES = ("obs-browser-page", "castwright-browser")


def mevo_from(cw_conf):
    """(uri, latency_ms) of the Castwright config's SRT source, or None."""
    import tomllib
    srt = [x for x in tomllib.load(open(cw_conf, "rb")).get("source", []) if x.get("kind") == "srt"]
    return (srt[0]["uri"], srt[0].get("latency_ms", 500)) if srt else None


def mevo_addr(uri, resolve=True):
    """(IPv4 address, port) of an srt:// URI. Refuses anything that isn't a single IPv4 host."""
    u = urllib.parse.urlsplit(uri)
    host, port = u.hostname, u.port
    if not host or not port:
        raise Unsafe(f"can't tell the Mevo's host and port from its SRT URI ({u.scheme}://{host}:{port})")
    try:
        ip = ipaddress.IPv4Address(host)
    except ValueError:
        if not resolve:
            return host, port
        import socket
        ip = ipaddress.IPv4Address(socket.getaddrinfo(host, port, socket.AF_INET)[0][4][0])
    if ip.is_loopback or ip.is_unspecified:
        raise Unsafe(f"the Mevo's address {ip} isn't a camera on the network")
    return str(ip), int(port)


def nft(args, stdin=None):
    return subprocess.run(["sudo", "-n", "nft", *args], input=stdin, capture_output=True, text=True)


def nft_leftover():
    """True if the fault's table is still in the ruleset (a run that didn't clean up)."""
    return nft(["list", "table", "inet", NFT_TABLE]).returncode == 0


def nft_block(ip, port):
    ip, port = str(ipaddress.IPv4Address(ip)), int(port)
    if nft_leftover():
        raise Unsafe(f"nftables table inet {NFT_TABLE} is already there; remove it first "
                     f"(abtool.py mevo-unblock)")
    rules = (f"table inet {NFT_TABLE} {{\n"
             f"  chain out {{ type filter hook output priority -10; policy accept; "
             f"ip daddr {ip} udp dport {port} drop; }}\n"
             f"  chain in {{ type filter hook input priority -10; policy accept; "
             f"ip saddr {ip} udp sport {port} drop; }}\n}}\n")
    r = nft(["-f", "-"], stdin=rules)
    if r.returncode != 0:
        raise RuntimeError(f"nft refused the block: {r.stderr.strip()}")


def nft_unblock():
    """Remove the fault's table. True when it's gone (or was never there)."""
    if nft_leftover():
        nft(["delete", "table", "inet", NFT_TABLE])
    return not nft_leftover()


def cmdline(pid, proc="/proc"):
    """argv as a list. Chromium rewrites a zygote-forked child's title into one string
    ("…/obs-browser-page --type=renderer …"), so NULs and spaces both split."""
    return [a for a in re.split(r"[\0 ]+", read(f"{proc}/{pid}/cmdline")) if a]


def exe_name(pid, proc="/proc"):
    """The executable's name: the exe link when it can be read (a sandboxed renderer's often
    can't), otherwise argv[0]."""
    try:
        name = os.path.basename(os.readlink(f"{proc}/{pid}/exe"))
        name = name.removesuffix(" (deleted)")
        if name in RENDERER_EXES:
            return name
    except OSError:
        pass
    args = cmdline(pid, proc)
    return os.path.basename(args[0]) if args else "?"


def proc_type(pid, proc="/proc"):
    return next((a.split("=", 1)[1] for a in cmdline(pid, proc) if a.startswith("--type=")), None)


def ppid_map(proc="/proc"):
    out = {}
    for d in os.listdir(proc):
        if d.isdigit():
            st = read(f"{proc}/{d}/stat")
            if st:
                out[int(d)] = int(st.rsplit(")", 1)[1].split()[1])
    return out


def renderer_candidates(root, proc="/proc"):
    """{pid: what found it} for every Chromium renderer under the app, by parent links:

    - OBS: a process with --type=renderer whose executable is obs-browser-page (or
      castwright-browser).
    - Castwright: a direct child of a page zygote. That's a process with --type=zygote and
      without --no-zygote-sandbox, run from castwright-browser, whose parent is a helper's
      main process (castwright-browser with no --type). Its children keep its argv, so they
      say --type=zygote too; they're the pages. The other zygote, --no-zygote-sandbox, has
      one child, the GPU process, which is never a candidate. (Mapped on the bench's live
      engine, smoke run 3, 2026-12-10.)

    Never matched by name alone: everything here is in the app's tree first."""
    members = tree(root, proc)
    pp = ppid_map(proc)
    out = {}
    for p in members:
        if p == int(root):
            continue
        if proc_type(p, proc) == "renderer" and exe_name(p, proc) in RENDERER_EXES:
            out[p] = "--type=renderer"
    for z in members:
        args = cmdline(z, proc)
        h = pp.get(z)
        if (z != int(root) and proc_type(z, proc) == "zygote" and "--no-zygote-sandbox" not in args
                and exe_name(z, proc) == "castwright-browser" and h in members and h != int(root)
                and exe_name(h, proc) == "castwright-browser" and proc_type(h, proc) is None):
            for c in members:
                if pp.get(c) == z:
                    out.setdefault(c, f"child of page zygote {z} (helper {h})")
    return out


def renderers(root, proc="/proc"):
    return sorted(renderer_candidates(root, proc))


def busiest(cands, before, after):
    """The candidate that used the most CPU between two tick readings."""
    return max(cands, key=lambda p: after.get(p, 0) - before.get(p, 0))


def tree_summary(root, proc="/proc"):
    """What's in the app's tree, for when no renderer turns up: name and --type only."""
    out = {}
    for p in tree(root, proc):
        k = f"{exe_name(p, proc)}{'/' + proc_type(p, proc) if proc_type(p, proc) else ''}"
        out[k] = out.get(k, 0) + 1
    return out


async def kill_renderer(root):
    """SIGKILL the busiest renderer in the app's tree, as a page crash would."""
    found = renderer_candidates(root)
    cands = sorted(found)
    if not cands:
        return {"error": "no renderer subprocess in the app's tree", "tree": tree_summary(root)}
    t0 = {p: proc_ticks(p) for p in cands}
    await asyncio.sleep(1)
    t1 = {p: proc_ticks(p) for p in cands}
    pid = busiest(cands, t0, t1)
    if pid not in tree(int(root)):
        return {"error": f"renderer {pid} left the tree before the kill"}
    exe = exe_name(pid)
    cpu = round(100 * (t1[pid] - t0[pid]) / CLK, 1)
    os.kill(pid, signal.SIGKILL)
    return {"pid": pid, "exe": exe, "found_as": found[pid], "cpu_core_pct": cpu,
            "renderers_before": len(cands)}


def list_renderers(root, secs=1.0):
    """The read-only check: what the browser fault would pick from, and which one. Kills nothing."""
    found = renderer_candidates(root)
    print(f"app {root}: {len(found)} renderer candidate(s)")
    if not found:
        print("  the tree holds: " + json.dumps(tree_summary(root)))
        return
    t0 = {p: proc_ticks(p) for p in found}
    time.sleep(secs)
    t1 = {p: proc_ticks(p) for p in found}
    pick = busiest(list(found), t0, t1)
    for p in sorted(found):
        cpu = round(100 * (t1[p] - t0[p]) / CLK / secs, 1)
        print(f"  {'*' if p == pick else ' '} pid {p:>7}  {exe_name(p):<18} cpu {cpu:>5}%  "
              f"ppid {ppid_map().get(p, '?'):>7}  {found[p]}")
    print("  * = the busiest, the one the fault would kill")


def fault_schedule(duration, every=1800, spec="", block=30, mevo_scene="overhead-camera",
                   browser_scene="overhead-camera", observe=60, allow_mevo=False):
    """The faults both apps get, at the same offsets from the start of the measured window.
    `spec` is "at:kind,..." with at in seconds (or "25m"); otherwise one every `every` s while
    there's room to watch the recovery: a browser page each time, or with `allow_mevo`,
    alternating the Mevo and a browser page.

    The Mevo fault is off unless asked for: a 30 s silent drop of its SRT session locked the
    real camera up on the bench (2026-12-10) and it needed a reset."""
    def secs(x):
        x = x.strip()
        return float(x[:-1]) * 60 if x.endswith("m") else float(x)
    items = []
    if spec:
        for part in spec.split(","):
            at, kind = part.split(":")
            items.append((secs(at), kind.strip()))
    else:
        at, i = float(every), 0
        while every > 0 and at + block + observe + 30 <= duration:
            items.append((at, ("mevo", "browser")[i % 2] if allow_mevo else "browser"))
            at += every
            i += 1
    out = []
    for n, (at, kind) in enumerate(sorted(items), 1):
        if kind not in ("mevo", "browser"):
            sys.exit(f"schedule: unknown fault {kind!r} (mevo or browser)")
        if kind == "mevo" and not allow_mevo:
            raise Unsafe("the Mevo fault is off: it locked up the real camera. MEVO_FAULT=1 turns it on")
        out.append({"id": f"f{n}", "at": at, "kind": kind,
                    "scene": norm(mevo_scene if kind == "mevo" else browser_scene) or None,
                    "block_s": block if kind == "mevo" else 0, "observe_s": observe})
    return out


# App log lines worth keeping around a fault, with URL queries and RTMP paths cut (keys).
NOTICE = re.compile(r"(?i)(error|warn|fail|crash|lost|reconnect|disconnect|timeout|timed out|"
                    r"stall|renderer|terminat|killed|srt|eof|offline|restart)")


def redact(line):
    line = re.sub(r"(rtmps?://[^/\s]+/[^/\s]+)/\S+", r"\1/…", line)
    return re.sub(r"\?[^\s\"']+", "?…", line)


def log_excerpt(path, offset, limit=30):
    if not path or not os.path.exists(path):
        return []
    with open(path, "rb") as f:
        f.seek(offset)
        new = f.read(4 << 20).decode(errors="replace").splitlines()
    return [redact(l)[:240] for l in new if NOTICE.search(l)][:limit]


# ---------------------------------------------------------------- drive

async def drive(port, password, out, warmup, dwell, scenes, duration=None, cycles=None, dests=1,
                ports=None, aitum_config=None, cw_config=None, faults=None, app_pid=None,
                app_log=None, cw_api=None, mevo=None, aitum_delay=3.0, allow_mevo=False):
    import websockets

    long_mode = bool(duration or cycles)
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

        async def try_req(kind, data=None):
            try:
                return await req(kind, data)
            except RuntimeError:
                return None

        async def vendor(kind, data=None):
            r = await req("CallVendorRequest", {"vendorName": "aitum-multistream",
                                                "requestType": kind, "requestData": data or {}})
            return r.get("responseData", r) or {}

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
            if not server.startswith("rtmp://127.0.0.1:") or (ports and not loopback_ok(server, ports)):
                sys.exit(f"drive: refusing to start: stream server is {server!r}, not loopback")
        # The second destination's config, checked again right before going live.
        bad = (check_obs(os.path.dirname(os.path.dirname(os.path.dirname(aitum_config))), ports)
               if aitum_config else []) + (check_cw(cw_config, ports) if cw_config else [])
        if bad:
            sys.exit("drive: refusing to start: " + "; ".join(bad))

        # What the app itself says, for the fault windows.
        mevo_input = None
        if faults and mevo:
            for i in ((await try_req("GetInputList", {"inputKind": "ffmpeg_source"})) or {}).get("inputs", []):
                st = await try_req("GetInputSettings", {"inputName": i["inputName"]})
                if st and mevo[0] in str((st.get("inputSettings") or {}).get("input", "")):
                    mevo_input = i["inputName"]
                    break

        async def outputs():
            ol = await try_req("GetOutputList")
            return [{"name": o.get("outputName"), "active": o.get("outputActive")}
                    for o in (ol or {}).get("outputs", [])] if ol else None

        def cw_status():
            token = os.environ.get("CW_AB_API_TOKEN", "")
            r = urllib.request.Request(f"http://127.0.0.1:{int(cw_api)}/status",
                                       headers={"Authorization": f"Bearer {token}"})
            with urllib.request.urlopen(r, timeout=2) as f:
                units = json.load(f).get("units", {})
            return {k: v.get("state") for k, v in units.items()
                    if isinstance(v, dict) and v.get("state") != "live"}

        async def probe():
            p = {"stream": await try_req("GetStreamStatus"), "stats": await try_req("GetStats"),
                 "outputs": await outputs()}
            if app_pid:
                p["renderers"] = len(renderers(app_pid))
            if mevo_input:
                m = await try_req("GetMediaInputStatus", {"inputName": mevo_input})
                p["mevo_media"] = m and m.get("mediaState")
            if cw_api:
                try:
                    p["units_not_live"] = await asyncio.to_thread(cw_status)
                except Exception as e:  # noqa: BLE001 -- the API being down is itself a finding
                    p["units_not_live"] = {"(api)": type(e).__name__}
            return p

        def signature(p):
            s = p.get("stream") or {}
            return {"active": s.get("outputActive"), "reconnecting": s.get("outputReconnecting"),
                    "outputs": [o for o in (p.get("outputs") or []) if not o["active"]],
                    "renderers": p.get("renderers"), "mevo_media": p.get("mevo_media"),
                    "units_not_live": p.get("units_not_live")}

        async def observe(secs, t0, timeline, last):
            end = time.time() + secs
            while time.time() < end:
                await asyncio.sleep(min(2, max(0, end - time.time())))
                sig = signature(await probe())
                ch = {k: v for k, v in sig.items() if last.get(k) != v}
                if ch:
                    timeline.append({"dt": round(time.time() - t0, 1), **ch})
                    last.update(ch)
            return last

        async def scene(name, fault=None):
            await req("SetCurrentProgramScene", {"sceneName": name})
            note("scene", scene=norm(name), **({"fault": fault} if fault else {}))
            await asyncio.sleep(dwell)
            note("scene_end", scene=norm(name), stats=await req("GetStats"),
                 stream=await req("GetStreamStatus"))

        async def run_fault(f):
            name = have.get(f["scene"]) if f.get("scene") else None
            if name:
                await req("SetCurrentProgramScene", {"sceneName": name})
                note("scene", scene=norm(name), fault=f["id"])
            await asyncio.sleep(FAULT_LEAD)  # a steady picture before the fault
            before = await probe()
            off = os.path.getsize(app_log) if app_log and os.path.exists(app_log) else 0
            t0 = time.time()
            detail = {}
            timeline = []
            last = signature(before)
            blocked = False
            try:
                if f["kind"] == "mevo":
                    if not allow_mevo:
                        detail = {"error": "the Mevo fault is off (MEVO_FAULT=1 turns it on)"}
                    elif not mevo:
                        detail = {"error": "no Mevo address"}
                    else:
                        nft_block(*mevo)
                        blocked = True
                        detail = {"blocked": f"{mevo[0]} udp {mevo[1]}", "block_s": f["block_s"]}
                        note("fault_start", id=f["id"], kind=f["kind"], at=f["at"], **detail)
                        last = await observe(f["block_s"], t0, timeline, last)
                else:
                    detail = await kill_renderer(app_pid) if app_pid else {"error": "no app pid"}
            finally:
                if blocked and not nft_unblock():
                    note("fault_error", id=f["id"], error="the nftables block is still there")
                    raise RuntimeError("couldn't remove the Mevo block")
            if f["kind"] != "mevo" or "error" in detail:
                note("fault_start", id=f["id"], kind=f["kind"], at=f["at"], **detail)
                t0 = time.time()
            note("fault_end", id=f["id"], observe_s=f["observe_s"])
            await observe(f["observe_s"], t0, timeline, last)
            after = await probe()
            note("fault_observed", id=f["id"], kind=f["kind"], timeline=timeline, before=before,
                 after=after, log=log_excerpt(app_log, off))
            if name:
                note("scene_end", scene=norm(name), stats=await req("GetStats"),
                     stream=await req("GetStreamStatus"))

        dest2 = None
        await req("SetCurrentProgramScene", {"sceneName": plan[0]})
        await req("StartStream")
        note("start")
        t_start = time.time()
        try:
            if dests >= 2 and aitum_config:
                # OBS: Aitum Multistream rides on the main stream's encoder; start it the way
                # the bench's go-live did, a few seconds after the main stream.
                await asyncio.sleep(aitum_delay)
                got = await vendor("get_outputs")
                bad = dest_problems(got, ports, "aitum get_outputs")
                names = [o.get("name") for o in got.get("outputs", []) if o.get("name")]
                note("aitum_outputs", names=names)
                if bad or not names:
                    raise RuntimeError("Aitum: " + ("; ".join(bad) or "no outputs to start"))
                dest2 = names[0]
                await vendor("start_output", {"output": dest2, "name": dest2})
                note("dest2_start", output=dest2, skipped=names[1:])
                await asyncio.sleep(3)
                ol = await outputs() or []
                act = [o for o in ol if str(o["name"]).startswith("aitum_multi_output_")]
                note("dest2_active", outputs=act, ok=any(o["active"] for o in act))
            elif dests >= 2:
                await asyncio.sleep(3)
                note("dest2_active", outputs=await outputs())
            await asyncio.sleep(max(0, warmup - (time.time() - t_start)))
            note("measure", stats=await req("GetStats"))
            t_meas = time.time()
            if not long_mode:
                for name in plan:
                    await scene(name)
            else:
                pending = list(faults or [])
                cyc = 0
                done = lambda: (cycles and cyc >= cycles) or (duration and time.time() - t_meas >= duration)  # noqa: E731
                while not done():
                    for name in plan:
                        if duration and time.time() - t_meas >= duration:
                            break
                        while pending and time.time() - t_meas >= pending[0]["at"]:
                            await run_fault(pending.pop(0))
                        await scene(name)
                    cyc += 1
                    note("cycle", n=cyc, outputs=await outputs())
                for f in pending:
                    note("fault_skipped", id=f["id"], at=f["at"])
        finally:
            if dest2:
                try:
                    await vendor("stop_output", {"output": dest2, "name": dest2})
                    note("dest2_stop", output=dest2)
                except Exception as e:  # noqa: BLE001
                    note("dest2_stop", output=dest2, error=str(e)[:200])
            await req("StopStream")
            note("stop")


# ---------------------------------------------------------------- received

# A gap this long (two frame times at 30 fps, less jitter) means at least one frame never came.
LOST_GAP = 0.060


def lost(gap, nominal=30.0):
    return max(1, round(gap * nominal) - 1)


def received(rd, nominal=30.0, sub=None):
    """What reached the listener, over the measured window only (after the warm-up): video
    timestamps, plus repeated frames found by decoding (an app that lags can keep its
    timestamps even by sending the same picture again). `sub` is the second destination's
    folder; OBS starts that one (Aitum) a few seconds after the main stream."""
    d = os.path.join(rd, sub) if sub else rd
    flvs = sorted(glob.glob(os.path.join(d, "received*.flv")), key=os.path.getsize)
    if not flvs or os.path.getsize(flvs[-1]) == 0:
        return None
    flv = flvs[-1]
    ev = jl(os.path.join(rd, "drive.jsonl"))
    t_start = next((e["t"] for e in ev if e["ev"] == "start"), None)
    if sub:
        t_start = next((e["t"] for e in ev if e["ev"] == "dest2_start"), t_start)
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
            "frames_lost": sum(lost(g, nominal) for g in gaps if g >= LOST_GAP),
        })
    if lo is not None and len(ts) > 2:
        # Exact repeats: a frame whose decoded picture is identical to the one before it
        # (mpdecimate keeps a frame when any 8x8 block differs at all). On a camera scene the
        # picture always moves, so a repeat there is a frame the app didn't render anew.
        dec = subprocess.run(
            ["ffmpeg", "-hide_banner", "-nostats", "-threads", "2", "-i", flv, "-an",
             "-vf", "mpdecimate=hi=1:lo=1:frac=0", "-loglevel", "debug", "-f", "null", "-"],
            capture_output=True, text=True)
        marks = [(m.group(1), float(m.group(2))) for m in re.finditer(
            r"mpdecimate.* (keep|drop) pts:\S+ pts_time:([0-9.]+)", dec.stderr)]
        per = {}
        scene_ev = [e for e in ev if e["ev"] in ("scene", "scene_end")]
        windows, cur = [], None
        for e in scene_ev:
            if e["ev"] == "scene":
                cur = (e["scene"], e["t"])
            elif cur and e["scene"] == cur[0]:
                # skip the first 2 s after a switch: transitions and sources waking up
                windows.append((cur[0], first + (cur[1] + SCENE_SETTLE - t_start), first + (e["t"] - t_start)))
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
    json.dump(res, open(os.path.join(d, "received.json"), "w"), indent=1)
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
        **summarise_dest2(rd),
        **split_summary(smp),
    }


def summarise_dest2(rd):
    """The second destination's received numbers, when the round had one (DESTS=2)."""
    p = os.path.join(rd, "dest2", "received.json")
    if not os.path.exists(p):
        return {}
    rec = json.load(open(p))
    return {"d2_" + k: rec.get(v) for k, v in (
        ("recv_avg_fps", "avg_fps"), ("recv_worst_3s", "worst_3s_fps"), ("recv_gaps", "gaps_over_1_5x"),
        ("recv_longest_gap_ms", "longest_gap_ms"), ("recv_camera_repeats_pct", "camera_repeats_pct"))}


ROWS2 = [
    ("Destination 2: received fps (avg)", "d2_recv_avg_fps", "higher"),
    ("Destination 2: received fps (worst 3 s)", "d2_recv_worst_3s", "higher"),
    ("Destination 2: received gaps > 1.5 frames", "d2_recv_gaps", "lower"),
    ("Destination 2: longest gap (ms)", "d2_recv_longest_gap_ms", "lower"),
    ("Destination 2: exact repeated frames, camera scenes (%)", "d2_recv_camera_repeats_pct", "lower"),
]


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
    lines = [f"# OBS vs Castwright A/B: {os.path.basename(run.rstrip('/'))}", ""]
    env = read(os.path.join(run, "env.txt"))
    pages = [ln for ln in env.splitlines() if ln.startswith("pages: ")]
    if pages:
        lines += ["Browser pages in each config:", ""] + [f"- {ln[len('pages: '):]}" for ln in pages] + [""]
    if rounds:
        lines += ["Mean over rounds; each round's value in brackets.", "",
                  "| Metric | " + " | ".join(apps) + " |", "|---|" + "---|" * len(apps)]
    # Destination 2's rows only when a round had one: a one-destination report is unchanged.
    rows = ROWS + [r for r in ROWS2 if any(r[1] in x for v in rounds.values() for x in v)]
    for label, key, _ in rows if rounds else []:
        cells = []
        for a in apps:
            vals = [r.get(key) for r in rounds[a]]
            m = mean(vals)
            cells.append("—" if m is None else f"{m} ({', '.join('—' if v is None else str(v) for v in vals)})")
        lines.append(f"| {label} | " + " | ".join(cells) + " |")
    lines += long_report(run)
    lines += split_report(run)
    text = "\n".join(lines) + "\n"
    open(os.path.join(run, "report.md"), "w").write(text)
    print(text)


# ---------------------------------------------------------------- CPU by process

SPLIT_HEAD = ("engine", "obs")
SPLIT_TAIL = ("browser-gpu", "browser", "other")


def group_order(groups):
    """The app's own process first, then its source hosts, then the browser, then the rest."""
    head = [g for g in SPLIT_HEAD if g in groups]
    src = sorted(g for g in groups if g.startswith("source-"))
    tail = [g for g in SPLIT_TAIL if g in groups]
    return head + src + sorted(set(groups) - set(head) - set(src) - set(tail)) + tail


def split_mean(smp):
    """Mean cores per group over the samples that carry a split. A group missing from a sample
    had no process then, so it counts as 0."""
    splits = [s["cpu_split"] for s in smp if s.get("cpu_split") is not None]
    if not splits:
        return None
    groups = group_order({g for x in splits for g in x})
    return {g: round(statistics.fmean(x.get(g, 0) for x in splits), 3) for g in groups}


def split_summary(smp):
    """summary.json's per-group totals over the measured window; nothing for a run sampled
    before the split existed, so its summary stays as it was."""
    m = split_mean(smp)
    return {"cpu_split_cores": m} if m else {}


def scene_windows(ev, settle=SCENE_SETTLE):
    """(scene, from, to) for every scene visit, from `settle` s after the switch to its end.
    A fault's scene is left out."""
    out, cur = [], None
    for e in ev:
        if e["ev"] == "scene":
            cur = None if e.get("fault") else (e["scene"], e["t"])
        elif e["ev"] == "scene_end" and cur and e["scene"] == cur[0]:
            out.append((cur[0], cur[1] + settle, e["t"]))
            cur = None
    return out


def split_by_scene(rds):
    """{scene: [samples]} over every round in `rds`, scenes in the order first visited, plus
    "" for every scene together."""
    per = {"": []}
    for rd in rds:
        smp = sorted((s for s in jl(os.path.join(rd, "samples.jsonl")) if s.get("cpu_split") is not None),
                     key=lambda s: s["t"])
        ts = [s["t"] for s in smp]
        for name, a, b in scene_windows(jl(os.path.join(rd, "drive.jsonl"))):
            got = smp[bisect.bisect_left(ts, a):bisect.bisect_right(ts, b)]
            per.setdefault(name, []).extend(got)
            per[""].extend(got)
    return per


def split_report(run):
    """Mean cores per process group, per scene, for each app. Empty for runs sampled before
    the split existed."""
    rounds = {}
    for rd in sorted(glob.glob(os.path.join(run, "*-r[0-9]*"))):
        rounds.setdefault(os.path.basename(rd).rsplit("-r", 1)[0], []).append(rd)
    for rd in sorted(glob.glob(os.path.join(run, "*-long"))):
        rounds.setdefault(os.path.basename(rd)[:-len("-long")] + ", long run", []).append(rd)
    order = [a for a in ("obs", "castwright") if a in rounds] + sorted(
        a for a in rounds if a not in ("obs", "castwright"))
    L = []
    for app in order:
        per = split_by_scene(rounds[app])
        if not per[""]:
            continue
        if not L:
            L = ["", "## CPU by process", "",
                 f"Mean cores per process group, every round together, leaving out the first "
                 f"{SCENE_SETTLE} s after each switch and any fault's scene. `engine` is "
                 "castwright-engine itself, `source-<name>` its source hosts, `browser-gpu` the "
                 "browser helpers' GPU processes and `browser` the rest of them. OBS's `browser` "
                 "is every obs-browser-page. `other` is anything else in the app's tree."]
        groups = list(split_mean(per[""]))
        L += ["", f"### {app}", "",
              "| Scene | " + " | ".join(groups) + " | Total |", "|---|" + "---|" * (len(groups) + 1)]
        for name in [n for n in per if n] + [""]:
            m = split_mean(per[name])
            if not m:
                continue
            vals = [m.get(g, 0) for g in groups]
            L.append(f"| {name or 'All scenes'} | " + " | ".join(f"{v:.2f}" for v in vals)
                     + f" | {sum(vals):.2f} |")
    return L


# ---------------------------------------------------------------- long run

WINDOW = 600  # the long run's time series: 10-minute windows
# The measured window ends this long before the driver's last event, so the stop never counts.
# Received frames sit on the wall clock by their timestamps from the driver's "start", but the
# first frame reaches the listener later than that (0.3-2 s on the bench), so every frame maps
# that much early, and the last ones land just short of the stop. Counted to the stop, that
# shortfall read as a 0.3-2 s outage at the end of every run (smoke run 2, 2026-12-10).
TAIL = 5
EDGE = 300    # memory at the start and the end: the first and last 5 minutes


def parse_framecrc(path):
    """Video timestamps (s) from an ffmpeg framecrc file, stream 0 only."""
    tb, pts = None, []
    with open(path) as f:
        for line in f:
            if line.startswith("#tb 0:"):
                num, den = line.split(":", 1)[1].strip().split("/")
                tb = int(num) / int(den)
            elif line[:1].isdigit():
                p = line.split(",")
                if p[0].strip() == "0" and len(p) > 2:
                    pts.append(int(p[2]))
    return sorted(x * tb for x in pts) if tb else []


def timeline(rd, sub=None):
    """Every frame one destination received, on the wall clock, merged across connections,
    and the ones that repeated the picture before them. The long run's listener writes
    pkts-<n>.txt (every video packet) and kept-<n>.txt (what mpdecimate kept) per connection
    as it goes, so no video has to stay on disk. The first connection lines up with the
    driver's start (OBS's second destination: Aitum's start). A reconnection goes by the time
    the listener saw its output open (conns.log), less the delay the first connection showed
    between the app starting and that (ffmpeg probes the stream first, a second or two)."""
    d = os.path.join(rd, sub) if sub else rd
    ev = jl(os.path.join(rd, "drive.jsonl"))
    anchor = next((e["t"] for e in ev if e["ev"] == "start"), None)
    if sub:
        anchor = next((e["t"] for e in ev if e["ev"] == "dest2_start"), anchor)
    conns = {}
    for line in read(os.path.join(d, "conns.log")).splitlines():
        parts = line.split()
        if len(parts) == 2:
            conns[int(parts[0])] = float(parts[1])
    frames, reps, known, nconn, delay = [], [], True, 0, 0.0
    files = sorted(glob.glob(os.path.join(d, "pkts-*.txt")),
                   key=lambda f: int(re.search(r"pkts-(\d+)", f).group(1)))
    for f in files:
        n = int(re.search(r"pkts-(\d+)", f).group(1))
        pk = parse_framecrc(f)
        if not pk:
            continue
        if nconn == 0:
            w0 = anchor
            if anchor is not None and n in conns:
                delay = max(0.0, conns[n] - anchor)
        else:
            w0 = conns[n] - delay if n in conns else None
        if w0 is None:
            continue
        nconn += 1
        kf = os.path.join(d, f"kept-{n}.txt")
        kept = parse_framecrc(kf) if os.path.exists(kf) else None
        if not kept:
            known = False
        j = 0
        for p in pk:
            w = w0 + p - pk[0]
            frames.append(w)
            if kept:
                while j < len(kept) and kept[j] < p - 0.005:
                    j += 1
                if not (j < len(kept) and abs(kept[j] - p) <= 0.005):
                    reps.append(w)
    frames.sort()
    reps.sort()
    return {"frames": frames, "repeats": reps if known and frames else None, "connections": nconn}


def count_in(xs, a, b):
    return bisect.bisect_left(xs, b) - bisect.bisect_left(xs, a)


def gap_list(frames, t_end, nominal=30.0, more_after=False):
    """(start, length) of every gap over 1.5 frame times, plus a stream that never came back:
    no frame at all after the last one before `t_end` (`more_after` says there was one)."""
    g = [(a, b - a) for a, b in zip(frames, frames[1:]) if b - a > 1.5 / nominal]
    if frames and t_end and not more_after and t_end - frames[-1] >= LOST_GAP:
        g.append((frames[-1], t_end - frames[-1]))
    return g


def worst_3s(frames, a, b):
    worst, s = None, a
    while s + 3 <= b:
        fps = count_in(frames, s, s + 3) / 3
        worst = fps if worst is None else min(worst, fps)
        s += 1.0
    return round(worst, 2) if worst is not None else None


def cam_repeats(tl, cams, a=-1e18, b=1e18):
    """(repeats, frames) on camera scenes between a and b."""
    if tl["repeats"] is None:
        return None
    k = r = 0
    for c0, c1 in cams:
        lo, hi = max(a, c0), min(b, c1)
        if hi > lo:
            k += count_in(tl["frames"], lo, hi)
            r += count_in(tl["repeats"], lo, hi)
    return r, k


def ratio(rk):
    return round(100 * rk[0] / rk[1], 2) if rk and rk[1] else None


def slope_per_hour(pts):
    pts = [(t, v) for t, v in pts if v is not None]
    if len(pts) < 10:
        return None
    mt = statistics.fmean(t for t, _ in pts)
    mv = statistics.fmean(v for _, v in pts)
    den = sum((t - mt) ** 2 for t, _ in pts)
    return round(3600 * sum((t - mt) * (v - mv) for t, v in pts) / den, 1) if den else None


def long_summary(rd):
    ev = jl(os.path.join(rd, "drive.jsonl"))
    t_meas = next((e["t"] for e in ev if e["ev"] == "measure"), None)
    t_last = next((e["t"] for e in reversed(ev) if e["ev"] in ("scene_end", "cycle")), None)
    t_stop = next((e["t"] for e in reversed(ev) if e["ev"] == "stop"), None)
    if not t_meas or not t_last:
        return None
    t_end = t_last - TAIL
    smp = [s for s in jl(os.path.join(rd, "samples.jsonl")) if t_meas <= s["t"] <= t_end]
    # camera scenes outside the fault windows: steady state
    cams, cur = [], None
    for e in ev:
        if e["ev"] == "scene":
            cur = None if e.get("fault") else (e["scene"], e["t"])
        elif e["ev"] == "scene_end" and cur and e["scene"] == cur[0]:
            if cur[0] in CAMERA_SCENES:
                cams.append((cur[1] + SCENE_SETTLE, e["t"]))
            cur = None
    fstart = {e["id"]: e for e in ev if e["ev"] == "fault_start"}
    fend = {e["id"]: e for e in ev if e["ev"] == "fault_end"}
    fobs = {e["id"]: e for e in ev if e["ev"] == "fault_observed"}
    fwins = []
    for fid, e in fstart.items():
        fe = fend.get(fid, e)
        fwins.append((fid, e, fe["t"], fe["t"] + (fe.get("observe_s") or 60)))

    def outside(s):
        return not any(f[1]["t"] - 5 <= s < f[3] for f in fwins)

    dests = {}
    for n, sub in ((1, None), (2, "dest2")):
        if sub and not os.path.isdir(os.path.join(rd, sub)):
            continue
        tl = timeline(rd, sub)
        more_after = bool(tl["frames"]) and tl["frames"][-1] > t_end
        fr = tl["frames"] = [w for w in tl["frames"] if t_meas <= w <= t_end]
        if tl["repeats"] is not None:
            tl["repeats"] = [w for w in tl["repeats"] if t_meas <= w <= t_end]
        gaps = gap_list(fr, t_end, more_after=more_after)
        steady = [(s, g) for s, g in gaps if outside(s)]
        span = (fr[-1] - fr[0]) if len(fr) > 1 else 0
        dests[n] = {
            "tl": tl, "gaps": gaps,
            "frames": len(fr),
            "avg_fps": round((len(fr) - 1) / span, 2) if span else None,
            "worst_3s_fps": worst_3s(fr, t_meas, t_end),
            "gaps_over_1_5x": len(gaps),
            "frames_lost": sum(lost(g) for _, g in gaps if g >= LOST_GAP),
            "frames_lost_steady": sum(lost(g) for _, g in steady if g >= LOST_GAP),
            "longest_gap_ms_steady": round(max((g for _, g in steady), default=0) * 1000, 1),
            "longest_gap_ms": round(max((g for _, g in gaps), default=0) * 1000, 1),
            "camera_repeats_pct": ratio(cam_repeats(tl, cams)),
            "connections": tl["connections"],
        }

    windows = []
    t = t_meas
    while t < t_end - 1:
        b = min(t + WINDOW, t_end)
        ws = [s for s in smp if t <= s["t"] < b]
        w = {"from_s": round(t - t_meas), "to_s": round(b - t_meas),
             "app_cpu_core_pct": mean([s.get("cpu_core_pct") for s in ws]),
             "sys_cpu_pct": mean([s.get("sys_cpu_pct") for s in ws]),
             "pss_mib": mean([s.get("pss_mib") for s in ws])}
        for n, d in dests.items():
            w[f"lost_{n}"] = sum(lost(g) for s, g in d["gaps"] if t <= s < b and g >= LOST_GAP)
            w[f"cam_rep_{n}"] = ratio(cam_repeats(d["tl"], cams, t, b))
        windows.append(w)
        t = b
    worst = max(windows, key=lambda w: (sum(w.get(f"lost_{n}", 0) for n in dests),
                                        w.get("cam_rep_1") or 0), default=None)

    def edge(k, first):
        lo, hi = (t_meas, t_meas + EDGE) if first else (t_end - EDGE, t_end)
        return mean([s.get(k) for s in smp if lo <= s["t"] <= hi])

    mem = {k: {"start": edge(k, True), "end": edge(k, False),
               "per_hour": slope_per_hour([(s["t"], s.get(k)) for s in smp])}
           for k in ("pss_mib", "vram_mib", "gtt_mib")}

    faults = []
    for fid, e, end, obs_end in sorted(fwins, key=lambda f: f[1]["t"]):
        f = {"id": fid, "kind": e.get("kind"), "at_s": round(e["t"] - t_meas),
             "detail": {k: v for k, v in e.items() if k not in ("t", "ev", "id", "kind", "at")}}
        for n, d in dests.items():
            gw = [(s, g) for s, g in d["gaps"] if e["t"] - 1 <= s < obs_end]
            big = [(s, g) for s, g in gw if g >= LOST_GAP]
            f[f"lost_{n}"] = sum(lost(g) for _, g in big)
            f[f"longest_gap_ms_{n}"] = round(max((g for _, g in gw), default=0) * 1000, 1)
            f[f"flowing_again_s_{n}"] = round(max((s + g - e["t"] for s, g in big), default=0), 1)
        tl = dests.get(1, {}).get("tl")
        if tl and tl["repeats"] is not None and e.get("kind") == "mevo":
            f["frozen_pct"] = ratio((count_in(tl["repeats"], e["t"], end), count_in(tl["frames"], e["t"], end)))
            back = None
            for s in range(0, int(obs_end - end)):
                k = count_in(tl["frames"], end + s, end + s + 1)
                r = count_in(tl["repeats"], end + s, end + s + 1)
                if k and r / k < 0.5:
                    back = s
                    break
            f["picture_back_s"] = back
        o = fobs.get(fid, {})
        f["noticed"] = noticed(o)
        faults.append(f)

    first = next((e.get("stats") for e in ev if e["ev"] == "measure"), {}) or {}
    last = next((e.get("stats") for e in reversed(ev) if e["ev"] == "scene_end"), {}) or {}
    d2 = next((e for e in ev if e["ev"] == "dest2_active"), None)
    cyc = [e for e in ev if e["ev"] == "cycle"]
    if d2 and d2.get("outputs") is not None:
        prefix = "aitum_multi_output_" if any(e["ev"] == "dest2_start" for e in ev) else ""
        checks = [all(o["active"] for o in (c.get("outputs") or []) if str(o["name"]).startswith(prefix))
                  for c in cyc if c.get("outputs") is not None]
        dest2 = {"outputs": [o["name"] for o in (d2.get("outputs") or [])
                             if str(o["name"]).startswith(prefix)],
                 "active_at_start": d2.get("ok", all(o["active"] for o in d2.get("outputs") or [])),
                 "active_checks": f"{sum(checks)}/{len(checks)}"}
    else:
        dest2 = None
    return {
        "hours": round((t_end - t_meas) / 3600, 2), "cycles": len(cyc), "samples": len(smp),
        "measured_to_s": round(t_end - t_meas), "stop_at_s": round(t_stop - t_meas) if t_stop else None,
        "dest2": dest2,
        "dests": {n: {k: v for k, v in d.items() if k not in ("tl", "gaps")} for n, d in dests.items()},
        "app_cpu_core_pct": mean([s.get("cpu_core_pct") for s in smp]),
        **split_summary(smp),
        "sys_cpu_pct": mean([s.get("sys_cpu_pct") for s in smp]),
        "memory": mem, "windows": windows, "worst_window": worst, "faults": faults,
        "faults_skipped": [e["id"] for e in ev if e["ev"] == "fault_skipped"],
        "render_skipped": (last.get("renderSkippedFrames", 0) - first["renderSkippedFrames"])
        if "renderSkippedFrames" in first else None,
        "output_skipped": (last.get("outputSkippedFrames", 0) - first["outputSkippedFrames"])
        if "outputSkippedFrames" in first else None,
    }


def noticed(o):
    """What the app's own stats and logs showed in a fault window, in a few words."""
    if not o:
        return "—"
    seen = []
    for step in o.get("timeline", []):
        for k, v in step.items():
            if k == "dt":
                continue
            if k == "renderers":
                seen.append(f"renderers {v} at +{step['dt']}s")
            elif k == "reconnecting" and v:
                seen.append(f"reconnecting at +{step['dt']}s")
            elif k == "active" and v is False:
                seen.append(f"stream inactive at +{step['dt']}s")
            elif k == "outputs" and v:
                seen.append(f"{len(v)} output(s) down at +{step['dt']}s")
            elif k == "mevo_media":
                seen.append(f"Mevo {str(v).replace('OBS_MEDIA_STATE_', '').lower()} at +{step['dt']}s")
            elif k == "units_not_live" and v:
                seen.append(f"{', '.join(f'{u} {s}' for u, s in sorted(v.items()))} at +{step['dt']}s")
    b, a = (o.get("before") or {}).get("stats") or {}, (o.get("after") or {}).get("stats") or {}
    for k, label in (("renderSkippedFrames", "render skipped"), ("outputSkippedFrames", "output skipped")):
        if k in a and k in b and a[k] - b[k] > 0:
            seen.append(f"{label} +{a[k] - b[k]}")
    if o.get("log"):
        seen.append(f"{len(o['log'])} log line(s)")
    return "; ".join(dict.fromkeys(seen)) or "nothing"


def fmt(v):
    return "—" if v is None else str(v)


def hms(s):
    s = int(s)
    return f"{s // 3600}:{s // 60 % 60:02}:{s % 60:02}"


def long_report(run):
    runs = {}
    for rd in sorted(glob.glob(os.path.join(run, "*-long"))):
        s = long_summary(rd)
        if s:
            runs[os.path.basename(rd)[:-len("-long")]] = s
    if not runs:
        return []
    json.dump(runs, open(os.path.join(run, "summary-long.json"), "w"), indent=1)
    apps = [a for a in ("obs", "castwright") if a in runs] + sorted(
        a for a in runs if a not in ("obs", "castwright"))
    nd = max(len(r["dests"]) for r in runs.values())
    L = ["", "## Long run", "",
         "Each app ran alone for the whole duration. Frames lost count gaps of 60 ms or more; "
         "fault windows run from each fault to 60 s after it ended.", "",
         "| Metric | " + " | ".join(apps) + " |", "|---|" + "---|" * len(apps)]

    def row(label, f):
        L.append(f"| {label} | " + " | ".join(fmt(f(runs[a])) for a in apps) + " |")

    row("Hours measured", lambda r: r["hours"])
    row(f"Measured window (ends {TAIL} s before the last scene)", lambda r: f"0:00:00–{hms(r['measured_to_s'])}")
    row("Stream stopped at", lambda r: r["stop_at_s"] is not None and hms(r["stop_at_s"]) or None)
    row("Cycles of the scene list", lambda r: r["cycles"])
    for n in range(1, nd + 1):
        g = lambda r, k, n=n: r["dests"].get(n, {}).get(k)  # noqa: E731
        row(f"Destination {n}: received fps (avg)", lambda r, g=g: g(r, "avg_fps"))
        row(f"Destination {n}: received fps (worst 3 s)", lambda r, g=g: g(r, "worst_3s_fps"))
        row(f"Destination {n}: frames lost, whole run", lambda r, g=g: g(r, "frames_lost"))
        row(f"Destination {n}: frames lost outside fault windows", lambda r, g=g: g(r, "frames_lost_steady"))
        row(f"Destination {n}: longest gap outside fault windows (ms)", lambda r, g=g: g(r, "longest_gap_ms_steady"))
        row(f"Destination {n}: exact repeats, camera scenes (%)", lambda r, g=g: g(r, "camera_repeats_pct"))
        row(f"Destination {n}: connections", lambda r, g=g: g(r, "connections"))
    row("Second destination active (cycle checks)", lambda r: r["dest2"] and r["dest2"]["active_checks"])
    row("App CPU, % of one core (mean)", lambda r: r["app_cpu_core_pct"])
    row("System CPU, % of all cores", lambda r: r["sys_cpu_pct"])
    for k, label in (("pss_mib", "PSS"), ("vram_mib", "VRAM"), ("gtt_mib", "GTT")):
        row(f"{label} MiB, start → end", lambda r, k=k: f"{fmt(r['memory'][k]['start'])} → {fmt(r['memory'][k]['end'])}")
        row(f"{label} MiB per hour (slope)", lambda r, k=k: r["memory"][k]["per_hour"])
    row("Worst 10-minute window", lambda r: r["worst_window"] and (
        f"{hms(r['worst_window']['from_s'])}: " + ", ".join(
            f"{r['worst_window'].get(f'lost_{n}', 0)} lost (dest {n})" for n in r["dests"])))
    row("Self-reported render skipped", lambda r: r["render_skipped"])
    row("Self-reported output skipped", lambda r: r["output_skipped"])
    row("Frames lost in fault windows (all destinations)", lambda r: sum(
        f.get(f"lost_{n}", 0) for f in r["faults"] for n in r["dests"]) if r["faults"] else None)

    for a in apps:
        r = runs[a]
        L += ["", f"### {a}: every 10 minutes", ""]
        if r["dest2"]:
            L.append(f"Second destination: {', '.join(r['dest2']['outputs']) or '—'}, active at start: "
                     f"{'yes' if r['dest2']['active_at_start'] else 'no'}, active at "
                     f"{r['dest2']['active_checks']} cycle checks.")
            L.append("")
        dn = sorted(r["dests"])
        L.append("| Window | App CPU % of a core | System CPU % | PSS MiB | "
                 + " | ".join(f"Lost (dest {n})" for n in dn) + " | "
                 + " | ".join(f"Camera repeats % (dest {n})" for n in dn) + " |")
        L.append("|---|---|---|---|" + "---|" * (2 * len(dn)))
        for w in r["windows"]:
            L.append(f"| {hms(w['from_s'])}–{hms(w['to_s'])} | {fmt(w['app_cpu_core_pct'])} | "
                     f"{fmt(w['sys_cpu_pct'])} | {fmt(w['pss_mib'])} | "
                     + " | ".join(fmt(w.get(f"lost_{n}")) for n in dn) + " | "
                     + " | ".join(fmt(w.get(f"cam_rep_{n}")) for n in dn) + " |")
        if r["faults"] or r["faults_skipped"]:
            L += ["", f"### {a}: faults", "",
                  "| Fault | At | What | " + " | ".join(f"Lost (dest {n})" for n in dn) + " | "
                  + " | ".join(f"Longest gap ms (dest {n})" for n in dn)
                  + " | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |",
                  "|---|---|---|" + "---|" * (2 * len(dn)) + "---|---|---|"]
            for f in r["faults"]:
                what = f["kind"]
                det = f["detail"]
                if "error" in det:
                    what += f" (failed: {det['error']})"
                elif f["kind"] == "mevo":
                    what += f" blocked {det.get('block_s', '?')} s"
                else:
                    what += f" ({det.get('exe', '?')} renderer, 1 of {det.get('renderers_before', '?')})"
                pb = f.get("picture_back_s", "n/a") if f["kind"] == "mevo" else "n/a"
                if f["kind"] == "mevo" and pb is None:
                    pb = "not within 60"
                L.append(f"| {f['id']} | {hms(f['at_s'])} | {what} | "
                         + " | ".join(fmt(f.get(f"lost_{n}")) for n in dn) + " | "
                         + " | ".join(fmt(f.get(f"longest_gap_ms_{n}")) for n in dn) + " | "
                         + " / ".join(fmt(f.get(f"flowing_again_s_{n}")) for n in dn)
                         + f" | {pb} | {f['noticed']} |")
            if r["faults_skipped"]:
                L.append("")
                L.append(f"Skipped (the run ended first): {', '.join(r['faults_skipped'])}.")
    return L


# ---------------------------------------------------------------- main

def plan(a):
    """The dry run: what a run would do, from the prepared scratch configs. Starts nothing."""
    ports = {int(x) for x in a.ports.split(",")}
    nscenes = len([x for x in a.scenes.split(",") if x])
    long_mode = bool(a.hours or a.cycles)
    per = (a.hours * 3600 if a.hours else a.cycles * nscenes * a.dwell) if long_mode else nscenes * a.dwell
    faults = json.load(open(a.faults)) if a.faults else []
    apps = a.order.split()
    rounds = 1 if long_mode else a.rounds
    P = print
    P("obs-ab plan (dry run: no apps started, no listeners, no network, no sudo)")
    P(f"  mode: {'long' if long_mode else 'short rounds'}; order: {a.order}; rounds per app: {rounds}")
    P(f"  per app: {a.warmup:g} s warm-up, then {per / 3600:.2f} h measured"
      + (f" ({a.cycles} cycles)" if a.cycles else "") + f", {nscenes} scenes at {a.dwell:g} s each")
    P("  listeners (ffmpeg -listen on 127.0.0.1, relisten after every connection):")
    for n, (port, path) in enumerate(((a.port1, "ab/ab"), (a.port2, "ab/ab2"))[:a.dests], 1):
        how = ("timestamps + mpdecimate written as they arrive (pkts-/kept-<n>.txt)"
               if long_mode and a.repeats else "timestamps written as they arrive" if long_mode
               else "recorded to received-<n>.flv, analysed after the round")
        if long_mode and a.keep_video:
            how += f"; video kept in {a.segment}-s segments"
        P(f"    destination {n}: rtmp://127.0.0.1:{port}/{path}  ({how})")
    bad = []
    if a.obs and "obs" in apps:
        P("  obs (scratch config):")
        for svc in sorted(glob.glob(os.path.join(a.obs, "basic", "profiles", "*", "service.json"))):
            st = json.load(open(svc)).get("settings", {})
            P(f"    profile {os.path.basename(os.path.dirname(svc))}: {st.get('server')} (key: test key)")
        ait = os.path.join(a.obs, "plugin_config", "aitum-multistream", "config.json")
        if os.path.exists(ait):
            for prof, o in aitum_outputs(json.load(open(ait))):
                P(f"    aitum {prof} / {o.get('name', '?')}: {o.get('stream_server')} (key: test key; "
                  f"audio {o.get('audio_encoder', '?')} {o.get('audio_bitrate', '?')})")
        else:
            P("    aitum: none (removed)")
        bad += check_obs(a.obs, ports)
    if a.cw and any(x.startswith("castwright") for x in apps):
        import tomllib
        cfg = tomllib.load(open(a.cw, "rb"))
        P("  castwright (scratch config, CASTWRIGHT_PLATFORMS=off, keyring castwright-test):")
        for o in cfg.get("output", []):
            P(f"    output {o.get('id')}: {o.get('url')} ({o.get('stream_key_ref')})")
        P(f"    relay: {'yes' if 'relay' in cfg else 'none'}; auto_switch: {'yes' if 'auto_switch' in cfg else 'none'}")
        bad += check_cw(a.cw, ports)
    if faults:
        P(f"  faults ({len(faults)}, offsets from the start of the measured window, same for every app):")
        for f in faults:
            what = (f"block {a.mevo or 'the Mevo'} udp both ways for {f['block_s']:g} s (sudo nft, table inet {NFT_TABLE})"
                    if f["kind"] == "mevo" else "SIGKILL the busiest --type=renderer in the app's process tree")
            P(f"    {f['id']} at +{hms(f['at'])}: {what}; scene {f['scene'] or '(as cycling)'}; watch {f['observe_s']:g} s")
    else:
        P("  faults: none")
    per_app = 25 + a.warmup + per + 15 + (len(faults) * 5 if a.cycles else 0)
    P(f"  bench time: about {hms(per_app * rounds * len(apps))} ({len(apps)} app(s))")
    text = a.dests * 2 * 45 * 30 * per * len(apps) * rounds
    vid = a.dests * 4.8e6 / 8 * per * len(apps) * rounds
    if long_mode and not a.keep_video:
        P(f"  disk: about {text / 1e6:.0f} MB of timestamps; no video kept (KEEP_VIDEO=1 would be {vid / 1e9:.1f} GB)")
    else:
        P(f"  disk: about {vid / 1e9:.1f} GB of video while it runs"
          + ("" if a.keep_video else ", deleted after each round's analysis"))
    if bad:
        P("  REFUSED: " + "; ".join(bad))
        sys.exit(1)
    P("  safety checks on the scratch configs: ok")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prep-obs"); [p.add_argument(x) for x in ("src", "dst", "server", "port", "password")]
    p.add_argument("--mevo-from", help="a Castwright config: give OBS its srt source's uri and latency")
    p.add_argument("--aitum-server", help="keep Aitum Multistream, every output pointed here")
    p.add_argument("--aitum-key", default="ab2")
    p.add_argument("--spritewright", type=int, help="the port of the harness's own Spritewright")
    p = sub.add_parser("prep-cw"); [p.add_argument(x) for x in ("src", "dst", "url")]
    p.add_argument("--url2", help="a second loopback output (id ab2)")
    p.add_argument("--overlays", type=int, help="the test engine's API port: native alert + poll pages")
    p.add_argument("--spritewright", type=int, help="the port of the harness's own Spritewright")
    p = sub.add_parser("spritewright", help="read-only: the Spritewright pages in either config")
    p.add_argument("obs_conf"); p.add_argument("cw_conf")
    p = sub.add_parser("check"); p.add_argument("--obs"); p.add_argument("--cw"); p.add_argument("--ports", required=True)
    p = sub.add_parser("pages", help="read-only: each config's browser pages")
    p.add_argument("obs_conf"); p.add_argument("cw_conf")
    p = sub.add_parser("schedule"); p.add_argument("duration", type=float)
    p.add_argument("--every", type=float, default=1800); p.add_argument("--plan", default="")
    p.add_argument("--block", type=float, default=30); p.add_argument("--observe", type=float, default=60)
    p.add_argument("--mevo-scene", default="overhead-camera"); p.add_argument("--browser-scene", default="overhead-camera")
    p.add_argument("--allow-mevo", action="store_true", help="allow the Mevo fault (MEVO_FAULT=1)")
    p = sub.add_parser("plan")
    for x, t, d in (("--obs", str, None), ("--cw", str, None), ("--ports", str, None), ("--order", str, "obs castwright"),
                    ("--dests", int, 1), ("--port1", int, 19350), ("--port2", int, 19351), ("--hours", float, 0),
                    ("--cycles", int, 0), ("--rounds", int, 2), ("--warmup", float, 30), ("--dwell", float, 30),
                    ("--scenes", str, ",".join(DEFAULT_SCENES)), ("--faults", str, None), ("--mevo", str, None),
                    ("--keep-video", int, 0), ("--repeats", int, 1), ("--segment", int, 600)):
        p.add_argument(x, type=t, default=d)
    p = sub.add_parser("mevo-addr"); p.add_argument("cw_conf"); p.add_argument("--no-resolve", action="store_true")
    p = sub.add_parser("mevo-check")
    p = sub.add_parser("mevo-block"); p.add_argument("ip"); p.add_argument("port", type=int)
    p = sub.add_parser("mevo-unblock")
    p = sub.add_parser("renderers", help="read-only: list the renderer candidates under an app PID")
    p.add_argument("pid", type=int); p.add_argument("--secs", type=float, default=1.0)
    p = sub.add_parser("sample"); [p.add_argument(x) for x in ("root", "out")]
    p = sub.add_parser("drive"); [p.add_argument(x) for x in ("port", "password", "out")]
    p.add_argument("--warmup", type=float, default=30)
    p.add_argument("--dwell", type=float, default=30)
    p.add_argument("--scenes", default=",".join(DEFAULT_SCENES))
    p.add_argument("--duration", type=float, help="long run: cycle the scenes for this many seconds")
    p.add_argument("--cycles", type=int, help="long run: cycle the scenes this many times")
    p.add_argument("--dests", type=int, default=1)
    p.add_argument("--ports", help="the loopback listeners' ports, comma-separated")
    p.add_argument("--aitum-config", help="OBS: the scratch Aitum config; start its output as destination 2")
    p.add_argument("--aitum-delay", type=float, default=3)
    p.add_argument("--cw-config", help="Castwright: the scratch config, checked before going live")
    p.add_argument("--cw-api", help="Castwright: its API port, for unit states around faults")
    p.add_argument("--faults", help="a schedule from `abtool.py schedule`")
    p.add_argument("--mevo", help="ip:port the Mevo fault blocks")
    p.add_argument("--allow-mevo", action="store_true", help="allow the Mevo fault (MEVO_FAULT=1)")
    p.add_argument("--app-pid", type=int)
    p.add_argument("--app-log")
    p = sub.add_parser("received"); p.add_argument("rd"); p.add_argument("--sub")
    p = sub.add_parser("report"); p.add_argument("run")
    a = ap.parse_args()
    try:
        run(a)
    except Unsafe as e:
        sys.exit(f"abtool {a.cmd}: refusing: {e}")


def run(a):
    if a.cmd == "pages":
        print("\n".join(pages_lines(a.obs_conf, a.cw_conf) + dead_pages_lines(a.obs_conf, a.cw_conf)))
    elif a.cmd == "spritewright":
        for page in spritewright_pages(a.obs_conf, a.cw_conf):
            print(page)
    elif a.cmd == "prep-obs":
        mevo = mevo_from(a.mevo_from) if a.mevo_from else None
        prep_obs(a.src, a.dst, a.server, a.port, a.password, mevo, a.aitum_server, a.aitum_key,
                 a.spritewright)
    elif a.cmd == "prep-cw":
        prep_cw(a.src, a.dst, a.url, a.url2, a.overlays, a.spritewright)
    elif a.cmd == "check":
        ports = {int(x) for x in a.ports.split(",")}
        bad = (check_obs(a.obs, ports) if a.obs else []) + (check_cw(a.cw, ports) if a.cw else [])
        if bad:
            raise Unsafe("; ".join(bad))
    elif a.cmd == "schedule":
        print(json.dumps(fault_schedule(a.duration, a.every, a.plan, a.block, a.mevo_scene,
                                        a.browser_scene, a.observe, a.allow_mevo)))
    elif a.cmd == "plan":
        plan(a)
    elif a.cmd == "mevo-addr":
        m = mevo_from(a.cw_conf)
        if not m:
            raise Unsafe(f"no srt source in {a.cw_conf}")
        print("%s %d" % mevo_addr(m[0], resolve=not a.no_resolve))
    elif a.cmd == "mevo-check":
        if nft_leftover():
            raise Unsafe(f"nftables table inet {NFT_TABLE} is left over from an earlier run; "
                         f"check it (sudo nft list table inet {NFT_TABLE}) and run abtool.py mevo-unblock")
    elif a.cmd == "mevo-block":
        nft_block(a.ip, a.port)
    elif a.cmd == "mevo-unblock":
        if not nft_unblock():
            sys.exit(f"abtool mevo-unblock: table inet {NFT_TABLE} is STILL there: sudo nft delete table inet {NFT_TABLE}")
    elif a.cmd == "renderers":
        list_renderers(a.pid, a.secs)
    elif a.cmd == "sample":
        sample(a.root, a.out)
    elif a.cmd == "drive":
        ports = {int(x) for x in a.ports.split(",")} if a.ports else None
        mevo = None
        if a.mevo:
            ip, port = a.mevo.rsplit(":", 1)
            mevo = (str(ipaddress.IPv4Address(ip)), int(port))
        faults = json.load(open(a.faults)) if a.faults else None
        asyncio.run(_cancellable(drive(
            a.port, a.password, a.out, a.warmup, a.dwell, [norm(s) for s in a.scenes.split(",") if s],
            duration=a.duration, cycles=a.cycles, dests=a.dests, ports=ports,
            aitum_config=a.aitum_config, cw_config=a.cw_config, faults=faults, app_pid=a.app_pid,
            app_log=a.app_log, cw_api=a.cw_api, mevo=mevo, aitum_delay=a.aitum_delay,
            allow_mevo=a.allow_mevo)))
    elif a.cmd == "received":
        print(json.dumps(received(a.rd, sub=a.sub)))
    elif a.cmd == "report":
        report(a.run)


async def _cancellable(coro):
    """Run the driver so SIGTERM unwinds it like Ctrl-C: its finally blocks lift a Mevo block
    and stop the stream."""
    task = asyncio.ensure_future(coro)
    loop = asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGTERM, task.cancel)
    try:
        return await task
    except asyncio.CancelledError:
        sys.exit(143)


if __name__ == "__main__":
    main()
