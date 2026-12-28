"""Local checks of the A/B harness: config prep and its refusals, the fault schedule, the long
run's analysis and report, and the driver against a fake obs-websocket. Nothing here starts an
app, touches the network beyond 127.0.0.1, or needs sudo.

    python3 -m unittest discover -s scripts/bench/obs-ab/tests -v

The driver test needs `websockets` and is skipped without it.
"""
import asyncio
import contextlib
import io
import glob
import json
import os
import shutil
import sys
import tempfile
import tomllib
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
FIX = os.path.join(HERE, "fixtures")
sys.path.insert(0, os.path.dirname(HERE))
import abtool  # noqa: E402

FAKE_KEYS = ["FAKE-TWITCH-KEY", "FAKE-YOUTUBE-KEY", "FAKE-ws-password"]


def all_text(root):
    out = ""
    for p in glob.glob(os.path.join(root, "**", "*"), recursive=True):
        if os.path.isfile(p):
            out += open(p, errors="replace").read()
    return out


class PrepObs(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.dst = os.path.join(self.tmp, "xdg", "obs-studio")

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def prep(self, src=os.path.join(FIX, "obs-studio"), **kw):
        abtool.prep_obs(src, self.dst, "rtmp://127.0.0.1:19350/ab", 4475, "pw",
                        abtool.mevo_from(os.path.join(FIX, "bench.toml")), **kw)

    def test_two_destinations(self):
        self.prep(aitum_server="rtmp://127.0.0.1:19351/ab")
        svc = json.load(open(os.path.join(self.dst, "basic/profiles/Bench/service.json")))
        self.assertEqual(svc["settings"]["server"], "rtmp://127.0.0.1:19350/ab")
        ait = json.load(open(os.path.join(self.dst, "plugin_config/aitum-multistream/config.json")))
        o = ait["profiles"][0]["outputs"][0]
        self.assertEqual(o["stream_server"], "rtmp://127.0.0.1:19351/ab")
        self.assertEqual(o["stream_key"], "ab2")
        # the structure stays: shared video encoder, its own AAC audio
        self.assertEqual((o["name"], o["video_encoder"], o["audio_encoder"], o["audio_bitrate"]),
                         ("YouTube", "", "ffmpeg_aac", 128))
        text = all_text(self.dst)
        for k in FAKE_KEYS:
            self.assertNotIn(k, text)
        self.assertEqual(abtool.check_obs(self.dst, {19350, 19351}), [])
        # the wrong port is still refused
        self.assertTrue(abtool.check_obs(self.dst, {19350}))
        # global.ini points at the scratch copy, the Mevo is pulled over SRT
        self.assertIn(f"Profiles={os.path.join(self.tmp, 'xdg')}", open(os.path.join(self.dst, "global.ini")).read())
        scenes = json.load(open(os.path.join(self.dst, "basic/scenes/BENCH.json")))
        mevo = next(s for s in scenes["sources"] if s["name"] == "Mevo")
        self.assertEqual(mevo["settings"]["input"], "srt://192.168.7.33:4201?mode=caller&latency=150000")
        self.assertFalse(os.path.exists(os.path.join(self.dst, "logs")))

    def test_one_destination_drops_aitum(self):
        self.prep()
        self.assertFalse(os.path.exists(os.path.join(self.dst, "plugin_config/aitum-multistream")))
        self.assertEqual(abtool.check_obs(self.dst, {19350}), [])

    def test_spritewright_goes_to_the_harness_copy(self):
        src = os.path.join(self.tmp, "src", "obs-studio")
        shutil.copytree(os.path.join(FIX, "obs-studio"), src)
        p = os.path.join(src, "basic/scenes/BENCH.json")
        with open(p) as f:
            d = json.load(f)
        d["sources"] += [{"id": "browser_source", "name": n, "settings": {"url": u}} for n, u in
                         (("Avatars", "http://127.0.0.1:3232/"), ("Emotes", "http://localhost:3232/emotes"))]
        with open(p, "w") as f:
            json.dump(d, f)
        self.prep(src=src, spritewright=3242)
        with open(os.path.join(self.dst, "basic/scenes/BENCH.json")) as f:
            got = {s["name"]: s["settings"].get("url") for s in json.load(f)["sources"]}
        self.assertEqual(got["Avatars"], "http://127.0.0.1:3242/")
        self.assertEqual(got["Emotes"], "http://127.0.0.1:3242/emotes")
        self.assertEqual(got["Chat"], "https://overlay.example.invalid/chat?token=FAKE-OVERLAY-TOKEN")
        self.assertEqual(abtool.spritewright_pages(src, os.path.join(FIX, "bench.toml")), ["obs: Avatars", "obs: Emotes"])

    def test_aitum_refuses_a_destination_it_cant_rewrite(self):
        src = os.path.join(self.tmp, "src", "obs-studio")
        shutil.copytree(os.path.join(FIX, "obs-studio"), src)
        p = os.path.join(src, "plugin_config/aitum-multistream/config.json")
        cfg = json.load(open(p))
        cfg["profiles"][0]["backup"] = {"server": "rtmps://backup.example.invalid:443/app/FAKE-BACKUP-KEY-123"}
        json.dump(cfg, open(p, "w"))
        with self.assertRaises(abtool.Unsafe) as e:
            self.prep(src=src, aitum_server="rtmp://127.0.0.1:19351/ab")
        self.assertIn("backup.example.invalid", str(e.exception))
        self.assertNotIn("FAKE-BACKUP-KEY", str(e.exception))
        self.assertFalse(os.path.exists(os.path.join(self.dst, "plugin_config/aitum-multistream/config.json")))

    def test_aitum_dict_profiles_and_nested_secrets(self):
        p = os.path.join(self.tmp, "config.json")
        json.dump({"profiles": {"Bench": {"outputs": [
            {"name": "YT", "stream_server": "rtmp://x.example.invalid/live2", "stream_key": "FAKE-KEY-AAAAAAAAAAAA",
             "settings": {"bearer_token": "FAKE-TOKEN-BBBBBBBBBBBB"}}]}}}, open(p, "w"))
        self.assertEqual(abtool.prep_aitum(p, "rtmp://127.0.0.1:19351/ab", "ab2"), [("Bench", "YT")])
        text = open(p).read()
        self.assertNotIn("FAKE-KEY", text)
        self.assertNotIn("FAKE-TOKEN", text)

    def test_aitum_missing_is_refused(self):
        with self.assertRaises(abtool.Unsafe):
            abtool.prep_aitum(os.path.join(self.tmp, "nope.json"), "rtmp://127.0.0.1:19351/ab", "ab2")


class PrepCw(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.dst = os.path.join(self.tmp, "cw.toml")

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_two_outputs(self):
        abtool.prep_cw(os.path.join(FIX, "bench.toml"), self.dst, "rtmp://127.0.0.1:19350/ab",
                       "rtmp://127.0.0.1:19351/ab")
        cfg = tomllib.load(open(self.dst, "rb"))
        outs = {o["id"]: o for o in cfg["output"]}
        self.assertEqual(set(outs), {"ab", "ab2"})
        self.assertEqual(outs["ab"]["stream_key_ref"], "env:CW_AB_KEY")
        self.assertEqual(outs["ab2"]["stream_key_ref"], "env:CW_AB_KEY2")
        self.assertEqual(outs["ab2"]["url"], "rtmp://127.0.0.1:19351/ab")
        self.assertEqual({o["encoder"] for o in outs.values()}, {"main"})
        self.assertNotIn("relay", cfg)
        self.assertNotIn("auto_switch", cfg)
        self.assertEqual([sc["id"] for sc in cfg["scene"] if "switch" in sc], [])
        self.assertEqual(cfg["encoder"][0]["fps"], 30)
        self.assertEqual(abtool.check_cw(self.dst, {19350, 19351}), [])
        self.assertTrue(abtool.check_cw(self.dst, {19350}))

    def test_one_output_unchanged(self):
        abtool.prep_cw(os.path.join(FIX, "bench.toml"), self.dst, "rtmp://127.0.0.1:19350/ab")
        cfg = tomllib.load(open(self.dst, "rb"))
        self.assertEqual([o["id"] for o in cfg["output"]], ["ab"])

    def test_native_overlays_replace_the_alert_browsers(self):
        src = os.path.join(self.tmp, "src.toml")
        alert = ('[[source]]\nid = "{0}"\nname = "{0}"\nkind = "browser"\n'
                 'url = "https://alerts.example.invalid/{0}"\nwidth = 1920\nheight = 1080\n\n')
        item = ('[[scene.items]]\nsource = "{0}"\n\n[scene.items.transform]\nx = 1383.0\n'
                'y = 624.0\nwidth = 513.1\nheight = 431.9\n\n[scene.items.crop]\nleft = 0\n'
                'top = 0\nright = 1187\nbottom = 463\n\n')
        cam = '[[source]]\nid = "cam"\nname = "Cam"\nkind = "srt"\nurl = "srt://127.0.0.1:9000"\n\n'
        scene = ('[[scene]]\nid = "{0}"\nname = "{0}"\n\n[[scene.items]]\nsource = "cam"\n\n'
                 + "".join(item.format(a) for a in abtool.ALERT_BROWSERS)
                 + '[[scene.items]]\nsource = "cam"\n\n')
        open(src, "w").write('[canvas]\nwidth = 1920\n\n' + cam
                             + "".join(alert.format(a) for a in abtool.ALERT_BROWSERS)
                             + '[[encoder]]\nid = "main"\nfps = 60\n\n'
                             + scene.format("one") + scene.format("two"))
        os.environ["CW_AB_API_TOKEN"] = "tok123"
        try:
            abtool.prep_cw(src, self.dst, "rtmp://127.0.0.1:19350/ab", overlays=4496)
        finally:
            del os.environ["CW_AB_API_TOKEN"]
        cfg = tomllib.load(open(self.dst, "rb"))
        ids = [s["id"] for s in cfg["source"]]
        self.assertEqual(ids, ["cam", "cw-alerts", "cw-poll"])
        urls = {s["id"]: s["url"] for s in cfg["source"]}
        self.assertEqual(urls["cw-alerts"], "http://127.0.0.1:4496/overlays/alerts?token=tok123&text=on")
        self.assertEqual(urls["cw-poll"], "http://127.0.0.1:4496/overlays/poll?token=tok123")
        for sc in cfg["scene"]:
            items = sc["items"]
            self.assertEqual([i["source"] for i in items], ["cam", "cw-alerts", "cw-poll", "cam"])
            self.assertNotIn("crop", items[1])
            self.assertEqual(items[1]["transform"]["width"], 1920.0)
        self.assertEqual(abtool.check_cw(self.dst, {19350}), [])

    def test_native_overlays_need_the_token(self):
        with self.assertRaises(SystemExit):
            abtool.prep_cw(os.path.join(FIX, "bench.toml"), self.dst, "rtmp://127.0.0.1:19350/ab",
                           overlays=4496)

    def test_spritewright_goes_to_the_harness_copy(self):
        src = os.path.join(self.tmp, "src.toml")
        page = '[[source]]\nid = "{0}"\nname = "{0}"\nkind = "browser"\nurl = "{1}"\n\n'
        pages = {"avatars": "plugin://spritewright/", "emotes": "plugin://spritewright/emotes?stats=1",
                 "plain": "http://127.0.0.1:3232/", "other": "plugin://spritewrightish/", "port": "http://127.0.0.1:32320/"}
        with open(os.path.join(FIX, "bench.toml")) as f:
            text = f.read()
        with open(src, "w") as f:
            f.write(text + "\n" + "".join(page.format(*p) for p in pages.items()))
        abtool.prep_cw(src, self.dst, "rtmp://127.0.0.1:19350/ab", spritewright=3242)
        with open(self.dst, "rb") as f:
            urls = {s["id"]: s.get("url") for s in tomllib.load(f)["source"]}
        self.assertEqual(urls["avatars"], "http://127.0.0.1:3242/")
        self.assertEqual(urls["emotes"], "http://127.0.0.1:3242/emotes?stats=1")
        self.assertEqual(urls["plain"], "http://127.0.0.1:3242/")
        for same in ("other", "port"):
            self.assertEqual(urls[same], pages[same])
        self.assertEqual(urls["chat"], "https://overlay.example.invalid/chat")
        self.assertEqual(abtool.spritewright_pages(os.path.join(FIX, "obs-studio"), src),
                         ["castwright: avatars", "castwright: emotes", "castwright: plain"])

    def test_check_refuses_anything_else(self):
        open(self.dst, "w").write('[[output]]\nid = "x"\nkind = "rtmp"\nurl = "rtmp://live.example.invalid/app"\n'
                                  '[relay]\nurl = "wss://r.example.invalid"\n')
        bad = abtool.check_cw(self.dst, {19350})
        self.assertEqual(len(bad), 2)


class Faults(unittest.TestCase):
    def test_default_schedule_is_browser_only(self):
        s = abtool.fault_schedule(7200)
        self.assertEqual([(f["at"], f["kind"]) for f in s], [(1800, "browser"), (3600, "browser"), (5400, "browser")])
        self.assertEqual(s[0]["block_s"], 0)
        self.assertEqual(s[0]["scene"], "overhead-camera")

    def test_mevo_needs_asking_for(self):
        with self.assertRaises(abtool.Unsafe):
            abtool.fault_schedule(600, spec="100:mevo")
        s = abtool.fault_schedule(7200, allow_mevo=True)
        self.assertEqual([(f["at"], f["kind"]) for f in s], [(1800, "mevo"), (3600, "browser"), (5400, "mevo")])
        self.assertEqual(s[0]["block_s"], 30)

    def test_spec(self):
        s = abtool.fault_schedule(600, spec="5m:browser,100:mevo", block=20, mevo_scene="Scope Camera",
                                  allow_mevo=True)
        self.assertEqual([(f["id"], f["at"], f["kind"], f["scene"]) for f in s],
                         [("f1", 100, "mevo", "scope-camera"), ("f2", 300, "browser", "overhead-camera")])

    def test_short_run_gets_none(self):
        self.assertEqual(abtool.fault_schedule(900), [])

    def test_mevo_addr(self):
        self.assertEqual(abtool.mevo_addr("srt://192.168.7.33:4201?mode=caller"), ("192.168.7.33", 4201))
        with self.assertRaises(abtool.Unsafe):
            abtool.mevo_addr("srt://127.0.0.1:4201")
        with self.assertRaises(abtool.Unsafe):
            abtool.mevo_addr("srt://192.168.7.33")
        self.assertEqual(abtool.mevo_addr("srt://mevo.lan:4201", resolve=False), ("mevo.lan", 4201))

    def test_redact(self):
        self.assertEqual(abtool.redact("connecting to rtmp://live.example/app/SECRETKEY now"),
                         "connecting to rtmp://live.example/app/… now")
        self.assertEqual(abtool.redact("load https://x.invalid/chat?token=SECRET done"),
                         "load https://x.invalid/chat?… done")

    def test_log_excerpt(self):
        with tempfile.NamedTemporaryFile("w", delete=False) as f:
            f.write("before error\n")
            off = f.tell()
            f.write("fine\nMP: Failed to open media: srt://x?passphrase=S\nrenderer crashed\n")
        try:
            self.assertEqual(abtool.log_excerpt(f.name, off),
                             ["MP: Failed to open media: srt://x?…", "renderer crashed"])
        finally:
            os.remove(f.name)


class FakeProc(unittest.TestCase):
    """A fake /proc built from fixtures/proc-tree.json."""

    def setUp(self):
        self.proc = tempfile.mkdtemp()
        bins = os.path.join(self.proc, "_bin")
        os.makedirs(bins)
        for p in json.load(open(os.path.join(FIX, "proc-tree.json")))["procs"]:
            d = os.path.join(self.proc, str(p["pid"]))
            os.makedirs(d)
            # fields 3..: state, ppid, then enough zeros to reach starttime (field 22)
            fields = ["0"] * 20
            fields[10] = str(p.get("ticks", 0))  # utime, field 14
            open(os.path.join(d, "stat"), "w").write(
                f"{p['pid']} ({p['comm']}) S {p['ppid']} " + " ".join(fields) + "\n")
            argv = p.get("argv") or [p["title"]]
            open(os.path.join(d, "cmdline"), "w").write("\0".join(argv) + "\0")
            if p.get("exe"):
                target = os.path.join(bins, p["exe"])
                open(target, "w").close()
                os.symlink(target, os.path.join(d, "exe"))

    def tearDown(self):
        shutil.rmtree(self.proc)

    def set_ticks(self, pid, ticks):
        path = os.path.join(self.proc, str(pid), "stat")
        head, rest = open(path).read().rsplit(")", 1)
        f = rest.split()
        f[12] = str(ticks)  # where setUp put the fixture's ticks; proc_ticks adds utime and stime
        open(path, "w").write(head + ") " + " ".join(f) + "\n")


class ProcTree(FakeProc):
    """The renderer lookup on a fake /proc."""

    def test_tree_follows_parent_links(self):
        self.assertEqual(sorted(abtool.tree(100, self.proc)), [100, 101, 102, 103, 110, 111, 112, 113])
        self.assertNotIn(200, abtool.tree(100, self.proc))

    def test_obs_renderers(self):
        # the rewritten title and the normal argv both count; a renderer of another OBS, a
        # --type=renderer from some other executable, and the zygotes and utility don't
        self.assertEqual(sorted(abtool.renderers(100, self.proc)), [110, 111])

    def test_castwright_pages_under_both_helpers(self):
        # the page zygotes' children (argv --type=zygote, like their zygote) under both helpers;
        # not the zygotes, the GPU processes under the --no-zygote-sandbox zygotes, the
        # utilities, a grandchild (330), or a --type=renderer from another executable (320)
        found = abtool.renderer_candidates(300, self.proc)
        self.assertEqual(sorted(found), [305, 306, 307, 315])
        self.assertIn("page zygote 304 (helper 301)", found[305])

    def test_gpu_process_is_never_chosen(self):
        cands = abtool.renderers(300, self.proc)
        for gpu in (303, 313):
            self.assertNotIn(gpu, cands)
        ticks = {p: abtool.proc_ticks(p, self.proc) for p in (303, 313, *cands)}
        self.assertEqual(max(ticks, key=ticks.get), 313)  # the GPU process is the busiest...
        self.assertEqual(abtool.busiest(cands, {}, ticks), 306)  # ...and the busiest page is picked

    def test_summary_for_the_failure_case(self):
        summ = abtool.tree_summary(100, self.proc)
        self.assertEqual(summ["obs-browser-page/renderer"], 2)
        self.assertEqual(summ["obs-browser-page/zygote"], 2)


class ProcSplit(FakeProc):
    """The CPU split by process group on the fake /proc."""

    def groups(self, root):
        return {p: g for p, (g, _) in abtool.split_ticks(root, abtool.tree(root, self.proc), self.proc).items()}

    def test_castwright_groups(self):
        g = self.groups(300)
        self.assertEqual(g[300], "engine")
        self.assertEqual((g[340], g[341]), ("source-mevo", "source-tiny2"))
        # the GPU processes: each --no-zygote-sandbox zygote's child, and one that says so outright
        self.assertEqual(sorted(p for p, x in g.items() if x == "browser-gpu"), [303, 313, 316])
        # helpers, both kinds of zygote, the pages, a page's child and the utilities
        self.assertEqual(sorted(p for p, x in g.items() if x == "browser"),
                         [301, 302, 304, 305, 306, 307, 308, 309, 311, 312, 314, 315, 330])
        self.assertEqual(g[320], "other")  # not the browser helper, whatever its --type says

    def test_a_page_without_its_exe_link_is_still_the_browser(self):
        # a sandboxed renderer's exe link can't be read, and its argv[0] is /proc/self/exe
        os.remove(os.path.join(self.proc, "306", "exe"))
        self.assertEqual(self.groups(300)[306], "browser")
        self.assertEqual(self.groups(300)[320], "other")

    def test_obs_groups(self):
        g = self.groups(100)
        self.assertEqual(g[100], "obs")
        self.assertEqual(sorted(p for p, x in g.items() if x == "browser"), [101, 102, 103, 110, 111, 113])
        self.assertEqual(g[112], "other")
        self.assertNotIn(200, g)  # another OBS's renderer isn't ours

    def test_cores(self):
        before = abtool.split_ticks(300, abtool.tree(300, self.proc), self.proc)
        self.set_ticks(340, 200 + abtool.CLK)       # one core for a second
        self.set_ticks(303, 900 + abtool.CLK // 2)  # half a core
        shutil.rmtree(os.path.join(self.proc, "341"))  # tiny2's host exits
        pids = abtool.tree(300, self.proc)
        after = abtool.split_ticks(300, pids, self.proc)
        cores = abtool.split_cores(before, after, 1.0)
        self.assertEqual(cores["source-mevo"], 1.0)
        self.assertEqual(cores["browser-gpu"], 0.5)
        self.assertEqual(cores["browser"], 0.0)
        self.assertNotIn("source-tiny2", cores)  # gone, not negative
        # the groups add up to what the total counts
        total = sum(t for _, t in after.values()) - sum(before[p][1] for p in after)
        self.assertAlmostEqual(sum(cores.values()), total / abtool.CLK, places=2)
        # a process new since the last reading counts from zero
        new = {**after, 999: ("source-scope", abtool.CLK * 2)}
        self.assertEqual(abtool.split_cores(after, new, 2.0)["source-scope"], 1.0)


def framecrc(path, pts_ms, tb="1/1000"):
    with open(path, "w") as f:
        f.write(f"#tb 0: {tb}\n#media_type 0: video\n")
        for p in pts_ms:
            f.write(f"0, {p:10d}, {p:10d}, 33, 1000, 0x00000000\n")


class LongRun(unittest.TestCase):
    """A synthetic 25-minute run: a 2-frame hitch, a Mevo fault with a 1 s outage and a frozen
    picture, and a second destination that reconnects."""

    def setUp(self):
        self.run = tempfile.mkdtemp()
        rd = os.path.join(self.run, "castwright-long")
        os.makedirs(os.path.join(rd, "dest2"))
        t0 = 1000.0
        meas, end = 1030.0, 2530.0
        ev = [{"t": t0, "ev": "start"}, {"t": t0 + 3, "ev": "dest2_active",
                                          "outputs": [{"name": "A/B loopback", "active": True},
                                                      {"name": "A/B loopback 2", "active": True}]},
              {"t": meas, "ev": "measure", "stats": {"renderSkippedFrames": 0, "outputSkippedFrames": 0}}]
        t = meas
        while t < end:
            if t == 1690.0:  # the fault holds the camera scene
                ev += [{"t": 1695.0, "ev": "scene", "scene": "overhead-camera", "fault": "f1"},
                       {"t": 1700.0, "ev": "fault_start", "id": "f1", "kind": "mevo", "at": 660,
                        "blocked": "192.168.7.33 udp 4201", "block_s": 30},
                       {"t": 1730.0, "ev": "fault_end", "id": "f1", "observe_s": 60},
                       {"t": 1790.0, "ev": "fault_observed", "id": "f1", "kind": "mevo",
                        "timeline": [{"dt": 2.1, "units_not_live": {"mevo": "stalled"}},
                                     {"dt": 34.0, "units_not_live": {}}],
                        "before": {"stats": {"renderSkippedFrames": 0}},
                        "after": {"stats": {"renderSkippedFrames": 0}}, "log": ["srt: connection lost"]},
                       {"t": 1790.0, "ev": "scene_end", "scene": "overhead-camera", "stats": {}}]
                t = 1790.0
                continue
            sc = "overhead-camera" if int((t - meas) // 60) % 2 == 0 else "ending"
            ev += [{"t": t, "ev": "scene", "scene": sc},
                   {"t": t + 60, "ev": "scene_end", "scene": sc,
                    "stats": {"renderSkippedFrames": 0, "outputSkippedFrames": 3}}]
            t += 60
        ev.append({"t": end, "ev": "cycle", "n": 1, "outputs": [{"name": "A/B loopback", "active": True},
                                                                  {"name": "A/B loopback 2", "active": True}]})
        with open(os.path.join(rd, "drive.jsonl"), "w") as f:
            for e in ev:
                f.write(json.dumps(e) + "\n")
        with open(os.path.join(rd, "samples.jsonl"), "w") as f:
            for i in range(int(end - meas) + 1):
                f.write(json.dumps({"t": meas + i, "cpu_core_pct": 140, "sys_cpu_pct": 52,
                                    "pss_mib": 1000 + 36 * i / 3600, "vram_mib": 367, "gtt_mib": 80}) + "\n")
        # destination 1: 30 fps from the start to past the end
        wall = [t0 + n / 30 for n in range(int((end + 2 - t0) * 30))]
        drop = lambda w: (1100.0 <= w < 1100.05) or (1705.0 <= w < 1706.0)  # noqa: E731
        pk = [round((w - t0) * 1000) for w in wall if not drop(w)]
        # repeats: every 10th frame on the first camera scene, everything while the Mevo is blocked
        # and for 3 s after it comes back
        rep = lambda w: (1030 <= w < 1090 and round((w - t0) * 30) % 10 == 0) or 1700 <= w < 1733  # noqa: E731
        kept = [p for p in pk if not rep(t0 + p / 1000)]
        framecrc(os.path.join(rd, "pkts-2.txt"), pk)
        framecrc(os.path.join(rd, "kept-2.txt"), kept)
        open(os.path.join(rd, "conns.log"), "w").write("2 1000.4\n")
        # destination 2: one reconnect, no decode
        d2 = os.path.join(rd, "dest2")
        framecrc(os.path.join(d2, "pkts-1.txt"), [round(n * 1000 / 30) for n in range(int(397 * 30))])
        framecrc(os.path.join(d2, "pkts-3.txt"), [round(n * 1000 / 30) for n in range(int((end + 2 - 1402) * 30))])
        open(os.path.join(d2, "conns.log"), "w").write("1 1000.5\n3 1402.0\n")
        self.rd = rd

    def tearDown(self):
        shutil.rmtree(self.run)

    def test_summary(self):
        s = abtool.long_summary(self.rd)
        d1, d2 = s["dests"][1], s["dests"][2]
        self.assertEqual(d1["frames_lost"], 2 + 30)
        self.assertEqual(d1["frames_lost_steady"], 2)
        # 10% on the first camera scene only, none on the others
        self.assertTrue(0.5 < d1["camera_repeats_pct"] < 1.5)
        self.assertAlmostEqual(s["windows"][0]["cam_rep_1"], 2.0, delta=0.3)
        self.assertEqual(s["windows"][1]["cam_rep_1"], 0.0)
        self.assertEqual(d1["connections"], 1)
        self.assertEqual(d2["connections"], 2)
        self.assertIsNone(d2["camera_repeats_pct"])
        self.assertGreater(d2["frames_lost"], 50)  # the 2 s between connections
        self.assertAlmostEqual(s["memory"]["pss_mib"]["per_hour"], 36, delta=0.5)
        self.assertEqual([w["from_s"] for w in s["windows"]], [0, 600, 1200])
        self.assertEqual(s["windows"][1]["lost_1"], 30)
        self.assertEqual(s["worst_window"]["from_s"], 0)  # the reconnect is in the first window
        f = s["faults"][0]
        self.assertEqual((f["id"], f["kind"], f["at_s"], f["lost_1"]), ("f1", "mevo", 670, 30))
        self.assertAlmostEqual(f["flowing_again_s_1"], 6.0, delta=0.1)
        self.assertEqual(f["frozen_pct"], 100.0)
        self.assertEqual(f["picture_back_s"], 3)
        self.assertIn("mevo stalled at +2.1s", f["noticed"])
        self.assertIn("1 log line(s)", f["noticed"])
        self.assertEqual(s["dest2"]["active_checks"], "1/1")
        self.assertEqual(s["output_skipped"], 3)

    def test_report(self):
        abtool.report(self.run)
        text = open(os.path.join(self.run, "report.md")).read()
        self.assertIn("## Long run", text)
        self.assertIn("| Destination 1: frames lost, whole run | 32 |", text)
        self.assertIn("### castwright: faults", text)
        self.assertNotIn("Mean over rounds", text)  # no short rounds in this run
        self.assertNotIn("## CPU by process", text)  # sampled before the split existed

    def test_cpu_split(self):
        """The long run gets its own table, without the fault's scene, and its totals."""
        path = os.path.join(self.rd, "samples.jsonl")
        smp = abtool.jl(path)
        for s in smp:
            fault = 1695.0 <= s["t"] <= 1790.0
            s["cpu_split"] = {"engine": 5.0 if fault else 1.0, "browser": 0.5}
        with open(path, "w") as f:
            f.writelines(json.dumps(s) + "\n" for s in smp)
        abtool.report(self.run)
        text = open(os.path.join(self.run, "report.md")).read()
        self.assertIn("### castwright, long run\n", text)
        self.assertIn("| overhead-camera | 1.00 | 0.50 | 1.50 |", text)
        self.assertIn("| All scenes | 1.00 | 0.50 | 1.50 |", text)
        long = json.load(open(os.path.join(self.run, "summary-long.json")))
        self.assertGreater(long["castwright"]["cpu_split_cores"]["engine"], 1.0)  # the fault counts here
        self.assertTrue(os.path.exists(os.path.join(self.run, "summary-long.json")))
        self.assertFalse(os.path.exists(os.path.join(self.run, "summary.json")) and
                         json.load(open(os.path.join(self.run, "summary.json"))))


class StopNotLoss(unittest.TestCase):
    """Frames sit on the wall clock from the driver's "start", but the first one arrives later,
    so the last ones map short of the stop. That isn't loss (smoke run 2)."""

    def test_the_stop_isnt_counted(self):
        run = tempfile.mkdtemp()
        try:
            rd = os.path.join(run, "obs-long")
            os.makedirs(rd)
            t0, meas, last = 1000.0, 1030.0, 1750.0
            ev = [{"t": t0, "ev": "start"}, {"t": meas, "ev": "measure", "stats": {}},
                  {"t": meas, "ev": "scene", "scene": "ending"},
                  {"t": last, "ev": "scene_end", "scene": "ending", "stats": {}},
                  {"t": last, "ev": "cycle", "n": 1, "outputs": []}, {"t": last + 0.4, "ev": "stop"}]
            with open(os.path.join(rd, "drive.jsonl"), "w") as f:
                f.write("".join(json.dumps(e) + "\n" for e in ev))
            # the stream really started 2 s after "start" and ran without a gap to the stop
            n = int((last + 0.4 - (t0 + 2)) * 30)
            framecrc(os.path.join(rd, "pkts-1.txt"), [round(i * 1000 / 30) for i in range(n)])
            s = abtool.long_summary(rd)
            self.assertEqual(s["dests"][1]["frames_lost"], 0)
            self.assertEqual(s["windows"][-1]["lost_1"], 0)
            self.assertEqual((s["measured_to_s"], s["stop_at_s"]), (715, 720))
            # a stream that really died before the end still counts
            framecrc(os.path.join(rd, "pkts-1.txt"), [round(i * 1000 / 30) for i in range(n - 30 * 60)])
            self.assertGreater(abtool.long_summary(rd)["dests"][1]["frames_lost"], 1000)
            abtool.report(run)
            text = open(os.path.join(run, "report.md")).read()
            self.assertIn("| Stream stopped at | 0:12:00 |", text)
            self.assertIn("| Measured window (ends 5 s before the last scene) | 0:00:00–0:11:55 |", text)
        finally:
            shutil.rmtree(run)


class ShortReport(unittest.TestCase):
    def test_unchanged(self):
        """With one destination and no long run, the report is byte for byte what it was."""
        tmp = tempfile.mkdtemp()
        try:
            run = os.path.join(tmp, "short-run")
            shutil.copytree(os.path.join(FIX, "short-run"), run)
            abtool.report(run)
            self.assertEqual(open(os.path.join(run, "report.md")).read(),
                             open(os.path.join(FIX, "short-report.expected.md")).read())
            self.assertEqual(json.load(open(os.path.join(run, "summary.json"))),
                             json.load(open(os.path.join(FIX, "short-summary.expected.json"))))
            # a second destination adds rows and changes nothing above them
            for rd in glob.glob(os.path.join(run, "*-r*")):
                os.makedirs(os.path.join(rd, "dest2"))
                shutil.copy(os.path.join(rd, "received.json"), os.path.join(rd, "dest2", "received.json"))
            abtool.report(run)
            new = open(os.path.join(run, "report.md")).read()
            old = open(os.path.join(FIX, "short-report.expected.md")).read()
            self.assertTrue(new.startswith(old))
            self.assertIn("| Destination 2: received fps (avg) |", new)
        finally:
            shutil.rmtree(tmp)

    def test_cpu_split(self):
        """A run sampled with the split adds a section after the report as it was, and the
        per-group totals to each round in summary.json."""
        tmp = tempfile.mkdtemp()
        try:
            run = os.path.join(tmp, "short-run")
            shutil.copytree(os.path.join(FIX, "short-run"), run)
            for rd in glob.glob(os.path.join(run, "*-r*")):
                ev = abtool.jl(os.path.join(rd, "drive.jsonl"))
                switch = [e["t"] for e in ev if e["ev"] == "scene"][1]  # overhead-camera -> ending
                cw = os.path.basename(rd).startswith("castwright")
                smp = abtool.jl(os.path.join(rd, "samples.jsonl"))
                for s in smp:
                    cam = s["t"] <= switch
                    if cw:
                        s["cpu_split"] = {"engine": 1.0 if cam else 0.5, "browser": 0.3, "browser-gpu": 0.1}
                        if cam:
                            s["cpu_split"]["source-mevo"] = 0.2  # only while its scene is up
                    else:
                        s["cpu_split"] = {"obs": 1.2 if cam else 0.6, "browser": 0.25}
                    # the first 2 s after a switch don't count
                    if switch < s["t"] < switch + abtool.SCENE_SETTLE:
                        s["cpu_split"] = {("engine" if cw else "obs"): 9.0}
                with open(os.path.join(rd, "samples.jsonl"), "w") as f:
                    f.writelines(json.dumps(s) + "\n" for s in smp)
            abtool.report(run)
            new = open(os.path.join(run, "report.md")).read()
            old = open(os.path.join(FIX, "short-report.expected.md")).read()
            self.assertTrue(new.startswith(old))
            self.assertEqual(new[len(old):].split("\n### ")[1:], [
                "obs\n\n"
                "| Scene | obs | browser | Total |\n|---|---|---|---|\n"
                "| overhead-camera | 1.20 | 0.25 | 1.45 |\n"
                "| ending | 0.60 | 0.25 | 0.85 |\n"
                "| All scenes | 0.90 | 0.25 | 1.15 |\n",
                "castwright\n\n"
                "| Scene | engine | source-mevo | browser-gpu | browser | Total |\n|---|---|---|---|---|---|\n"
                "| overhead-camera | 1.00 | 0.20 | 0.10 | 0.30 | 1.60 |\n"
                "| ending | 0.50 | 0.00 | 0.10 | 0.30 | 0.90 |\n"
                "| All scenes | 0.75 | 0.10 | 0.10 | 0.30 | 1.25 |\n",
            ])
            self.assertIn("\n## CPU by process\n", new[len(old):])
            summ = json.load(open(os.path.join(run, "summary.json")))
            expected = json.load(open(os.path.join(FIX, "short-summary.expected.json")))
            for app, rounds in summ.items():
                for got, want in zip(rounds, expected[app]):
                    split = got.pop("cpu_split_cores")
                    self.assertEqual(got, want)  # nothing else moved
                    self.assertEqual(list(split), ["obs", "browser"] if app == "obs" else
                                     ["engine", "source-mevo", "browser-gpu", "browser"])
        finally:
            shutil.rmtree(tmp)


try:
    import websockets  # noqa: F401
except ImportError:
    websockets = None


@unittest.skipUnless(websockets, "needs websockets")
class Driver(unittest.TestCase):
    """The driver against a fake obs-websocket that plays OBS with Aitum Multistream."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.dst = os.path.join(self.tmp, "xdg", "obs-studio")
        abtool.prep_obs(os.path.join(FIX, "obs-studio"), self.dst, "rtmp://127.0.0.1:19350/ab", 4475, "pw",
                        None, "rtmp://127.0.0.1:19351/ab")
        self.aitum = os.path.join(self.dst, "plugin_config/aitum-multistream/config.json")
        self.calls = []
        abtool.FAULT_LEAD = 0

    def tearDown(self):
        shutil.rmtree(self.tmp)

    async def serve(self, server="rtmp://127.0.0.1:19350/ab"):
        calls, live = self.calls, {"aitum": False}

        async def handler(ws):
            await ws.send(json.dumps({"op": 0, "d": {"obsWebSocketVersion": "5", "rpcVersion": 1}}))
            await ws.recv()
            await ws.send(json.dumps({"op": 2, "d": {"negotiatedRpcVersion": 1}}))
            async for raw in ws:
                d = json.loads(raw)["d"]
                kind, data = d["requestType"], d.get("requestData") or {}
                calls.append((kind, data.get("requestType") or data.get("sceneName")))
                ok, resp = True, {}
                if kind == "GetSceneList":
                    resp = {"scenes": [{"sceneName": "Overhead Camera"}, {"sceneName": "Ending"}]}
                elif kind == "GetStreamServiceSettings":
                    resp = {"streamServiceType": "rtmp_custom", "streamServiceSettings": {"server": server}}
                elif kind == "GetStats":
                    resp = {"renderSkippedFrames": 1, "outputSkippedFrames": 2}
                elif kind == "GetStreamStatus":
                    resp = {"outputActive": True, "outputReconnecting": False}
                elif kind == "GetOutputList":
                    resp = {"outputs": [{"outputName": "adv_stream", "outputActive": True},
                                        {"outputName": "aitum_multi_output_YouTube", "outputActive": live["aitum"]}]}
                elif kind == "CallVendorRequest":
                    vk = data["requestType"]
                    if vk == "get_outputs":
                        resp = {"responseData": {"outputs": [{"name": "YouTube"}]}}
                    elif vk == "start_output":
                        live["aitum"] = data["requestData"] == {"output": "YouTube", "name": "YouTube"}
                    elif vk == "stop_output":
                        live["aitum"] = False
                elif kind in ("GetInputList", "GetMediaInputStatus"):
                    ok = False
                await ws.send(json.dumps({"op": 7, "d": {"requestType": kind, "requestId": d["requestId"],
                                                         "requestStatus": {"result": ok, "code": 100 if ok else 204},
                                                         "responseData": resp}}))
        return await websockets.serve(handler, "127.0.0.1", 0)

    def drive(self, server=None, **kw):
        out = os.path.join(self.tmp, "drive.jsonl")

        async def go():
            srv = await self.serve(**({"server": server} if server else {}))
            port = srv.sockets[0].getsockname()[1]
            try:
                await abtool.drive(port, "pw", out, 0.1, 0.05, ["overhead-camera", "ending"],
                                   ports={19350, 19351}, aitum_config=self.aitum, aitum_delay=0.01, **kw)
            finally:
                srv.close()
        asyncio.run(go())
        return abtool.jl(out)

    def test_long_with_aitum_and_a_fault(self):
        faults = [{"id": "f1", "at": 0, "kind": "browser", "scene": "overhead-camera", "block_s": 0, "observe_s": 0.1},
                  {"id": "f2", "at": 0, "kind": "mevo", "scene": "overhead-camera", "block_s": 30, "observe_s": 0.1}]
        ev = self.drive(cycles=2, dests=2, faults=faults)
        kinds = [c[0] if c[0] != "CallVendorRequest" else c[1] for c in self.calls]
        self.assertLess(kinds.index("StartStream"), kinds.index("start_output"))
        self.assertLess(kinds.index("stop_output"), kinds.index("StopStream"))
        names = [e["ev"] for e in ev]
        for n in ("start", "aitum_outputs", "dest2_start", "dest2_active", "measure", "fault_start",
                  "fault_end", "fault_observed", "cycle", "dest2_stop", "stop"):
            self.assertIn(n, names)
        self.assertTrue(next(e for e in ev if e["ev"] == "dest2_active")["ok"])
        self.assertEqual(names.count("cycle"), 2)
        fs = [e for e in ev if e["ev"] == "fault_start"]
        self.assertEqual(fs[0]["error"], "no app pid")  # no app here: nothing is killed
        # the Mevo fault wasn't asked for (no allow_mevo): it's refused, nothing is blocked
        self.assertIn("off", fs[1]["error"])
        self.assertNotIn("FAKE", open(os.path.join(self.tmp, "drive.jsonl")).read())

    def test_short_round_is_one_pass(self):
        ev = self.drive()
        self.assertEqual([e["ev"] for e in ev],
                         ["scenes", "service", "start", "measure", "scene", "scene_end", "scene", "scene_end", "stop"])
        self.assertNotIn("CallVendorRequest", [c[0] for c in self.calls])

    def test_refuses_before_going_live(self):
        with self.assertRaises(SystemExit):
            self.drive(server="rtmp://127.0.0.1:1935/ab")
        self.assertNotIn("StartStream", [c[0] for c in self.calls])
        # an Aitum output that points anywhere else stops it too
        cfg = json.load(open(self.aitum))
        cfg["profiles"][0]["outputs"][0]["stream_server"] = "rtmp://a.rtmp.youtube.com/live2"
        json.dump(cfg, open(self.aitum, "w"))
        self.calls.clear()
        with self.assertRaises(SystemExit):
            self.drive(dests=2)
        self.assertNotIn("StartStream", [c[0] for c in self.calls])


if __name__ == "__main__":
    unittest.main()


@unittest.skipUnless(shutil.which("ffmpeg") and shutil.which("ffprobe"), "needs ffmpeg and ffprobe")
class ReceivedTest(unittest.TestCase):
    """received() decodes what reached the listener. It used to reuse `d` (the round's folder)
    for the ffmpeg result, so writing received.json crashed and every short-run row came out
    blank."""

    def test_writes_received_json(self):
        import subprocess
        rd = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, rd)
        # 6 s at 30 fps: 3 s of a moving test pattern, then 3 s of a still colour
        subprocess.run(
            ["ffmpeg", "-hide_banner", "-loglevel", "error",
             "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=3",
             "-f", "lavfi", "-i", "color=c=gray:size=320x180:rate=30:duration=3",
             "-filter_complex", "[0][1]concat=n=2:v=1", "-c:v", "libx264", "-g", "60",
             "-f", "flv", os.path.join(rd, "received.flv")], check=True)
        t0 = 1000.0
        ev = [{"ev": "start", "t": t0}, {"ev": "measure", "t": t0 + 0.5},
              {"ev": "scene", "scene": "overhead-camera", "t": t0},
              {"ev": "scene_end", "scene": "overhead-camera", "t": t0 + 3},
              {"ev": "scene", "scene": "ending", "t": t0 + 3},
              {"ev": "scene_end", "scene": "ending", "t": t0 + 5.9}]
        with open(os.path.join(rd, "drive.jsonl"), "w") as f:
            f.writelines(json.dumps(e) + "\n" for e in ev)
        res = abtool.received(rd)
        self.assertTrue(os.path.exists(os.path.join(rd, "received.json")))
        self.assertGreater(res["avg_fps"], 29)
        self.assertLess(res["camera_repeats_pct"], 20)
        self.assertGreater(res["repeats_by_scene_pct"]["ending"], 80)


class Pages(unittest.TestCase):
    def test_lists_each_configs_browser_pages(self):
        lines = abtool.pages_lines(os.path.join(FIX, "obs-studio"), os.path.join(FIX, "bench.toml"))
        self.assertEqual(lines, ["pages: obs 1: Chat", "pages: castwright 1: chat"])

    def test_reads_the_collection_from_user_ini(self):
        with tempfile.TemporaryDirectory() as d:
            conf = os.path.join(d, "obs-studio")
            shutil.copytree(os.path.join(FIX, "obs-studio"), conf)
            with open(os.path.join(conf, "global.ini"), "w") as f:
                f.write("[General]\n")
            with self.assertRaises(SystemExit):
                abtool.obs_pages(conf)
            with open(os.path.join(conf, "user.ini"), "w") as f:
                f.write("[Basic]\nSceneCollectionFile=BENCH.json\n")
            self.assertEqual([p[0] for p in abtool.obs_pages(conf)], ["Chat"])

    def test_warns_when_the_page_counts_differ(self):
        with tempfile.TemporaryDirectory() as d:
            cw = os.path.join(d, "bench.toml")
            with open(os.path.join(FIX, "bench.toml")) as f:
                text = f.read()
            with open(cw, "w") as f:
                f.write(text + '\n[[source]]\nid = "poll"\nname = "Poll"\nkind = "browser"\n'
                        'url = "http://127.0.0.1:1/p"\nwidth = 1920\nheight = 1080\n')
            lines = abtool.pages_lines(os.path.join(FIX, "obs-studio"), cw)
        self.assertEqual(lines[1], "pages: castwright 2: chat, poll 1920x1080")
        self.assertTrue(lines[2].startswith("pages: WARNING: obs renders 1 browser pages and castwright 2"))

    def test_warns_about_pages_nothing_serves(self):
        with tempfile.TemporaryDirectory() as d:
            cw = os.path.join(d, "bench.toml")
            with open(cw, "w") as f:
                for n, u in (("up", "http://localhost:81/a"), ("poll", "http://127.0.0.1:82/p?token=SECRET"),
                             ("sprites", "http://127.0.0.1:3232/")):
                    f.write(f'[[source]]\nid = "{n}"\nkind = "browser"\nurl = "{u}"\n\n')
            lines = abtool.dead_pages_lines(os.path.join(FIX, "obs-studio"), cw, up=lambda p: p == 81)
        self.assertEqual(lines, ["pages: WARNING: nothing answers on 127.0.0.1:82, so these don't load "
                         "(OBS: blank, Castwright: an error page): castwright: poll"])

    def test_the_report_leads_with_the_pages(self):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "env.txt"), "w") as f:
                f.write("started: x\npages: obs 9: a\npages: castwright 11: b\nother heavy processes:\n")
            with contextlib.redirect_stdout(io.StringIO()):
                abtool.report(d)
            text = open(os.path.join(d, "report.md")).read()
        self.assertIn("Browser pages in each config:\n\n- obs 9: a\n- castwright 11: b\n", text)
