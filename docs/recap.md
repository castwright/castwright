# Stream recap and VOD chapters

The stream's over and you want two things: who showed up, and chapters on the YouTube VOD so
people can jump to the part where the cap blew. Castwright keeps a timeline while you're live
and works both out when the stream ends. Nothing posts by itself — you look it over, fix what
you like, and post when you're ready.

Needs engine 0.1.102 or later.

## What's in a recap

Everything comes from what the engine already recorded. Nothing's invented.

- **New followers**, **new subs and members** (resubs and milestones too — a gifted sub
  credits the gifter, not the person who got it), **new Patreon patrons**.
- **Gifters**, the stream's leaderboard, and **raiders** with how many viewers they brought.
- **Bits**, and **tips by platform**: Super Chats and Stickers, donations, and money per
  currency, never converted.
- **Goals**, each as it stood when the stream ended, and whether it reached its target.
- **Top chatters** — who sent the most chat messages, most first. See below.

Names follow the credits' rules: test events, refunds, events a moderator removed and gift
recipients don't earn a name. Money a removed viewer sent still counts — it was real.

## Top chatters

Chat text is never written to disk. What is, per stream, is a count: platform, user id,
display name, how many messages, and when the first and last were. Never the message itself,
not even its id. System lines (raid notices, mode changes) don't count.

- **Ten by default**, most messages first. A tie goes to whoever started chatting first.
- **The broadcaster is never one** — it's your own chat.
- **Bots are left out** by an ignore list, matched against login, display name or user id,
  case doesn't matter. The default covers Nightbot, StreamElements, Streamlabs, Moobot,
  Fossabot, WizeBot, SoundAlerts and Sery_Bot. Setting your own list replaces the default, so
  copy those in if you still want them gone.
- **Everyone is counted**, bots included; the ignore list applies when the recap is worked
  out. Change it mid-stream and the live recap follows. A recap already saved keeps what it
  had.

```toml
[recap]
top_chatters = 10   # 0 to 50; 0 leaves them out
ignore_chatters = ["nightbot", "streamelements", "streamlabs", "moobot", "fossabot",
                   "wizebot", "soundalerts", "sery_bot"]
```

Only chat while a stream's open counts — from go-live to the end that ends the broadcast.
The counts are saved every 15 seconds while they change and at the end, not once per message,
so a crash costs a few seconds of counting. [Points](points.md) read the same counts after an
engine restart, so viewers keep earning without having to chat again.

The Twitch draft names the top three ("most chatty"); the Discord draft lists them all with
their counts. Streams from before this have no counts and no top chatters. Needs engine
0.1.120 or later.

### How long the counts are kept

**`top_chatters = 0` hides the list, not the counting.** The counts are still written, because
points use them too. They name your viewers, and out of the box they're kept until you delete
them. Two settings change that (engines newer than 0.1.135):

```toml
[recap]
count_chatters = false    # don't count anyone; true by default
keep_chatters_days = 30   # delete a stream's counts 30 days after it started; 0 keeps them
```

- **`count_chatters = false`** writes nothing about who chatted, so there are no top chatters.
  [Points](points.md) still work, but after an engine restart mid-stream viewers have to chat
  again before they earn. Turn it off mid-stream and what's already in that stream's file
  stays; everything after that isn't written.
- **`keep_chatters_days`** looks once an hour, and never touches the stream that's open. Only
  the counts go. A saved recap keeps the top chatters it named, along with its followers, subs
  and the rest.

To drop one stream's counts by hand, delete its `<session>.chatters.json` once the stream's
over.

## Chapters

Chapters come from the scenes you switched to, the [markers](markers.md) you dropped and, on a
DJ stream, the [tracklist](dj.md#the-tracklist) the CDJs gave. YouTube
only takes a description as chapters when the first is at `0:00`, there are at least three, and
each is at least 10 seconds, so the list is built to those rules.

- **A marker is a chapter**, at the moment you dropped it, titled with its note. When a marker
  and a scene change land too close together, the marker wins.
- **A track is a chapter** on a DJ stream, at the moment it became now playing, titled
  `Artist – Title`. Tracks outrank markers and scenes when two land too close together.
- **A scene you were on for less than `min_chapter_secs`** (60 by default) folds into the
  chapter before it, so a quick hop to the BRB slate doesn't become a chapter.
- **The auto switcher's flips don't make chapters** unless you ask for them — the scope arm
  swinging in and out would bury everything else.

```toml
[recap]
min_chapter_secs = 60          # 10 or more
auto_switch_chapters = false   # true makes the auto switcher's flips chapters too
```

### A stop that keeps the broadcast

Stop mid-stream without ending the broadcast (a QA stop) and the encoder's output has a gap.
Each platform's VOD treats that gap its own way, so the recap keeps a chapter list per VOD
under `vods`, each starting at `0:00` and each held to YouTube's rules on its own. Needs engine
0.1.119 or later; before that there's one list, and chapters after the gap can sit a little off.

- **YouTube** — the next go-live goes back to the broadcast that's still on air, so it's one
  video. The VOD is taken to keep the gap in its clock: chapters after the restart sit at wall
  time from the first go-live. If the go-live lands on a **new** broadcast (the old one was
  ended in Studio), that video gets its own list from `0:00`, and posting writes each video
  its own chapters.
- **Twitch** — if you dropped a [marker](markers.md) after the restart, Twitch's answer says
  where its VOD is, and that wins: a new VOD, or the same one with the gap in or out. With no
  marker, a gap over `twitch_new_vod_secs` is taken as a new VOD, and a shorter one as the same
  VOD with the gap cut out. Twitch has no description chapters — the list is there to read
  or paste.

```toml
[recap]
youtube_gaps = "kept"          # "cut" if your YouTube VODs skip the gap
twitch_gaps = "cut"            # "kept" if your Twitch VODs hold the gap
twitch_new_vod_secs = 30       # a longer gap with no marker to go by is a new Twitch VOD
```

Those three are best guesses, not platform guarantees — neither platform documents what a
VOD does with a reconnect, and Twitch's behaviour shifts with how long the gap was. Each gap
is named in the VOD's `chapter_notes` with how it was counted and whether that was measured or
assumed. If a VOD disagrees, flip the setting and the recap follows. The recap's own
`chapters` and the YouTube draft are the first YouTube VOD's.

## Drafts

Each recap comes with three drafts:

- **YouTube** — the chapter lines for the VOD description.
- **Twitch** — one chat message, 500 characters at most.
- **Discord** — one message in Markdown, 2000 characters at most.

Edit any of them and the edit sticks until you clear it. The Twitch and Discord drafts are text
to copy — Castwright doesn't send them anywhere.

## Posting the chapters

Posting writes the YouTube draft into the VOD's description, inside a marked block:

```text
--- Chapters ---
0:00 Intro
4:12 Bench
...
--- End of chapters ---
```

An existing block is replaced; with none, it's added at the end. The rest of the description
isn't touched. The draft is checked against YouTube's chapter rules first, and posting is
refused while you're live.

It costs 51 units of the YouTube API's daily quota per video. A block that hasn't changed isn't
written again, and the answer's `changed` says which ones were.

## The recap page

`/overlays/recap` shows a stream's recap, read-only, with the overlay token
(`castwright-engine overlay-token`). Options:

| Option | Default | What it does |
|---|---|---|
| `session` | `0` | Which stream: its session id from `/recaps`. `0` is the newest. |
| `drafts` | `off` | `on` shows the Twitch and Discord drafts too. |

## Over the API

```text
recaps.list                      GET  /recaps                   events:read
recaps.get {session}             GET  /recaps/{session}         events:read
recaps.edit {session, youtube?, twitch?, discord?, clear?: [...]}
                                 POST /recaps/{session}         admin
recaps.post {session, video_id?} POST /recaps/{session}/post    admin
event recap                                                     events:read
```

`recaps.list` is newest first, with the live stream on top. While live, `recaps.get` works the
recap out fresh each time. `recaps.get` also says why YouTube wouldn't take the draft as
chapters, if it wouldn't (`youtube_check`). `recaps.post` writes to each of the stream's
YouTube videos, or just `video_id`: the draft to the first VOD's videos (and any video the
recap doesn't know), a later VOD's own chapters to its videos. The `recap` event goes out when
a recap is saved, edited or posted.

Each stream's timeline is in `<stream events>/recaps/<session>.timeline.jsonl`, its chatter
counts in `<session>.chatters.json`, and its recap in `<session>.json` beside them, saved when
the stream ends and before goals start over.

The chatter counts file:

```json
{"version": 1, "session": 1765051200000, "chatters": [
  {"platform": "twitch", "user_id": "1234", "display": "Fen", "login": "fen",
   "messages": 42, "first_ms": 1765051260000, "last_ms": 1765054000000}
]}
```

`broadcaster: true` marks your own account. `summary.top_chatters` in a recap is
`[{platform, display, messages}]` — no user ids, no times. `not_recorded` is empty now; it
stays in the shape for older clients.

## Not yet

- Recap and drafts in the booth.
