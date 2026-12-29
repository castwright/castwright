# Clips

You dropped a marker when the cap popped. After the stream, Castwright cuts a clip around it
from the local recording — and, if you set up a layout, a vertical one for Shorts, Reels and
TikTok. Then you review them: keep, trim or drop. **Nothing uploads.** The clips sit in a
folder until you do something with them.

Needs a recording output (`[[output]]` with `kind = "recording"`) and stream markers
([Stream markers](markers.md)). Going live records too, so a normal stream has both.

Needs engine 0.1.109 or later; trimmed files need engine 0.1.117 or later. The cut,
the vertical crop and the trim have been checked on the bench with a real recording (engine 0.1.143).

## When clips get cut

- **When a stream ends** — an end that ends the broadcast, not a stop that keeps it — after
  `auto_delay_s` (two minutes by default). A quick restart, a dropped stream that comes
  back, or the next stream starting inside that window skips the cut; the next stream end
  cuts everything still missing, from every stream. The cut runs in the background; the
  booth and the review page hear a `clips` event per clip.
- **On demand**, with `clips.cut` (below) — a whole stream again, or one marker. Re-cutting
  keeps the review decisions.

Never while live. The cut decodes and encodes, and the stream's encode gets the machine. If
the stream goes live while a cut is running, the cut stops at once — mid-clip if it has to.
The clips already finished stay; the one it was on is thrown away, half-written files and
all, and gets cut after the next stream ends. The `clips` event says
`"paused": true, "reason": "live"`.

## What a clip is

A window of the recording around the marker: `before_s` before it, `after_s` after it. A
marker is dropped *after* the moment, so most of the clip comes before.

The recording is matched to the marker by wall time. Each recording writes a small sidecar
when it starts (`castwright-<started>.json`, beside its `.mkv` files) with the exact start
time. A recording from before this change has no sidecar, so it's placed by its first file's
modification time minus its length — close, but trust the sidecar more.

A paused recording doesn't hold the paused stretch, so its sidecar lists each pause too, and
the files are laid on wall time around them. A window that runs into a pause is cut short at
it, and the clip says `clamped`. Pausing needs engine 0.1.122 or later — see
[Pausing a recording](streaming.md#pausing-a-recording).

A recording is split into hour-long files that pick up exactly where the last one left
off, so a window that runs past the edge of one file carries on into the next — the clip is
cut from both and joined, with no seam. A trim across the split is cut again from both too.
Engine 0.1.124 and older cut the clip short at the edge instead, and say `clamped`.

A real gap isn't bridged. If the recording stopped and a new one started (by hand, or the
engine restarting it after a failure), the stretch between them was never recorded, and
neither was a pause. A window that runs into a gap is cut short at it and the clip says
`clamped` — same as when the recording started after the moment you wanted. Joining across
the gap would make the clip look whole while its timeline skipped, and a trim's points
would land in the wrong place.

The cut is exact — decoded and re-encoded, not snapped to keyframes. Clips are MP4
(H.264 + AAC), 8 Mbps, `faststart` so a browser plays one before it's all loaded.

## Trimmed files

Save a trim and it gets rendered into its own file — and a vertical one too, when the clip
has a vertical version. The original clip stays as cut, next to it.

- **Cut again from the recording**, not from the clip. The trim maps back onto the
  recording by wall time, the same way the clip did, so it's encoded once — no second
  generation of compression. Only when the recording can't hold the whole trim any more
  (moved off the machine, deleted) does it re-encode the cut clip instead, and the render
  says `from: "clip"` so you know.
- **Same encoder as the cut**: VA on Linux, VideoToolbox on a Mac, `x264enc` otherwise. The
  vertical one uses the scene's layout as it stands now — change the layout, and the next
  trim follows it.
- **In the background, one job at a time.** Trims queue behind any cut that's running, and
  the review page shows each one as it goes: queued, rendering (with a progress bar),
  ready, or failed with the reason.
- **Never while live** — the same rule as the cut. A trim saved while live waits, queued,
  and renders after the stream ends (after `auto_delay_s`, with the cut — and with
  `auto = false` too, since you asked for it). Going live
  mid-render stops it at once, throws away the half-written files and queues it again.
- **A new trim replaces the old files whole.** It renders into `.part` files and only takes
  the real names once both are done, so the trimmed file on disk is always a complete one —
  the old trim until the new one's ready. Saving the same trim again doesn't re-render.
- **Keep or Drop removes the trimmed files.** Keep means the whole clip; drop means none of
  it. The clip itself stays either way.
- **Cut again re-renders the trim**, since the trim's points are from the clip's start and
  the clip just changed. If the new clip's too short for the trim, the render fails and says
  so — trim it again.

A failed render stays failed until you save the trim again.

## Vertical clips

A vertical clip is 1080×1920: regions of the frame stacked top to bottom. The usual repair
bench shot — scope on top, face cam below:

```toml
[[clips.vertical]]
scene = "bench"
regions = [
  { x = 0,    y = 0, w = 1280, h = 720 },  # the scope, top
  { x = 1280, y = 0, w = 640,  h = 360 },  # the face cam, below
]
```

The rules:

- **Regions are in canvas pixels** — `[canvas]`'s width and height — whatever size the
  recording was encoded at. A 1280×720 recording of a 1920×1080 canvas is scaled to match.
- **One layout per scene.** The scene is the one on program when the marker was dropped, from
  the stream's timeline. A layout without `scene` covers every scene that has none of its own.
  No layout for the scene: no vertical clip, just the one as recorded.
- **Each region gets a share of the height** in proportion to its own height at 1080 wide.
  Two 16:9 regions get 960 each.
- **Nothing stretches.** A region whose shape doesn't match its slot is cropped around its
  centre to fit. In the example above both regions are 16:9 in 1080×960 slots, so each loses
  some of its sides. Pick regions near their slot's shape and less gets cropped.
- 1 to 4 regions, each at least 16×16, inside the canvas.

## Encoding

The cut decodes in software and encodes with the same encoder choice as everything else:
VA (`vah264enc`) on Linux with the encode block, VideoToolbox on a Mac, `x264enc` otherwise.

## Config

```toml
[clips]
before_s = 30      # seconds before each marker (default 30, at most 300)
after_s = 15       # seconds after it (default 15, at most 300)
auto = true        # cut when a stream ends; false cuts only on demand
auto_delay_s = 120 # wait this long after the end first (default 120, at most 3600)
# dir = "/path"    # where clips go; default `clips/` in the first recording output's folder

[[clips.vertical]]
scene = "bench"    # leave out for every scene without a layout of its own
regions = [{ x = 0, y = 0, w = 1280, h = 720 }, { x = 1280, y = 0, w = 640, h = 360 }]
```

The config is checked like the rest of it: an unknown scene, a region off the canvas, or two
layouts for one scene is refused with the reason.

## Where they go

One folder per stream (the stream's id, which is its go-live time):

```text
<recording folder>/clips/<stream>/
  marker-1.mp4
  marker-1-vertical.mp4
  marker-1-trim.mp4            # the trim, once rendered
  marker-1-vertical-trim.mp4
  marker-2.mp4
  clips.json                   # every clip, the review's decisions and the trims' renders
```

## The review page

`/overlays/clips?token=<token>` lists a stream's clips, newest stream first, with both
versions playing in the page. For each one:

- **Keep** or **Drop**.
- **Trim** — set new in and out points (type them, or "here" at the playhead), **Play trim**
  to check, then **Trim** to save them. The trimmed file renders in the background; the page
  shows its progress, then plays the trimmed versions beside the originals.
- **Cut again** — re-cuts that marker with the config as it stands now.

The decision is saved in `clips.json`. Deciding and cutting need a token with `admin` (the
engine's API token); the overlay token can watch but not decide.

| Option | Default | What it does |
|---|---|---|
| `stream` | `0` | Which stream: its id from `/clips`. `0` is the newest with clips. |

## Over the API

```text
clips.list {stream?}                         GET  /clips?stream=<id>     events:read
clips.cut {stream?, marker?}                 POST /clips/cut             admin
clips.decide {stream, marker, action, in_ms?, out_ms?}
                                             POST /clips/decide          admin
GET /clips/<stream>/<file>                   the clip file, byte ranges  events:read
event clips                                                              events:read
```

- `clips.list` without `stream` gives the newest stream with clips, plus every stream that has
  any (`streams`), whether a cut is running (`cutting`), the trim rendering right now
  (`rendering`: `{stream, marker, progress}`) and whether you're live.
- `clips.cut` answers at once with the stream and how many markers it'll cut, then cuts in the
  background. Without `stream`, the newest stream with markers. 409 while live or while
  another cut runs.
- `clips.decide` takes `action` `keep`, `drop` or `trim`. A trim's `in_ms` and `out_ms` are
  from the clip's start, at least a second apart, inside the clip. A trim queues its render
  and answers at once.
- The `clips` event carries `{stream, clip}` for each clip cut or decided and each step of a
  trim's render, and `{stream, done: true, count, error?}` when a stream's cut ends — with
  `paused: true` and `reason: "live"` when going live stopped it. While a trim renders:
  `{stream, marker, progress}` (0–100, every 5 %), and `{stream, marker, paused: true,
  reason: "live"}` if going live stops it.

A clip in the list:

| Field | What it is |
|---|---|
| `marker` | The marker's id in its stream |
| `at_ms`, `offset_ms` | When the marker was dropped: wall time, and stream time |
| `by`, `note` | From the marker |
| `scene` | On program when it was dropped |
| `covers` | `{from_ms, to_ms}`: the wall time the clip covers |
| `marker_in_ms` | Where the marker sits in the clip |
| `duration_ms` | The clip's length |
| `clamped` | Shorter than asked: the recording didn't hold all of it (started late, ended early, or paused or stopped inside the window) |
| `file`, `vertical` | The files in the stream's folder |
| `error` | Why there's no clip (or no vertical one) |
| `decision` | `{action, in_ms?, out_ms?, at_ms}` once reviewed |
| `render` | A trim's own files: `{state, in_ms, out_ms, file?, vertical?, from?, error?, at_ms}` |

`render.state` is `queued`, `rendering`, `ready` or `failed`. `file` and `vertical` are set
once it's ready; `from` is `recording` or `clip`. A ready render with an `error` has its
landscape file but not the vertical one.

## Not yet

- Uploading clips. The decisions and the trimmed files are there for whatever does it next.
  The full stream can go up by itself: [Uploading recordings](uploads.md).
