# DJ streams

On a DJ stream the question in chat is always the same: what's this track? Castwright reads
the answer straight off the Pioneer CDJs over Pro DJ Link — the deck that's on air, its title,
artist and BPM — puts it on the data channel for an overlay, answers `!id` in chat, and keeps
the set's tracklist so the [recap](recap.md) can turn it into YouTube chapters.

Needs engine 0.1.121 or later. **It hasn't been tried against real CDJs.** The packet
handling is tested in CI against fixtures written from the published protocol analysis, not
captures off real players. See [Testing with the CDJs](#testing-with-the-cdjs).

## How it works

The engine joins the DJ Link network as a player — the same trick beat-link and rekordbox's
own tools use. It broadcasts a keep-alive as player 7 (by default) every 1.5 seconds, so the
CDJs start sending it their status about five times a second. From each status packet it reads
the deck number, whether it's playing, on air and tempo master, the BPM and pitch, and the
loaded track's rekordbox id and slot.

The id isn't a title. For that it asks the dbserver on the player whose media the track is on
(TCP 12523) — once per track, on a separate thread, with a 3-second timeout. A deck playing
from another player's USB is asked about on that player.

**Which deck is now playing**, in order:

1. A deck that's playing a loaded track and is on air. The on-air flag comes from a DJM mixer
   over the same network; with no DJM, no deck has it, and any playing deck counts.
2. Of those, the tempo master.
3. With no master among them, the deck already showing stays. Otherwise the lowest number.

A track rekordbox didn't analyse (a CD, an unanalysed file) has no title to ask for: it shows
as `Unknown track`, with its BPM. So does one whose dbserver didn't answer.

## When it runs

`[dj] enabled = true` first — off by default, so the engine never touches UDP 50000–50002
unless you ask. Then either of these, checked every 5 seconds:

- **A DJ stream.** You're live (a stream is open), and the stream's title has `DJ` as a whole
  word, in capitals: `DJ set: garage` and `Friday night DJ` count, `DJing tips` and `dj set`
  don't.
- **A radio that follows the CDJs.** A `[[radio]]` with `now_playing = "cdj"` (the default) is
  connecting, live or reconnecting — video stream or not, whatever its title. Starting or
  stopping a radio checks again at once. That's the radio-only DJ show: no video, and Now
  Playing still follows the decks. Needs an engine newer than 0.1.140.

**Never on a bench stream.** A title with the `[bench] title_keyword` (`BENCH`) doesn't count
as a DJ stream, even if it also says DJ. A CDJ radio still runs the listener then.

It's one listener either way: a DJ stream and a radio share it, and it stops when neither
needs it. Then it closes its sockets and clears the `dj.*` keys.

**The tracklist and `!id` stay with the DJ stream.** While the listener runs for a radio alone
(no stream, or a stream that isn't a DJ one), the radios and the `dj.*` keys get the track,
but nothing joins a tracklist and `!id` stays quiet.

## Now playing on an overlay

Data keys, written by `dj`, on air by default (`dj.*` is on the default whitelist):

| Key | Example | |
|---|---|---|
| `dj.playing` | `true` | `false` when nothing is |
| `dj.title` | `Drum Machine Ballet` | `Unknown track` when there's no title |
| `dj.artist` | `Señora Bassline` | `""` when there's no artist |
| `dj.line` | `Señora Bassline – Drum Machine Ballet` | Ready to show as one line |
| `dj.bpm` | `130.0` | With the pitch on it, to a tenth |
| `dj.deck` | `2` | The player number |

Put them in a text source with `{{key}}` placeholders (`Now playing: {{dj.line}}`), the same
way as `nowplaying.*`. They change when the deck or track does; the BPM follows the pitch
fader.

An [internet radio](radio.md#from-the-cdjs) output that's live gets each track's title too.

## `!id`

Anyone in chat, either platform. `!track` and `!song` work too.

```text
viewer: !id
castwright: @viewer now playing: Señora Bassline – Drum Machine Ballet (130 BPM)
```

- Only while it runs: a DJ title, not a bench one, `[dj] enabled`.
- One answer per `cooldown_secs` (20) per platform. Moderators and the broadcaster skip it.
- Nothing playing: it says so.

Replies go out through the platform's chat plugin (its `chat.send` action), like `!points` and
`!volts`. No chat plugin for a platform, no replies there.

## The tracklist

A track joins once it's been now playing for `min_play_secs` (30), at the time it started. That
keeps a cue check on the headphones deck out of it. Play a track twice and it's there twice.

Each stream's list is in `<stream events>/tracklists/<session>.jsonl`, one line per track:

```json
{"at_ms": 1798008183090, "deck": 2, "title": "Drum Machine Ballet", "artist": "Señora Bassline", "rekordbox_id": 4660, "player": 2}
```

After the stream, the [recap](recap.md#chapters) makes each track a chapter titled `Artist –
Title`, so `recaps.post` writes them into the YouTube VOD description. Tracks outrank scene
changes and markers when two land within 10 seconds. The engine log has a line for each track
as it joins (`dj: on air`).

## The API

```text
dj.get                         GET /dj         data:read
← {"enabled", "running",
   "now_playing": {"deck", "track": {"player", "slot", "kind", "id"}, "title"?, "artist"?,
                   "bpm"?, "pitch_percent", "master", "on_air"} | null,
   "tracklist": [{"at_ms", "deck", "title"?, "artist"?, "rekordbox_id", "player"}, …]}
event dj.track                 {"now_playing": … | null}, when the deck or track changes
```

`tracklist` is the open stream's. The overlay token can read both.

## Config

```toml
[dj]
enabled = true
title_keyword = "DJ"       # whole word, case and all; "" runs on any title (never a BENCH one)
interface = ""             # this machine's IPv4 on the CDJs' network; "" finds it
broadcast = ""             # where keep-alives go; "" is the interface's /24 (169.254.255.255 on link-local)
mac = ""                   # the keep-alive's MAC; "" makes a local one from the address
player_number = 7          # 5–15 keeps clear of the decks; 7+ with six CDJ-3000s
min_play_secs = 30         # how long before a track joins the tracklist
cooldown_secs = 20         # !id, per platform
```

All optional except `enabled`. A bad `[dj]` is a warning at start and leaves DJ streams off.

`interface` empty means: the address this machine uses to reach the first player it hears. Set
it if the machine has Wi-Fi and Ethernet on different networks and picks the wrong one.

## Testing with the CDJs

What's needed: the machine running the engine on the same network as the CDJs (the DJM's or a switch's spare
port), the CDJs linked (the Link light on, or the players showing each other's USB), and a USB
or SD stick prepared in rekordbox.

1. **Free the ports.** Quit rekordbox, Beat Link Trigger and anything else that talks DJ Link
   on that machine — they hold UDP 50000–50002 and the engine can't bind them. The log says `dj:
   can't listen for the CDJs: Address already in use` if one's still running.
2. **Config.** Add `[dj] enabled = true`. If the machine has more than one network up,
   set `interface` to its address on the DJ network (`ipconfig getifaddr en0` on a Mac, `ip -4 addr`
   on Linux).
3. **Title and go live.** Set the title to something with `DJ` in it and go live (a test
   stream is fine). Within 5 seconds the log has `dj: listening for the CDJs`,
   then `dj: found a Pro DJ Link device` once per player and mixer.
4. **Play a track** on one deck with the channel fader up. Within a couple of seconds `GET
   /dj` shows it with its title, and `dj.line` changes. If the title is `Unknown track`, look
   for `dj: no title from the dbserver` in the log.
5. **Check the deck pick.** Start a second deck with its fader down: now playing stays on the
   first. Bring the fader up and hand tempo master over: it moves.
6. **`!id`** in chat on both platforms; again inside 20 seconds as a viewer to see the cooldown.
7. **Let three tracks play** over 30 seconds each, end the stream, and check the recap's
   chapters (`GET /recaps/{session}`) and `<stream events>/tracklists/`.

If no status arrives (devices found but nothing else), the CDJs aren't sending to the engine:
check `player_number` doesn't clash with a deck (the log warns), try `mac` with the machine's
real Ethernet MAC address, and capture with Wireshark (`udp portrange 50000-50002`). Captured packets make
better test fixtures than the ones in `crates/castwright-core/src/dj/fixtures/` — swap them in.
