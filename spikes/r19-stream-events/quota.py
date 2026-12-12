#!/usr/bin/env python3
"""R19: YouTube quota for one stream, by how often the live-chat stream is reopened.

streamList closes server-side after about 10 s, so "holding it open" means reopening it every
~10 s with the last pageToken. Each open is assumed to cost 5 units (the quota table's figure;
whether YouTube bills per open or per response isn't documented). Counts: videos.list every 60 s
and channels.list every 5 min, 1 unit each. Broadcast calls on go-live/end: about 20 units.
"""
DAY = 10_000
def per_hour(reopen_s, sc_every_s=None):
    chat = 3600 / reopen_s * 5
    counts = 60 + 12
    sc = 3600 / sc_every_s if sc_every_s else 0
    return chat + counts + sc
print(f"{'reopen':>8} {'units/h':>8} {'4 h stream':>11} {'% of day':>9} {'hours to empty':>15}")
for r in (10, 15, 20, 30, 60):
    h = per_hour(r)
    print(f"{r:>7}s {h:>8.0f} {4*h+20:>11.0f} {100*(4*h+20)/DAY:>8.0f}% {DAY/h:>15.1f}")
h = per_hour(30, 10)
print(f"30s + superChatEvents.list every 10 s: {h:.0f}/h, 4 h = {4*h+20:.0f} ({100*(4*h+20)/DAY:.0f}%)")
