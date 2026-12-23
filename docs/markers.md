# Stream markers

Something just happened on stream — the cap popped, the fix finally worked, chat lost it —
and you want to find it later. Drop a marker. Castwright saves the moment with the stream,
and Twitch gets one of its own too.

Markers are the raw material for clips and VOD chapters after the stream: each one gets a
clip cut from the recording when the stream ends ([Clips](clips.md)) and a chapter in the
[recap](recap.md). Needs engine 0.1.101
or later.

## Dropping one

- **The booth.** **Marker** in the top bar, or ++ctrl+shift+m++, with a note if you want one
  ([Marking a moment](booth.md#marking-a-moment)). Needs a booth newer than 0.1.13.
- **A Stream Deck key.** The **Marker** key drops one with the note set on the key, if any.
- **Anything with a token**, over the API (below) — a script, a plugin.
- **`!clip` in chat**, from the broadcaster, a moderator or a VIP, on Twitch or YouTube:
  `!clip` on its own, or `!clip the cap blew` with a note. Anyone else's `!clip` is ignored.
  It needs a chat plugin relaying that platform's chat ([Chatwright](https://github.com/castwright/chatwright)).

A marker only exists on air. Off air there's no stream to mark, and the API answers 409.

## What's saved

| Field | What it is |
|---|---|
| `offset_ms` | Stream time: how far into the stream, from go-live |
| `at_ms` | Wall time, milliseconds since the Unix epoch |
| `by` | The chatter's display name for `!clip`; the token's id, or `deck`/`api`, otherwise |
| `source` | `api`, `deck` or `chat` |
| `platform` | `twitch` or `youtube`, for a `!clip` |
| `note` | Optional, at most 140 characters — Twitch's limit |
| `twitch` | What Twitch said about its own marker (below) |

Each stream gets its own file beside the stream events, `stream-events/markers/<stream>.jsonl`,
one JSON line per marker. `<stream>` is the stream's id, which is also its go-live time. A
restart mid-stream carries on where it left off.

## The cooldown

`!clip` counts once per cooldown across every chatter — five mods typing `!clip` at the same
moment make one marker, not five. Deck and booth presses never wait on it: the person at the
desk meant it.

```toml
[markers]
cooldown_s = 30   # seconds between two `!clip` markers; 0 turns it off
chat = true       # false ignores `!clip` entirely
```

## Twitch

Every marker also asks Twitch for a stream marker (`POST /helix/streams/markers`), so it shows
up in Twitch's own highlighter. That uses `channel:manage:broadcast`, the same permission as
setting the title, which every Castwright sign-in asks for.

Twitch's answer lands in the marker's `twitch`, and never fails the marker itself:

| `state` | Means |
|---|---|
| `created` | Twitch made one; `id` is its marker id and `position_s` where it sits in the VOD |
| `missing_scope` | The sign-in lacks `channel:manage:broadcast`: sign in to Twitch again |
| `not_live` | Twitch has no live stream to mark (or the channel keeps no VODs) |
| `not_signed_in` | Twitch isn't signed in |
| `off` | Platforms are off on this engine (`CASTWRIGHT_PLATFORMS=off`) |
| `failed` | Twitch refused; `message` says why |

Preflight warns when the Twitch sign-in can't make markers, and `status.platforms.twitch.markers`
says `ready` or `sign_in_again`. YouTube has no marker API, so
YouTube markers are Castwright's only.

## Over the API

```text
markers.get {stream?}            GET  /markers?stream=<id>   state:read
markers.add {note?, source?}     POST /markers               markers:write
event marker {"marker": …}                                   state:read
```

`markers.get` without `stream` gives the stream on air, else the last one with markers, plus
every stream that has any (`streams`). `markers.add` answers once Twitch has, with the marker
and Twitch's part. `source` is `api` (the default) or `deck`; `chat` is only for `!clip`.
The `marker` event goes out when a marker is dropped and again when Twitch answers.

`markers:write` drops markers and does nothing else. The deck's Marker key on a scoped token
also wants `state:read`, so it knows when it's on air.
