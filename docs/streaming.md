# Encoders and a shaky uplink

An `[[encoder]]` turns the program into video once, and every output that names it gets a copy:
Twitch, YouTube and a recording can all share one encode. This page covers the encoder's
settings and what happens when the upload can't keep up.

## The encoder

```toml
[[encoder]]
id = "stream"
codec = "h264"
width = 1920
height = 1080
fps = 60
bitrate_kbps = 6000
# adaptive_bitrate = true       # the default
# min_bitrate_kbps = 2400       # the default: 40% of bitrate_kbps
```

- **Size and frame rate are yours to pick.** The encoder scales the canvas to its own
  `width` and `height`, so a 1080p canvas can go out at 720p.
- **An encode never runs faster than the canvas.** A 60 fps encode of a 30 fps canvas runs at
  30, since the extra frames would only be repeats. For 60 fps out, set `[canvas] fps = 60`.
  Preflight warns when it happens — "Encoder stream asks for 60 fps but the canvas runs at
  30: it will encode at 30" — once per encoder, never blocking the go-live. `GET /stats`
  shows the real rate as `fps` on each encoder. Both need engine 0.1.94 or later.
- **On an Intel Mac, preflight warns** when the encoders your enabled outputs use add up to
  more than the machine keeps up with: about 1080p60 through VideoToolbox, or 720p30 in
  software. It's a warning, not a refusal — a short show may still hold. There's no such
  check on Linux.
- **`bitrate_kbps`** is the rate it aims for. 0 is refused.

## Riding out a dropout

Wi-Fi drops out for a few seconds. That used to cost hundreds of frames and a reconnect into
the same bad link. Now each destination queues up to **10 seconds** of stream:

- **A dropout shorter than that costs delay, not frames.** The stream falls behind live by
  the length of the dropout, then catches up as the backlog drains.
- **Past 10 seconds it drops video, never audio.** Whole stretches up to the next keyframe
  go, so what's sent always decodes.
- **It reconnects only when the link is dead:** no acknowledgement from the server for 10 s
  past when one was due (15 s at most), a socket error, or a connect that sends nothing for
  5 s.
- **A shared squeeze gets more patience.** When the uplink is too slow for both, one
  destination's connection can take the whole link for seconds while it catches up its
  backlog, and the other gets nothing. While another destination is congested but still
  sending, a destination that's taking nothing gets **25 s** before it counts as dead — a
  reconnect would only queue behind the same squeeze. A squeezed link takes bytes in
  bursts, so the longer patience holds for 10 s after the other destination last looked
  congested. With no congested destination beside it, a dead link still reconnects at 10 s.
  Needs engine 0.1.92 or later; before that, the starved destination reconnected at 10 s.
- **A catch-up leaves room for the others.** While one destination is starved, the rest
  send at most 1.25× the stream's rate, so draining one backlog doesn't shut the other out.
  Pacing holds for 5 s after the last sign of a starved destination. Also 0.1.92 or later.
- **Each destination rides it out on its own.** Twitch struggling doesn't hold up YouTube.

While a destination's backlog is over a second, it stays `live` but reads **congested**: in
the engine's web UI, as `"congested": true` on the output in `GET /stats`, and as
`"link": "congested"` on its unit in `GET /status`. Preflight, Stream Deck and the
obs-websocket API all still treat it as up.

The engine log says when a shared squeeze changes how it behaves:

- `another destination is congested on the same uplink; waiting longer before calling this link dead`
- `no other destination congested; back to the usual patience`
- `another destination is starved; pacing this one's catch-up`
- `no destination starved; pacing off`

## Adaptive bitrate

A dropout passes. A link that's just slower than the stream — a squeeze — doesn't, and the
backlog would grow until it dropped frames. So a stream encoder steps its bitrate down to fit,
then back up once the link clears. It's on by default.

- **It steps down only for a squeeze:** a backlog over a second, on a link that's still
  moving but taking less than the stream, for 5 seconds running.
- **One step down, to whichever is lower:** 80% of what the link is taking, minus 250 kbps
  for audio and RTMP framing, or two-thirds of the current rate. So a link taking 3600 kbps
  gets 2630, and even a gentle squeeze cuts at least a third. Never under `min_bitrate_kbps`.
- **A blackout never steps it down.** A link that takes nothing is a dropout, not a squeeze.
- **It steps back up 15% of `bitrate_kbps` at a time,** after 20 seconds with no congestion,
  at most once every 10 seconds, until it's back at `bitrate_kbps`.
- **A step up that's undone within a minute doubles the wait** before the next one, up to
  160 seconds. A link that can't take the higher rate stops being asked every 20 seconds.
- **A new connection gets 15 seconds to warm up** before its rate counts. TCP starts slow,
  and the first seconds of a go-live look just like a squeeze.
- **`min_bitrate_kbps` is the floor.** Leave it out for 40% of `bitrate_kbps`. It's never
  under 10% of `bitrate_kbps` or 300 kbps, and 0 is refused.
- **Two destinations share one uplink.** At the floor they still need about
  2 × (`min_bitrate_kbps` + 250) kbps between them. Below that the floor can't fit, and the
  stream drops frames rather than disconnecting — on the bench, two 1800 kbps floors on a
  3000 kbps uplink did exactly that. Set the floor to what your worst uplink can carry.
- **Every output on that encoder gets the lower rate.** The encode is shared, so a
  recording made from the stream's encoder records what went out. Give the recording its
  own encoder if it has to stay at full rate. Each encoder reads Program's audio through its
  own channel, so streaming and recording on separate encoders don't take audio from each
  other. Before engine 0.1.102 they did — each got about half, with
  silence in the gaps — so on an older engine, record from the stream's encoder.

Each change is logged with the old and new rate. `GET /stats` shows the rate an encoder is
running at as `bitrate_kbps` on the encoder, below the configured one while it's stepped down.

To turn it off and hold the rate no matter what:

```toml
[[encoder]]
id = "stream"
# ...
adaptive_bitrate = false
```

An encoder that won't take a rate change mid-stream turns adaptive off for itself and says so
in the log.

## Pausing a recording

A paused recording leaves the paused stretch out of the file. It plays straight through —
no gap, no frozen frame — and the audio stays in sync, because audio and video are cut at
the same timestamps and everything after the cut moves back by exactly that much. Streaming
doesn't notice: only the recording pauses.

Use engine 0.1.124 or later. It's been tested in CI, not yet on the bench with the VA encoder — do a
short test recording before you count on it.

!!! warning "Don't pause on engine 0.1.122 or 0.1.123"
    They have the pause, but a recording that shares the stream's encoder can lose footage from
    outside it ([#803](https://github.com/castwright/castwright/issues/803)). Fixed in 0.1.124.

- **API:** `POST /record/pause` and `POST /record/resume`, or `record.pause` and
  `record.resume` over the WebSocket. Both need `record:control`. Pausing a paused recording
  is fine and changes nothing (`"changed": false`); with nothing recording it's a 409.
  Each change is a `record` event with `state` set to `paused` or `resumed`.
- **Recording time:** `GET /live` and every `record` event carry three fields while a
  recording runs (the two times need engine 0.1.123 or later):
  - `recording_paused`: whether it's paused right now.
  - `recording_ms`: the time recorded, pauses left out. It's the same number
    `GetRecordStatus` reports as `outputDuration`, worked out in one place.
  - `recording_paused_ms`: the time paused in all, the pause running now included.

  `recording_ms` and `recording_paused_ms` are left out when nothing is recording. A client
  that connects mid-pause can show the right recording time without having watched the pause
  start.
- **obs-websocket:** `PauseRecord`, `ResumeRecord` and `ToggleRecordPause`, with
  `RecordStateChanged` sending `OBS_WEBSOCKET_OUTPUT_PAUSED` and `…_RESUMED` the way OBS
  does. Nothing recording is 501; pausing twice is 502, resuming when not paused is 503.
  `GetRecordStatus` reports `outputPaused`, and its duration leaves the paused time out.
- **A recording with its own encoder pauses and resumes on the spot.** The cut happens
  before the encoder, so it never sees the paused stretch.
- **A recording of the stream's encoder resumes at the next keyframe** — up to 2 seconds
  later. The stream's encode isn't touched, so the recording waits for a keyframe it can
  start from. Pausing is immediate.
- **A recording of the stream's encoder can start a little early.** Start one mid-stream and it
  begins at the stream's last keyframe, up to 2 seconds before you pressed. Stopping can take up
  to 3 seconds, while the encoder finishes what was on screen before the press.
- **Stopping while paused finishes the file** at the moment you paused.
- **Clips still line up.** The recording's sidecar lists each pause, so a marker after one
  finds its moment in the file. A clip whose window runs into a pause is cut short at it and
  says `clamped`.
