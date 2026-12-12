#!/usr/bin/env python3
"""Chat and stream-event load for a round of obs-ab.sh (CHAT_LOAD=1, #471).

  chatload.py <round dir> <app pid> [--cw-api PORT]     # token from CW_AB_API_TOKEN

Every 15 s, duplexchat's test burst: five fake messages into its own overlay (Twitch and
YouTube chat, a mod, a Super Chat, a sub notice), the same for either app. Duplexchat only
shows them; nothing is sent to a platform. With --cw-api, Castwright's test engine also gets
one `stream-events.test` every 5 s, every kind in turn (hype trains included), and a
`polls.start` every 10 minutes. Test events are never counted, and the harness runs the
engine with CASTWRIGHT_PLATFORMS=off, so a poll is refused rather than opened anywhere.

Writes <round dir>/chatload.jsonl. Stops when the app does, or on TERM, and then clears
duplexchat's overlay so the test lines don't stay on it. Talks only to 127.0.0.1.
"""
import argparse
import asyncio
import json
import os
import signal
import sys
import time
import urllib.request

DUPLEXCHAT = "http://127.0.0.1:3131"
KINDS = ["follow", "sub", "resub", "gift", "cheer", "super_chat", "super_sticker", "member",
         "member_milestone", "member_gift", "raid", "redemption", "hype_train", "charity",
         "donation"]
TICK = 5          # seconds between stream events
CHAT_EVERY = 3    # ticks between duplexchat bursts
POLL_EVERY = 120  # ticks between poll starts


def duplexchat(path):
    """POST to duplexchat's panel with the session token its own pages get."""
    s = json.load(urllib.request.urlopen(DUPLEXCHAT + "/api/dock/session", timeout=5))
    r = urllib.request.Request(DUPLEXCHAT + path, data=b"{}", method="POST", headers={
        "X-Dock-Token": s["token"], "Origin": DUPLEXCHAT, "Content-Type": "application/json"})
    return urllib.request.urlopen(r, timeout=5).status


def platform_for(kind):
    return "youtube" if kind.startswith(("super", "member")) else "twitch"


async def main(a):
    log = open(os.path.join(a.round_dir, "chatload.jsonl"), "a")

    def note(**k):
        k["t"] = round(time.time(), 1)
        log.write(json.dumps(k) + "\n")
        log.flush()

    stop = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, stop.set)
    ws, n = None, 0
    if a.cw_api:
        import websockets
        token = os.environ.get("CW_AB_API_TOKEN", "")
        ws = await websockets.connect(f"ws://127.0.0.1:{a.cw_api}/ws", max_size=None,
                                      additional_headers={"Authorization": f"Bearer {token}"})

    async def call(method, params=None):
        nonlocal n
        n += 1
        mid = n
        await ws.send(json.dumps({"id": mid, "method": method, "params": params or {}}))
        while True:
            m = json.loads(await asyncio.wait_for(ws.recv(), 10))
            if m.get("id") == mid:
                return m

    tick = 0
    while not stop.is_set() and os.path.exists(f"/proc/{a.app_pid}"):
        try:
            if tick % CHAT_EVERY == 0:
                note(what="chat", status=duplexchat("/api/test"))
            if ws:
                kind = KINDS[tick % len(KINDS)]
                r = await call("stream-events.test", {"kind": kind, "platform": platform_for(kind)})
                note(what="event", kind=kind, ok="result" in r, err=r.get("error"))
                if tick % POLL_EVERY == 5:
                    r = await call("polls.start", {"question": "Soak test poll",
                                                   "options": ["a", "b"], "duration_s": 60})
                    note(what="poll", ok="result" in r, err=r.get("error"))
        except Exception as e:  # noqa: BLE001 — a load tick that fails is logged, not fatal
            note(what="error", err=repr(e))
        tick += 1
        try:
            await asyncio.wait_for(stop.wait(), TICK)
        except asyncio.TimeoutError:
            pass
    try:
        note(what="done", clear=duplexchat("/api/clear"))
    except Exception as e:  # noqa: BLE001
        note(what="done", err=repr(e))
    if ws:
        await ws.close()


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("round_dir")
    p.add_argument("app_pid", type=int)
    p.add_argument("--cw-api", type=int)
    asyncio.run(main(p.parse_args()))
    sys.exit(0)
