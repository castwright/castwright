# The YouTube output

YouTube shows nothing for a stream key with no broadcast waiting on it. So an RTMP
destination with `[output.youtube]` gets one before it goes live: Castwright reuses the
broadcast already bound to the key (one you scheduled, or one that's still live), or creates
a new one and binds it. The push is held until the bind is done, so YouTube's auto-start puts
the broadcast on air as soon as video arrives.

```toml
[[output]]
id = "youtube"
name = "YouTube"
encoder = "main"
kind = "rtmp"
url = "rtmps://a.rtmps.youtube.com/live2"
stream_key_ref = "keyring:castwright/youtube"

[output.youtube]
title = "Work from THE BENCH"   # default: the latest broadcast's title
description = "Repairs, live."  # default: the latest broadcast's description
privacy = "public"              # public, unlisted or private; default: the latest broadcast's
latency = "ultra-low"           # normal, low or ultra-low; default ultra-low
```

Every setting applies only to a broadcast Castwright **creates**. A broadcast you scheduled
or made in Studio keeps what you set there — your choice wins. Sign-in is covered in
[Signing in to YouTube](youtube-sign-in.md).

## Latency

`latency` is how far behind live your viewers watch, and it decides how quickly chat lands on
screen for them. Castwright maps it to YouTube's `latencyPreference`:

| `latency` | YouTube's name | Viewers behind live | What you give up |
| --- | --- | --- | --- |
| `ultra-low` (default) | `ultraLow` | ~2–5 s | No closed captions, nothing above 1080p (no 1440p or 4K). Network hiccups on your end reach viewers sooner. |
| `low` | `low` | ~5–10 s | No 4K. |
| `normal` | `normal` | ~15–30 s | Nothing. Every resolution and live feature. |

The default is `ultra-low` because the overlay is only as live as the player showing it — at
`normal`, a viewer's chat message showed up on stream 20+ seconds after they sent it.
Streaming 1080p without captions loses nothing at ultra-low. If you stream 1440p or 4K, or need
captions, pick `low` or `normal`.

DVR (pause and rewind) stays on at every latency. YouTube's API docs don't restrict it at
low or ultra-low.

YouTube fixes a broadcast's latency once it starts testing or goes live, and Castwright
never changes a broadcast it didn't create. To change the latency of a scheduled broadcast,
set it in Studio. A bad value is a config error that names the output, and the engine won't
load the config until it's fixed.

## One channel per go-live

The stream key decides which channel you're live on, so everything else follows it. At every
go-live, Castwright reads the YouTube sign-in and the stream key from the keyring together,
finds the key among the signed-in channel's stream keys, and uses that one sign-in for the
whole go-live: finding or creating the broadcast, putting it on air, live chat and the chat
feed for plugins, viewer and subscriber counts, polls, stream info, removals and the Super
Chat backfill. Off air, anything that does ask YouTube reads the keyring again first, so a
switch made while the engine runs needs no restart.

**A sign-in that doesn't own the key refuses YouTube.** Going live with one channel's key and
another channel's sign-in would send video to one channel while chat and stream info follow
the other. Preflight says so as a fatal problem, naming the channel you're signed in as and,
when the engine has seen the key before, the channel it belongs to:

```
YouTube is signed in as YOLO Electronics Repair (UC…), but the stream key in
`keyring:castwright/youtube` isn't one of its stream keys. It's IamMrCupp (UC…)'s key. …
```

Fix it by signing in as the channel that owns the key (Accounts in the booth, or
`castwright-engine youtube-login`), or by storing that channel's key. If going live is forced
past preflight, the other outputs go live and the YouTube push never starts; `/live` shows the
same message on the YouTube destination.

A sign-in changed mid-stream waits for the next go-live: the readers keep the go-live's
channel, and say so if they're asked to sign in again.

**A reused broadcast says where its settings came from.** The log notes each reused
broadcast's privacy, latency and monitor stream, and preflight warns, as you go live and
while live, when it's Unlisted or Private or isn't at the configured `latency`. Those are
Studio's settings; change them there, or set `privacy` with stream info.

Preflight asks YouTube only when you go live, which costs about 4 quota units. Off air, the
booth, the Stream Deck and `GET /live/preflight` run every other check but never call YouTube,
however often they ask. They repeat what the last go-live found for 30 seconds, while the
sign-in and keys stay the same. So a key on the wrong channel is refused when you go live, not
warned about beforehand. Starting the engine doesn't call YouTube either: the channel's name
shows once you go live.

**Off air, stream info doesn't ask YouTube.** Reading the title shows what's waiting for the next
go-live, and a change waits with it, whoever makes it. To read or change a broadcast that's already
open, one made in Studio say, press **Ask YouTube** on the web page at `/`, or send `ask_youtube:
true` with `stream-info.get` or `.set` (`GET /stream-info?ask_youtube=true`). That spends a few
units, and only the API token can do it, never a plugin. Up to 0.1.150, your own reads and changes
asked YouTube every time.

**A long stream can run low on quota.** YouTube allows 10,000 API units a day, and live chat uses
most of them: a fresh day covers roughly 5.5 hours of full-speed chat (an estimate). Past that,
the engine reads chat less often, then stops, along with Super Chats, memberships and the
counts. The video keeps going, and so does the chat on screen with Chatwright (2.3.1 or later if
you stream Unlisted). Streaming longer than 6 hours?
[Set `planned_hours`](youtube-sign-in.md#making-it-last) and the engine paces chat to last. More in
[Daily quota](youtube-sign-in.md#daily-quota).

**Older engines spend quota off air.** 0.1.130 and older ask YouTube about once a minute while
the booth is open — around 4,300 of the day's 10,000 units with nothing on air. 0.1.131 fixed
that, except for plugins; those stop in 0.1.132.
