#!/usr/bin/env python3
"""Summarize one R4 run dir: encoder fps, per destination frames sent/dropped and received
at the listener, per fault window, and how long each faulted destination took to come back."""
import json, sys, collections
out = sys.argv[1]
rows = [json.loads(l) for l in open(f"{out}/fanout.jsonl") if l.strip()]
ev = {}
for l in open(f"{out}/events.log"):
    t, *what = l.split(); ev[" ".join(what)] = float(t)
t0 = ev["start"]
rel = {k: v - t0 for k, v in ev.items()}
def rx(n):  # received fps per second (relative), from cumulative ffmpeg frame counts
    per = collections.Counter(); last = None
    for l in open(f"{out}/rx-{n}.log"):
        t, v = l.split()
        if v == "reconnect": last = None; continue
        v = int(v); s = int(float(t) - t0)
        if last is not None and v >= last: per[s] += v - last
        last = v
    return per
RX = {n: rx(n) for n in "abcd"}
W = [("steady", 5, 15), ("a killed", rel["kill a"], rel["relisten a"]), ("b stalled", rel["stop b"], rel["cont b"]),
     ("c net drop", rel["drop c"], rel["undrop c"]), ("after", rel["undrop c"] + 15, rows[-1]["t"])]
def win(a, b): return [r for r in rows if a <= r["t"] < b]
print(f"mode {rows[0]['mode']}, {len(rows)} s")
print("| window | encoder fps min/avg | " + " | ".join(f"{n} sent fps avg (drops) / rx avg" for n in "abcd") + " |")
print("|---|---|" + "---|" * 4)
for name, a, b in W:
    rs = win(a, b)
    if not rs: continue
    e = [r["encoder_fps"] for r in rs]
    cells = []
    for n in "abcd":
        ds = [d for r in rs for d in r["dests"] if d["name"] == n]
        f = sum(d["fps"] for d in ds) / len(ds); dr = sum(d["dropped"] for d in ds)
        rxs = [RX[n].get(s, 0) for s in range(int(a), int(b))]
        cells.append(f"{f:.1f} ({dr}) / {sum(rxs)/max(len(rxs),1):.1f}")
    print(f"| {name} {a:.0f}–{b:.0f} s | {min(e)}/{sum(e)/len(e):.1f} | " + " | ".join(cells) + " |")
# recovery: first second after the fault ends with the listener receiving >= 20 fps
for n, end in (("a", rel["relisten a"]), ("b", rel["cont b"]), ("c", rel["undrop c"])):
    back = next((s for s in sorted(RX[n]) if s >= end and RX[n][s] >= 20), None)
    last = [d for r in rows for d in r["dests"] if d["name"] == n][-1]
    print(f"{n}: back {back - end:.0f} s after the fault ended" if back is not None else f"{n}: NOT back", 
          f"| restarts {last.get('restarts','-')} | slowest teardown {last.get('teardown_ms','-')} ms")
d_drop = sum(d["dropped"] for r in rows for d in r["dests"] if d["name"] == "d")
d_min = min((d["fps"] for r in rows if r["t"] >= 3 for d in r["dests"] if d["name"] == "d"), default=0)
print(f"control d: {d_drop} frames dropped, min sent fps {d_min}, encoder errors: {sum(1 for r in rows if r['encoder_error'])}")
