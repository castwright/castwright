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
