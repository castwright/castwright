#!/usr/bin/env python3
"""Summarize an R12 soak dir (soak.jsonl from soak.py): fps, gaps, reconnects, CPU, VCN, VRAM, SRT."""
import json, sys
rows = [json.loads(l) for l in open(f"{sys.argv[1]}/soak.jsonl") if l.strip()]
body = rows[1:] if len(rows) > 2 else rows  # the first 10 s include the connect and first keyframe
fps = [r["fps"] for r in body]
gaps = [r["max_gap_ms"] for r in body]
cpu = [r["cpu"] for r in body]
vcn = [r["vcn_pct"] for r in body if r["vcn_pct"] is not None]
last = rows[-1]["srt"]
pct = lambda v, p: sorted(v)[min(len(v) - 1, int(len(v) * p))]
print(f"duration {rows[-1]['t'] / 3600:.2f} h, {len(rows)} 10 s windows")
print(f"fps: avg {sum(fps) / len(fps):.2f}, min {min(fps):.2f}, windows < 29: {sum(f < 29 for f in fps)}, < 25: {sum(f < 25 for f in fps)}")
print(f"longest gap per window: p50 {pct(gaps, .5)} ms, p99 {pct(gaps, .99)} ms, max {max(gaps)} ms; windows with a gap > 500 ms: {sum(g > 500 for g in gaps)}")
print(f"reconnects: {rows[-1]['reconnects']}; errors: {sorted({e for r in rows for e in r['errors']}) or 'none'}")
print(f"CPU: avg {sum(cpu) / len(cpu):.1f} %, max {max(cpu):.1f} % of one core")
if vcn:
    print(f"VCN (decoder engine time): avg {sum(vcn) / len(vcn):.1f} %, max {max(vcn):.1f} %")
v = [r["vram_mib"] for r in rows]
print(f"VRAM (own): start {v[0]} min {min(v)} max {max(v)} end {v[-1]} MiB")
rtt = [r["srt"].get("rtt-ms") for r in rows if r["srt"].get("rtt-ms") is not None]
if rtt:
    print(f"SRT RTT: p50 {pct(rtt, .5):.1f} ms, p99 {pct(rtt, .99):.1f} ms, max {max(rtt):.1f} ms")
print(f"SRT last connection: received {last.get('packets-received')} packets, lost {last.get('packets-received-lost')}, "
      f"dropped (too late) {last.get('packets-received-dropped')}, {last.get('bytes-received-total', 0) / 1e9:.2f} GB")
