# Uploading recordings

Stream ends → the recording goes up on its own. The video to YouTube, the audio to SoundCloud
and Mixcloud, with the title, chapters and tracklist filled in.

It needs engine 0.1.138 or later and a recording output (`[[output]]` with
`kind = "recording"`) that was running during the stream. Nothing uploads until you add an
`[[upload]]`.

!!! warning "Not tried against a real account yet"
    It's tested against stand-ins for all three sites, not the sites themselves. Keep your
    first upload private and check it before you count on this.

!!! warning "Engines 0.1.138 and 0.1.139 upload whole recording files"
    Engines 0.1.140 and later [trim the upload to the stream](#only-the-stream-goes-up). These two don't: if
    the recording was running before you went live or after you ended, that footage goes up too.
    On those, start recording when you go live, or keep `privacy` on `private` and check the
    video before you publish it.

## Set it up

Add one `[[upload]]` per place, then restart the engine:

```toml
[[upload]]
id = "yt"
site = "youtube"              # youtube, soundcloud or mixcloud
privacy = "private"
title = "{title} ({date})"    # the default
description = "{chapters}"    # the default
tags = ["dj set", "live"]

[[upload]]
id = "sc"
site = "soundcloud"
description = "{tracklist}"

[[upload]]
id = "mc"
site = "mixcloud"
description = "Recorded {date}."
```

| Key | What it does |
|---|---|
| `id` | Your name for it: letters, digits, `-` and `_`. Each one needs its own. |
| `site` | `youtube`, `soundcloud` or `mixcloud`. |
| `enabled` | `true` by default. `false` skips it when a stream ends; you can still queue it by hand, from the [booth](booth.md#uploads) or the [API](#from-the-api). |
| `privacy` | Who can see it. See the table below. |
| `title`, `description` | [Templates](#titles-and-descriptions). |
| `tags` | A list. Mixcloud takes five at most. |
| `trim` | `stream` by default: only the time you were live goes up. `none` uploads the recording files whole. [More below](#only-the-stream-goes-up). Needs engine 0.1.140 or later. |

You don't need `audio_only`: it's always on for SoundCloud and Mixcloud, always off for YouTube,
and a config that says otherwise is a problem.

An `[[upload]]` with a mistake in it is left out, and the engine logs why at start. The others
still work.

**Every site starts as private as it gets:**

| Site | Takes | Default |
|---|---|---|
| YouTube | `public`, `unlisted`, `private` | `private` |
| SoundCloud | `public`, `private` | `private` |
| Mixcloud | `public`, `unlisted` | `unlisted` — it has no private setting for uploads |

## Only the stream goes up

With `trim = "stream"`, the upload runs from going live to ending the stream, even if the recording
started earlier or carried on after. Needs engine 0.1.140 or later.

- **Video starts a touch early** — up to 2 seconds before you went live. Without re-encoding, a
  video can only be cut at certain frames, so the engine picks the last one before go-live rather
  than lose the start of your stream. If something can't be seen, don't have it on program in those
  last two seconds.
- **Audio is exact** to about a fiftieth of a second.
- **Your recording isn't cut.** The trimmed copy is a separate file.

**It can only trim a recording it has timing for.** The engine writes a small timing file beside
each recording. If that's missing, the files go up whole, and the upload's `note` in the
[API](#from-the-api) says so. Booth 0.1.27 and later show it under the upload. So don't delete those files, and
keep `privacy` on `private` if footage from outside the stream would be a problem.

Trimming has been checked on a real recording from a test engine. The upload itself still hasn't gone to
a real site.

## Sign in

### YouTube

Nothing new to do. The [YouTube sign-in](youtube-sign-in.md) you stream with covers uploads.

**Check the visibility of your first upload.** Google used to keep uploads private when they came
from a project YouTube hadn't audited, and yours probably hasn't been. Its
[audit page](https://developers.google.com/youtube/v3/guides/quota_and_compliance_audits) now
says public and unlisted uploads work without one. We haven't tried it on a real account. If a
video comes out private anyway, change it in YouTube Studio.

### SoundCloud and Mixcloud

Each needs an app of your own on the site, with this redirect URI registered on it exactly:

```text
http://127.0.0.1:8977/callback
```

Then, on the engine's own machine:

```bash
castwright-engine soundcloud-login
```

```bash
castwright-engine mixcloud-login
```

Each asks for the app's client ID and secret, then opens the site's sign-in page in a browser.
The sign-in is kept in your keyring. If port 8977 is taken, put another one after the command
(`soundcloud-login 9000`) and register that redirect instead.

It has to be a browser on the engine's machine, because the site sends the answer back to
`127.0.0.1`. Signing in from another computer won't work.

## Titles and descriptions

| Placeholder | Becomes |
|---|---|
| `{title}` | The stream's title as it was last read from the platform, or `Stream` if it never was |
| `{date}`, `{time}` | When the recording started, in the machine's local time |
| `{duration}` | How long the upload is, like `1h 23m` |
| `{chapters}` | The [recap's chapters](recap.md#chapters), one `0:00 Title` line each |
| `{tracklist}` | The [CDJ tracklist](dj.md), one `0:00 Artist – Title` line each |

Chapters and tracks are timed from the start of the uploaded file, so they still line up when
the recording started before the stream or was paused.

For a real brace, double it: `{{` or `}}`. Any other `{name}` is a mistake, and that `[[upload]]`
is left out.

**Too long gets cut to fit.** YouTube takes 100 characters of title, 5,000 bytes of description
and 500 characters of tags. It also refuses `<` and `>`, so they become `‹` and `›`. Mixcloud
takes 1,000 characters of description. Mixcloud also gets the tracklist as its own timed
sections, or the chapters when there's no tracklist.

## What happens after a stream

- **One upload at a time, oldest first, never while you're live.** Going live stops a running
  upload on the spot and puts it back in line. Your uplink belongs to the stream.
- **It waits for the recording to stop.** If you end the stream and keep recording, the upload
  holds until those files are finished.
- **Nothing's re-encoded.** Hour-long files are joined and trimmed as they are, and the audio is
  copied out to an M4A. The files it makes go in an `uploads` folder inside your recording folder, so
  leave room for a second copy of a long stream. They're deleted once no upload needs them. Your
  recordings are never touched.
- **A restart doesn't lose the line.** YouTube carries on from where it stopped. SoundCloud and
  Mixcloud can't, so those start again.
- **Your live video isn't replaced.** If you streamed to YouTube, the broadcast's own replay
  stays, and the upload is a second video.

**When one fails:**

| What went wrong | What the engine does |
|---|---|
| The network, a site error, a rate limit | Waits and tries again, a minute at first and longer each time. It gives up after five tries. |
| YouTube's uploads for the day are used up | Waits an hour and looks again. YouTube takes 100 a day, and they don't touch the quota chat and going live use. |
| Not signed in, or the site refused it | Fails at once and says why. Fix it, then press **Retry** in the [booth](booth.md#uploads). |
| `no recording holds this stream` | There's nothing to upload: no recording output was running. |
| `couldn't make the file to upload: the join stalled: nothing written for 60 s` | Putting the file together got stuck, so nothing was sent. Press **Retry**. Engines up to 0.1.144 don't have this message: a trimmed upload that got stuck there could sit for up to 6 hours. |

**If the mistake was in the `[[upload]]`** — wrong privacy, a title you don't like — fix the config,
restart the engine, then retry. The upload picks up the new settings and starts over. On engine
0.1.139 and older, a retry keeps the settings the upload was first queued with.

## From the API

The booth's [Uploads panel](booth.md#uploads) does all of this with buttons.

| HTTP | WebSocket | Scope | |
|---|---|---|---|
| `GET /uploads` | `uploads.list` | `events:read` | Every upload, newest first, with the destinations and any config problems |
| `POST /uploads/queue` | `uploads.queue` | `admin` | Queue a stream that has ended: `{stream?, destination?}` |
| `POST /uploads/{id}/retry` | `uploads.retry` | `admin` | Put a failed or cancelled upload back in line |
| `POST /uploads/{id}/cancel` | `uploads.cancel` | `admin` | Cancel one that's waiting, running or failed |

- **`uploads.queue`** takes the newest stream when you leave out `stream`, and every enabled
  destination when you leave out `destination`. Name a destination and it's queued even with
  `enabled = false` — a good way to do a first private test. A failed or cancelled upload of the
  same stream is replaced, and its id comes back under `replaced`. One that's waiting, running or
  done stays, and that destination comes back under `skipped` with the reason.
- **`uploads.retry`** reads the destination's config again. If the privacy, title, description,
  tags, trim or site changed, the upload starts over. If not, YouTube carries on from where it
  stopped. It's a 409 when the `[[upload]]` is gone from the config or has a mistake in it.
- **A job's `state`** is `queued`, `preparing`, `uploading`, `done`, `failed` or `cancelled`.
  While it waits, `waiting` says what for: `live`, `recording`, `quota` or `retry`.
- **The `upload` event** (`events:read`) carries `{"job": …}` each time one changes state, and
  `{"id", "progress": {"sent", "total"}}` at most once a second while it uploads. `{"removed": id}`
  means a new upload replaced that one.

Cancelling a failed upload, replacing one and re-reading the config all need engine
0.1.140 or later.

Finished uploads drop off the list after 30 days.

## Not yet

- **Mixcloud and M4A.** Mixcloud doesn't document which audio formats it takes. If it refuses
  M4A, uploads there won't work until the engine can make an MP3.
- **Uploading [clips](clips.md).** This is the stream's recording only.
