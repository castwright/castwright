#!/usr/bin/env python3
"""Independent chat readers for live tests: what a viewer sees, not what the plugin says it sent.

  chatread.py twitch <channel> <log>          anonymous IRC (justinfan), no credentials
  chatread.py youtube <video_id> <log>        public live-chat page + its continuation feed

Each line logged: <unix time>\t<platform>\t<author>\t<text>
Runs until killed (or, for YouTube, until the chat ends)."""
import json, re, socket, sys, time, urllib.request

def out(log, plat, author, text):
    with open(log, "a") as f:
        f.write(f"{time.time():.1f}\t{plat}\t{author}\t{text}\n")

def twitch(chan, log):
    while True:
        try:
            s = socket.create_connection(("irc.chat.twitch.tv", 6667), timeout=330)
            s.sendall(b"CAP REQ :twitch.tv/tags\r\nNICK justinfan%d\r\n" % (int(time.time()) % 90000 + 10000))
            s.sendall(f"JOIN #{chan.lower()}\r\n".encode())
            out(log, "twitch", "-", "[reader joined]")
            buf = b""
            while True:
                d = s.recv(65536)
                if not d:
                    raise OSError("closed")
                buf += d
                *lines, buf = buf.split(b"\r\n")
                for ln in lines:
                    l = ln.decode("utf-8", "replace")
                    if l.startswith("PING"):
                        s.sendall(b"PONG :tmi.twitch.tv\r\n")
                    m = re.match(r"(?:@(\S+) )?:(\w+)!\S+ PRIVMSG #\S+ :(.*)", l)
                    if m:
                        tags = dict(kv.split("=", 1) for kv in (m.group(1) or "").split(";") if "=" in kv)
                        out(log, "twitch", tags.get("display-name") or m.group(2), m.group(3))
        except OSError as e:
            out(log, "twitch", "-", f"[reader reconnect: {e}]")
            time.sleep(3)

UA = {"User-Agent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
      "Accept-Language": "en-US,en;q=0.9"}

def runs_text(msg):
    return "".join(r.get("text") or (r.get("emoji", {}).get("shortcuts") or [""])[0] for r in msg.get("runs", []))

def youtube(vid, log):
    page = urllib.request.urlopen(urllib.request.Request(
        f"https://www.youtube.com/live_chat?is_popout=1&v={vid}", headers=UA), timeout=20).read().decode()
    key = re.search(r'"INNERTUBE_API_KEY":"([^"]+)"', page).group(1)
    ver = re.search(r'"INNERTUBE_CLIENT_VERSION":"([^"]+)"', page).group(1)
    data = json.loads(re.search(r"(?:window\[\"ytInitialData\"\]|var ytInitialData)\s*=\s*(\{.*?\});\s*</script>", page, re.S).group(1))
    seen = set()
    def handle(actions):
        for a in actions or []:
            it = a.get("addChatItemAction", {}).get("item", {}).get("liveChatTextMessageRenderer")
            if not it or it["id"] in seen:
                continue
            seen.add(it["id"])
            out(log, "youtube", it.get("authorName", {}).get("simpleText", "?"), runs_text(it.get("message", {})))
    lcr = data["contents"]["liveChatRenderer"]
    handle(lcr.get("actions"))
    cont = lcr["continuations"][0]
    out(log, "youtube", "-", f"[reader joined {vid}]")
    while True:
        c = next(iter(cont.values()))
        body = {"context": {"client": {"clientName": "WEB", "clientVersion": ver, "hl": "en"}}, "continuation": c["continuation"]}
        try:
            r = json.loads(urllib.request.urlopen(urllib.request.Request(
                f"https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?key={key}&prettyPrint=false",
                data=json.dumps(body).encode(), headers={**UA, "Content-Type": "application/json"}), timeout=20).read())
        except OSError as e:
            out(log, "youtube", "-", f"[reader error: {e}]"); time.sleep(5); continue
        lcc = r.get("continuationContents", {}).get("liveChatContinuation")
        if not lcc:
            out(log, "youtube", "-", "[chat ended]"); return
        handle(lcc.get("actions"))
        conts = lcc.get("continuations") or []
        if not conts:
            out(log, "youtube", "-", "[chat ended]"); return
        cont = conts[0]
        time.sleep(min(max(next(iter(cont.values())).get("timeoutMs", 5000), 1000), 10000) / 1000)

if __name__ == "__main__":
    plat, ident, log = sys.argv[1:4]
    (twitch if plat == "twitch" else youtube)(ident, log)
