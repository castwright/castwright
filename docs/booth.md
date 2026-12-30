# Using the booth

The booth is the window you run the show from. [Getting started](getting-started.md) got you
installed and through one test push; this page walks through every part of the booth and what
each control does during a show.

One thing to keep in mind throughout: the booth runs no media. Every button sends a request to
the engine, and every panel draws what the engine reports. Close the booth mid-stream and the
stream keeps going. Open a second booth on another machine and both show the same show.

<!-- screenshot: the whole booth window in its default layout, connected and live -->

## Connecting to an engine

### On this machine

Open the booth and it connects by itself. When it starts it looks, in order, for:

1. **A saved engine** — the one you connected to last time. The address is in the booth's
   config folder and the token in your system keyring.
2. **This machine's engine** — `127.0.0.1:4466`, with the token from the engine's own token
   file (`~/.local/state/castwright/api-token`). That's how a fresh install connects with no
   questions.

If neither is there, it opens the connect dialog headed **Connect to an engine**.

!!! note "macOS"
    The Mac app can carry its own engine. With nothing saved, it starts that engine on
    `127.0.0.1:4466`, connects to it, and stops it when you quit. Mac work is paused; see the
    README's Install section.

### On another machine

The booth can run a show on an engine across the room. Open **Booth → Engine…** (or click the
engine name at the left of the top bar) to get the connect dialog.

1. On the engine's machine, run:

    ```bash
    castwright-engine control-url
    ```

2. Paste the link it prints into the address field. The link carries the token, so the token
   field can stay empty.
3. Press **Connect**.

You can also type the address and the token separately: the address field takes
`192.168.7.112:4466`, `http://192.168.7.112:4466` or the full link. The token field is hidden as
you type, like a password field. Leave it empty when you reconnect to the same engine, and the
booth keeps the token it already has.

If the address can't be an engine address, the dialog says **That isn't an engine address.** and
stays open. **Cancel** (or **Not now**, the first time) closes it without changing anything.

A new connection is saved for next time: the address in the booth's config folder, the token in
the system keyring. If the keyring is locked or missing, the booth still connects and tells you
*Connected, but couldn't save the engine for next time*, followed by the reason. It asks again
next time you start it.

<!-- screenshot: the connect dialog with a control-url link pasted in -->

### What the connection states mean

The dot and the text at the left of the top bar say how the link to the engine is doing.

| Dot | Text | What's happening |
|---|---|---|
| Green | The engine's address, like `127.0.0.1:4466` | Connected. Everything works. |
| Red | **connecting…** | First attempt after starting or picking an engine. |
| Red | **reconnecting…** | The link dropped, or the engine is down. The booth retries by itself — after 1 second, then doubling to every 8 seconds. |
| Red | **wrong token** | The engine refused the token. The booth stops retrying and asks you for a new one. |
| Red | **not set up** | No engine picked yet. |

Hover the engine name for **Engine settings**; click it to open the connect dialog.

### A wrong token

When the booth can't get in, it doesn't assume the token is wrong. An engine that's still
restarting looks the same as a bad token from the outside, so the booth asks the engine
directly (`GET /status` with the token) before deciding:

- **The engine answers with a 401** — the token really is wrong. The booth stops retrying,
  shows **wrong token**, and opens the connect dialog headed **That token didn't work**.
  Paste a fresh link from `castwright-engine control-url`.
- **The engine answers with anything else** — it took the token and was just busy or
  restarting. The booth keeps retrying.
- **Nothing answers** — the engine is down. The booth keeps retrying until it's back.

For this machine's own engine there's one more step before it asks: on a 401 it reads the
engine's token file again, and if the token in it changed, it reconnects with the new one. A
new engine token on the same machine never needs you to paste anything.

## The main window

<!-- screenshot: the main window with each area labelled: menu bar, top bar, Program, Scenes, Mixer, the tabbed column -->

Under the menu bar is the **top bar**. Everything else is a panel, and every panel is a dock you
can move (see [Docks and layouts](#docks-and-layouts)). The default layout is built for a small
1280×800 display:

- **Left column:** **Program**, with **Scene editor** in a tab behind it.
- **Right column, top to bottom:** **Scenes**, **Mixer**, and a tabbed stack of **Destinations**,
  **Sources**, **Stats**, **Hit list**, **Stream totals**, **Credits**, **Polls**,
  **Predictions**, **Treats**, **Accounts** and **Chat**.

### The top bar

From left to right:

- **The connection dot and engine name** — see [the table above](#what-the-connection-states-mean).
- **The profile switcher** — a drop-down of the engine's profiles, shown when the engine has
  any. It's greyed out with only one profile, or while disconnected. Picking another switches
  the engine to it; each profile brings its own dock layout. If the switch fails, the bar says
  *Couldn't switch profile:* and why.
- **The preflight problems**, under the bar, while you're off air.
- **Marker** and its note — see [Marking a moment](#marking-a-moment).
- **The recording time** and **Pause recording** — see [Pausing the recording](#pausing-the-recording).
- **The live button**, at the right.
- **MIC LOST**, a red banner under the bar while a mic is gone — see
  [When a mic is lost](#when-a-mic-is-lost).
- **Mic muted: you're talking**, another red one — see
  [When you're talking into a muted mic](#when-youre-talking-into-a-muted-mic).
- **Twitch ad breaks**, while you're live: the next one, the one running, and **Snooze** — see
  [Twitch ad breaks](ads.md).
- **Ending the stream**, while your ending steps run: each step, a countdown, **Skip step** and
  **Cancel** — see [Ending the stream](end-stream.md).

### Going live and ending

The live button takes a hold, not a click. Press and hold it for 1.2 seconds — it fills up
from the left as you hold — and it fires when it's full. Let go early and nothing happens. It
works with the mouse, a touchscreen, or the ++space++ bar while the button has focus.

| The button reads | What it means | Holding it |
|---|---|---|
| **Hold to go live** | Off air, ready. | Goes live. |
| **LIVE 0:12:34** / **hold to end** | On air, with the time since you went live. | Ends the stream, or starts [your ending steps](end-stream.md). |
| **LIVE 0:12:34** / **hold to end now** | On air, with the ending steps running. | Skips the rest and goes off air. |
| **Connecting…** | The engine hasn't said hello yet. | Greyed out. |
| **No outputs to go live on** | The engine has reported nothing to go live with. | Greyed out. |
| **Starting…** or **Ending…** | Waiting for the engine's answer, or for the last of the ending steps. | Greyed out. |

The button is also greyed out while the booth isn't connected. Booth 0.1.10 and older word
the off-air states as **Go live** / **hold** and **Go live** / **no outputs**.

**Preflight.** While you're off air, the booth asks the engine's preflight checks every 30
seconds, and lists anything they find under the bar. These checks never call YouTube, so leaving
the booth open costs no API quota (engine 0.1.131 or later); YouTube is checked when you go live. Red lines are fatal: the engine won't go
live with them. Amber lines are warnings — a [bandwidth test](getting-started.md#6-do-a-test-push)
shows as one — and don't stop you.

*…is waiting for you to pick a window* means a window capture has no window yet: the
desktop's share dialog is open and nobody has answered it, maybe because it's behind something
else. It's red when that source is in the scene on program and amber when it's in any other
scene. Pick the window and the line clears at the next check. Closing a captured app's window and
opening it again brings the dialog back; restarting the engine doesn't. This warning needs engine
0.1.139 or later. If you can't find a dialog, the
desktop's screen-cast service may be stuck: on KDE, restart `plasma-xdg-desktop-portal-kde`.
Don't leave the dialog open either — it redraws the whole time, and on a small graphics chip
that's enough to make overlays skip frames.

If you hold the button and the engine refuses, the bar says **Not going live until the problems
are fixed.** If every red line is a source that's offline, a **Go live anyway** button shows
beside it. That one is a plain click, and it asks the engine to go live with the source still offline.
Forcing can't fix a missing stream key, an unreachable destination or a disk problem, so the
button stays hidden for those. Booth 0.1.12 and older show it after any refusal.

Any other failure shows as *Couldn't go live:* or *Couldn't end:* and the engine's reason.

**The screen stays unlocked while you're live** (Linux, engine 0.1.135 or later). Hands on a
repair don't move the mouse, so the desktop would lock itself mid-stream, and desktop capture
would show the lock screen. The engine holds that off from going live until you end the
stream. Locking by hand still works. A screen that's already locked when you go live stays
locked, so unlock it first.

### Marking a moment

Something good just happened and you'll want to find it later. While you're live, press
**Marker** in the top bar, or ++ctrl+shift+m++ (++cmd+shift+m++ on macOS) from anywhere in the
booth. Type a note first if you want one, up to 140 characters; ++enter++ in the note field
drops the marker too.

The line under the bar says where it landed and whether Twitch made one as well: *Marked at
0:42:10: the cap blew. Twitch marked it too.* If Twitch didn't, it says why, and Castwright's
own marker is saved either way. Off air the button is greyed out — there's no stream to mark.

Needs booth 0.1.14 or later and engine 0.1.101 or later. For what happens to markers after
the stream, see [Stream markers](markers.md).

### Pausing the recording

While something's recording, the top bar shows how long — **REC 0:12:34** — with **Pause
recording** beside it. Paused, it reads **Paused 0:12:34** in amber, the time stops, and the button
says **Resume recording**. The paused stretch is left out of the file, and the stream carries on.

- The booth can't start or stop a recording by itself. This works on one started by going live, a
  deck key or another client.
- A pause from somewhere else — a Stream Deck, or anything that speaks obs-websocket — shows up
  here too.
- On booth 0.1.20, or with engine 0.1.122, the time can run ahead of the real one if the booth
  connects while a recording's already paused. The file isn't affected. Newer ones show the
  engine's own count.

With nothing recording the button's greyed out, and on an older engine it isn't there. Use booth
0.1.20 and engine 0.1.124 or later — the button works from engine 0.1.122, but
[pausing can lose footage](streaming.md#pausing-a-recording) before 0.1.124. It hasn't been tried on
a real recording yet.

### When a mic is lost

A mic that drops out mid-show gets a red **MIC LOST** banner under the top bar: a line per mic,
with the engine's reason and how long it's been gone. Two or more and it reads **2 MICS LOST**.
In the [mixer](#mixer), that mic's strip turns red and says **Mic lost:** and why.

It shows when:

- the DJI receiver is plugged in but its transmitter is gone — usually a dead battery,
- the DJI receiver has been unplugged, or
- any other mic on Linux has vanished, like a USB mic that came unplugged.

It doesn't go by silence. Not talking won't set it off, and neither will a mic that's connected
but sending nothing — for that, see
[When a mic sends nothing](audio.md#when-a-mic-sends-nothing).

Both clear by themselves once the mic is back. That can take up to 2 minutes after you fix it,
because the engine waits longer between tries the longer a mic's been gone. There's no button to
make it try at once.

Needs booth 0.1.22 and engine 0.1.125 or later; with an older engine nothing shows. It hasn't been
tried with a real mic yet.

### When you're talking into a muted mic

Talk into a muted mic while you're live or recording and a red banner says **Mic muted: you're
talking**, with a line per mic, how long it's been going, and an **Unmute** button. It takes a
second or two of actual talking, so a cough or steady noise won't set it off.

It clears when you unmute, or a few seconds after you stop talking. To leave a mic out, watch a
strip it doesn't watch by itself, or change how loud counts, see
[Talking into a muted mic](audio.md#talking-into-a-muted-mic).

Needs booth 0.1.25 or later and engine 0.1.139 or later. It hasn't been tried with a real mic
yet.

### When YouTube is stuck on its waiting screen

Twitch can be live while YouTube viewers still see "starting soon". When that happens, a line
under the top bar says **YouTube viewers are on the waiting screen.**, with the engine's reason
for each YouTube destination. Hover it for the details: whether YouTube is getting video, its
health, and what it refused.

It often clears by itself — the engine keeps trying, and the booth checks every 5 seconds. **Go
live on YouTube** asks YouTube again right now and says what came of it. The line goes away once
every YouTube destination is live.

Needs booth 0.1.14 or later and engine 0.1.60 or later.

### Program

The **Program** panel is the live picture — what the encoders get. A badge in the corner reads
**PROGRAM** off air and **LIVE** on air.

When there's no picture, a note says why:

- **Not connected** — the booth isn't connected to an engine.
- **Waiting for the program…** — connected, waiting for the first frame.
- **No picture from the engine. Trying again…** — the engine isn't sending one. The booth asks
  again every few seconds.

On the engine's own machine the booth reads the program straight from shared memory, at up to
30 fps. From another machine it plays the engine's MJPEG preview, at 10 fps — enough to see
what's on air, not to judge motion.

The picture stops while the panel can't be seen: a tab in front of it, the dock closed, the
window minimised. A hidden Program costs the engine nothing.

### Switching scenes

There's no separate preview-and-take step: clicking a scene in the **Scenes** panel puts it on
program straight away.

<!-- screenshot: the Scenes panel with thumbnails, one marked PGM and one with a not-live badge -->

Each scene is a button with a thumbnail and its name. The scene on program is marked **PGM**
and drawn in the danger colour. While a switch is on its way, the target scene is highlighted
until the engine answers. If the engine refuses, the panel says *Couldn't switch:* and why.

Across the top of the panel, **Cut** and **Fade** pick how the switch happens:

- **Cut** — instant.
- **Fade** — a 300 ms crossfade.

The choice is remembered on this booth, not on the engine, so a tablet or a second booth keeps
its own. For transitions in more detail, and rules that switch scenes for you, see
[Switch rules and transitions](auto-switch.md).

**Thumbnails and badges.** A scene whose sources aren't all live gets a badge on its thumbnail,
like **2 not live**. Hover the button to see which ones and how they're showing, like
*Not live: Webcam (placeholder)*. If the thumbnails don't show and the panel says **Scene
thumbnails need the engine's full API token.**, the booth is connected with a limited token —
switching still works.

With no program running, the panel says **No program running.**

## The panels

Every panel follows the engine as it changes — nothing needs refreshing. When the booth
reconnects, each one redraws by itself.

### Destinations and Sources

These two panels have the same shape: one row per unit, with its name, a state pill and a line
of health.

- **Sources** lists every source in the show: cameras, windows, audio, browser sources.
- **Destinations** lists every output and recording. While you're live, the encoders feeding
  them are listed first.

The pill reads **live** (green), **starting** or **stalled** (amber), **offline** (red),
**stopped**, or **off air** for a unit that isn't running. Anything else the engine reports
shows as it says it.

The health line under the name packs in what matters for that unit, separated by dots:

- Why it's down, for an offline unit — the first sentence of the engine's reason.
- `retry in 3 s` — when it tries again.
- For an output: its upload speed (`5,981 kbps`) and anything queued (`120 ms queued`). A
  climbing queue means your upload can't keep up.
- For a source: its frame rate (`30 fps`).
- How many times it has restarted (`2 restarts`, or `reconnects` for an output).
- How long it's been down (`down 14 s`).

**Hover a row to see the engine's full reason** for its state.

Both panels say **No sources configured.** or **No destinations configured.** when the config
has none. For what each kind of source needs, see [Sources and cameras](sources.md).

### Uploads

Where each stream's recording is on its way to YouTube, SoundCloud or Mixcloud. The panel only
shows once the engine has an `[[upload]]` set up — see [Uploading recordings](uploads.md).

One row per upload, newest first, with the title it goes up with, where it's going, and how it's
doing:

- **Uploading** shows a bar, the speed and about how long is left.
- **Waiting** is for the recording to stop, or for YouTube's daily upload limit.
- **Paused while live** picks up again once you're off air.
- **Trying again** and **Failed** give the engine's reason.
- **Done** has an **Open** button that takes you to it.

**Cancel** stops one that's waiting or running, or sets a failed one aside. **Retry** puts a failed or
cancelled one back in line. **Upload an earlier stream…** queues a stream that's already over. You can pick a destination
that's off in the config too, which is handy for a first private test.

If the engine has something to tell you about an upload — it went up whole because the recording had
no timing, say — that shows under the row.

Needs booth 0.1.26 or later and engine 0.1.138 or later. That note, and **Cancel** on a failed
upload, need booth 0.1.27. It hasn't been tried on a real upload yet.

### Radio

Your audio-only outputs to Icecast and SHOUTcast. The panel only shows once the engine has a
`[[radio]]` set up — see [Internet radio](radio.md).

One row per radio, with its server, codec and bitrate, and a badge for how it's doing:
**Disconnected**, **Connecting**, **Live**, **Reconnecting** or **Error**, with the engine's reason
under the last two. You also get listeners, uptime and how much has been sent.

**Start** and **Stop** work whether or not you're live. **Now Playing** has a text field and a
**Send** button, which works while that radio is live.

Needs booth 0.1.24 or later and engine 0.1.140 or later.

### Stats

The numbers OBS's Stats dock shows, for the whole engine:

| Row | What it is |
|---|---|
| **On air** | Time since you went live, or *off air*. |
| **Recording** | Time since the recording started, or *not recording*. From booth 0.1.20, paused time is left out. |
| **CPU** | The engine's CPU use. |
| **Memory** | The engine's memory use. |
| **Disk free** | Free space where the recording goes. Shown only while recording: amber under 10 GB, red under 2 GB. |
| **FPS** | The program's frame rate. |
| **Render time** | Average time to draw a frame. |
| **Missed frames** | Frames the renderer missed because it fell behind, as a count and a share. |

Under them:

- **GPU memory** as a bar: everything in use, with the engine's own share darker inside it.
  It turns to the warning colour past 85 %.
- **Outputs** — each output's **Status**, **Dropped** frames (a slow network), **Data** sent and
  **Bitrate**.
- **Encoding** — each encoder's element and **Type**, and frames **Skipped** because it fell
  behind.

Losses read green with none, amber with some, and red at 5 % or more.

**Reset** zeroes the dropped, skipped and missed frame counts and the data sent — for every
booth, since the counters live on the engine. It doesn't ask first. The line beside it,
*Counting for 1:02:03*, says how long since the last reset.

### Mixer

One strip per audio source in the show. Each strip has:

- **The name**, and a **Mute** button. A muted strip's button reads **Muted** in the danger
  colour. Click it again to unmute.
- **A peak meter**. It runs green, then amber past 70 %, then red past 88 % of its width. The
  meter bottoms out at −60 dBFS.
- **A fader** in dB, with the level beside it: off at the bottom, then −60 to −20 dB in 1 dB
  steps and on up to +6 dB in 0.5 dB steps.
- **A headphones button**, a **Filters** button and a **Ducking** button, below.

Faders send a moment after you stop moving them, not every pixel, and a fader you're holding
isn't pulled out from under you by updates. If the engine refuses a change, the strip simply
stays as the engine has it.

Levels and mutes are saved to the show file about a second after you stop, so they're still
there after the engine restarts — on engine 0.1.85 and later. An older engine forgets them on
restart. See [Changes stick](audio.md#changes-stick).

With no audio sources, the panel says **No audio sources in this show.**

Everything from here down needs booth 0.1.13 or later. The booth's side is covered by automated
tests, but nobody's checked it by ear yet.

**Headphones, per strip.** The button says where the strip goes. Click it to change that:

| The button reads | Headphones | Stream |
|---|---|---|
| **Phones off** | no | yes |
| **Phones only** (red) | yes | no |
| **Phones + stream** | yes | yes |

**Phones only takes the strip off the stream**, which is why it's red. Putting a mic in the
headphones asks first — hearing yourself late is worse than not hearing yourself.

**Filters** opens the strip's own chain: noise gate, noise suppression, compressor. It works
like the scene editor's [Filters](#filters), and the button counts what's on (**Filters · 2**).
With a noise gate on, two marks on the meter show where it closes and opens, and **Gate open** or
**Gate shut** beside it says which it is right now (booth 0.1.17 and engine 0.1.116 or later). If the engine
can't run a filter, the strip plays on without it and says **Filter not running:** and why. For
what each one does, see [Mic filters](audio.md#mic-filters).

**Ducking** drops this strip while others talk. Tick the strips that trigger it, set how far
and how fast, and press **Save**. **Clear** takes it off. Once it's set, the strip gets a
**Duck on** / **Duck off** button, and reads *Ducking now −8.0 dB* while it's down. See
[Ducking](audio.md#ducking).

Under the strips:

- **Program** — what goes out: a true-peak meter, with the loudness in LUFS, the peak and how hard
  the limiter is working. It's read-only. Needs booth 0.1.17 and engine 0.1.116 or later.
- **Headphones** — which output the headphone mix plays on, with its level, mute and meter.
  **↻** looks for outputs again. **Plays nowhere** is an option, and it's what you get until you
  pick one. See [Headphones](audio.md#headphones-the-monitor).
- **Buses** — each `[[bus]]` in the show, with where it plays, its level, mute and meter. Changing
  the level and mute needs booth 0.1.17 and engine 0.1.116 or later. Before that they're greyed
  out, so set them in the show file.
- **Guest send** — level, mute and meter for what a guest on a call hears, the Discord settings
  to change, and which strips are left out. No guest send yet? Tick what the guest should hear and
  press **Set up a guest send**. It's saved to the show, and undo in the scene editor takes it out
  again. That needs booth 0.1.23 or later and engine 0.1.137 or later; before that, add
  `[audio.guest]` to the show file. See
  [Setting up a co-stream](audio.md#setting-up-a-co-stream).
- **Routing** — strips down the side, buses across the top. Each cell is **—**, **Pre** (before
  the fader) or **Post** (after the fader, mute and ducking). In the guest column, off reads
  **Left out**. Keep the guest's own strip that way, or they'll hear themselves come back late.

Program's loudness is still set in the config or over the API — see
[Program loudness](audio.md#program-loudness).

!!! tip "A quiet stream: master gain first"
    If viewers say the stream is quiet, raise Program's master gain before switching on the
    loudness control — on the bench that's about +20 dB (`gain_db = 20` in
    `[audio.program]`). The loudness control is for drift, not for a mix 30 dB down. See
    [Program loudness](audio.md#program-loudness).

### Hit list

Every stream event from Twitch and YouTube in one list, newest first, for ticking off once
you've thanked someone.

<!-- screenshot: the Hit list with the alert strip, a few ticked and unticked rows, and a gift with folded recipients -->

Each row has a tick box, the platform, the kind of event, the name, how much, and the time,
with the viewer's message under it. A gift's recipients fold under the gift's row — hover it to
see who got one. A hype train is one row that updates as it goes.

**Ticking off.** Click a row's tick box, or press ++space++ on the row, to tick it off or back
on. A click anywhere else only selects the row. Right-click a row for **Tick off** (or
**Untick**) and **Replay alert**. Ticks go through the engine, so every
booth, the tablet and the Stream Deck see them. The count over the list says **3 to thank**, or
**All thanked**.

**Filters**, along the top:

- A kind: **All kinds**, **Follows**, **Subs and members**, **Gifts**, **Bits**, **Super Chats and
  tips**, **Raids**, **Redemptions and hype trains**.
- A platform: **Both platforms**, **Twitch**, **YouTube**, **Other**.
- **Unticked only**, to hide what you've already thanked.

The filters are remembered on this booth.

**Test event** sends a fake event — shown everywhere, never counted in totals, goals or
credits. Pick one from its menu: **Twitch follow**, **Twitch sub**, **Twitch gifted subs**,
**Twitch cheer**, **Twitch raid**, **YouTube Super Chat**, **YouTube Super Sticker**, **YouTube
member**, **YouTube gifted memberships** or **Donation**.

**The alert strip.** Over the list, a strip shows the engine's alert queue — *Alerts on · none
waiting*, or *On screen:* and the alert showing now. It has three buttons:

- **Pause** holds new alerts back; the one on screen finishes. The strip turns amber and reads
  **Alerts paused**, and the button reads **Resume**. Every booth sees the pause.
- **Skip** ends the alert on screen now.
- **Replay** plays the selected row's alert again. ++r++ does the same on a selected row.
  A replay is never counted twice.

The strip only shows when the engine has an alert queue. For the alert box itself — which
events make an alert, and the page's options — see [Alerts](alerts.md).

!!! note
    On booth 0.1.12 and older, a left click anywhere on a row ticks it. To pick one for
    **Replay** without ticking it, right-click it or use the arrow keys.

### Stream totals

This stream's numbers, as they come in:

- Live **Viewers** per platform, and the platforms' own follower and subscriber counts.
- Tiles for **Follows**, **Subs**, **Members**, **Gifted**, **Bits** and **Raids**.
- **Super Chats and tips**, per currency, and who you were **Raided by**.

Off air, the heading reads *Off air: the totals start when you go live.* Test events never
reach these numbers.

**Gifters** ranks who gifted the most subs and memberships, both platforms together. Switch
between **This stream** and **All time**; the choice is remembered on this booth.

**Goals.** Under the totals, each goal shows its progress as a bar, with **Edit**, **Reset** and
**Overlay…** beside it.

- **New goal** opens a form: **Preset** (**Subs + members**, **Support ($)**, **Followers**,
  **Gifts** or **Custom**), **Target**, **Window** and an optional **Label** shown over the bar.
  **This stream** goes back to zero when the stream ends; **Until reset** carries across
  streams until you reset it.
- A **Custom** goal has a tick box and a weight per kind of event — tick at least one — and
  **Twitch subs and gifts count tier points (1 / 2 / 6)**.
- **Reset** takes a goal back to zero, counting from now. It asks first.
- **Edit** opens the same form, with **Delete** at the bottom. Deleting asks first, and an overlay
  showing that goal stops showing it.
- **Overlay…** opens the scene editor's overlay picker on that goal's bar, ready to add to the
  scene open in the editor (see [Overlays](#overlays)).

### Credits

Who the end-of-stream credits will list: Patreon patrons by tier, gifters, subs and members,
cheerers, Super Chats, tips and raiders, names only. The engine works it out from the stream's own events. After a stream
ends, the list stays that stream's until the next one starts, which leaves time for an outro.

- **Roll credits** starts every credits overlay from the top.
- **Stop** hides every credits overlay.

The roll ends with **Made with**, the open-source tools behind the stream, and then your own logos if you've set any:
see [Made with](end-stream.md#made-with). It needs engine 0.1.146 or later.

Both are safe to press again. The panel reminds you: *Open the credits overlay with
start=command so it waits for Roll.* — that's an option on the overlay page, set in the
[overlay picker](#overlays).

### Polls

One poll on Twitch and YouTube at once. The engine runs it on both and adds the votes up.

<!-- screenshot: the Polls panel with a poll running, showing combined bars and the per-platform split -->

1. Type a **Question** and two to four options. Options 3 and 4 are optional. Counters show how
   much room is left; the limits are the shorter platform's, so a poll that fits here is never
   rejected for its shape. A problem — a question too long, too few options — is spelled out
   under the form, and **Start** stays off until it's fixed.
2. Pick a **Timer**: 0:30, 1:00, 2:00, 5:00, or **Custom** for a number of seconds.
3. Press **Start**.

While it runs: the combined bars and counts, each platform's split, the time left, and which
platforms it's running on, with a plain warning for one that isn't. **End now** closes it on
both platforms at once. **Start** is off while a poll is open.

**Recent** lists the last few polls. Clicking one runs it again straight away, with its
question, options and timer.

The panel says why a platform is missing: *Twitch needs re-authorizing for polls: sign in to
Twitch again.* means a trip to [Accounts](#accounts); *YouTube isn't live* means there's no
broadcast for the poll to go in. The rules, and how Twitch channels without Affiliate vote, are
on [Polls](polls.md).

### Predictions

"Will it live?" on the job on the bench, paid in [viewer points](points.md), on Twitch and
YouTube at once.

1. Press **Open**. Leave the question blank for the one in the engine's config, or type your own
   (up to 60 characters). The answers are always yes and no.
2. Viewers bet in chat with `!bet yes <points>` or `!bet no <points>`. The totals, how many bet
   and the pot update as they come in.
3. **Lock bets** when it's too late to bet.
4. Settle it: **Yes** or **No** pays the pot to whoever called it, and **Refund** gives every
   stake back. All three ask first, because the booth can't undo them.

If there was a job on the bench when you opened it, marking that job fixed or dead settles the
prediction by itself, unless `auto_resolve` is off. The last few results stay under the form.

Needs booth 0.1.14 or later, engine 0.1.107 or later, and viewer points on. With points off,
the panel says so. The rules, the config, the on-stream overlay and the Stream Deck keys are on
[Bench streams](bench.md).

### Treats

Two tabs: **Queue**, the treats that still have to be ordered, and **Menu**, what viewers can
pick from.

#### Queue

Waiting treats are pooled by restaurant, so one delivery fee covers several. Each pool says
whether it's worth ordering yet:

- **Order at…** sets an amount for that restaurant. The pool is ready when its treats reach it.
  Prices are the menu's rough prices with delivery, so the total is an estimate.
- **Set food run** picks a time. When it comes, everything waiting is ready, whatever it adds up
  to. It's a one-off, not a daily time, and a treat added after it waits for its own reason.

Placing the order is up to you, on the delivery app. Then press **Ordered**. If a place is closed
or something's sold out, **Can't order** sets that treat aside: **Swap…** it for something else,
or **Keep as tip**. **Undo** puts a treat back in the queue.

**Add treat** puts one in by hand, from the menu or typed in. That's the only way in for now:
reading gift cards from the treats inbox isn't built yet (#470). Treats added by hand set off no
alert and count toward no total.

The engine keeps the queue in `treat-queue.json`, beside its tokens, and saves it before it
confirms a change. Closing the booth or restarting the engine loses nothing.

Needs booth 0.1.13 or later and engine 0.1.114 or later. An older engine turns this tab off and
says so.

If **Add treat** or **Swap…** opens a form too squashed to use, make the panel taller. It happens at
the panel's default size on booth 0.1.13 and 0.1.14, and booth 0.1.15 fixes it.

#### Menu

The admin side of the treat menu: what viewers can send as a delivery-app gift card. The menu
goes from here to the engine, and on to the relay's public `/treats` page. Nothing here touches
money.

- **Page title** and **Treats inbox** — the inbox is the email address viewers send gift cards
  to.
- **DoorDash gift cards**, **Uber Eats gift cards**, **Grubhub gift cards** — each app's own gift
  card page, starting with `https://`. Leave an app blank to leave it off.
- **Treats** — the list. **Add treat** and **Edit** open a form with **App**, **Restaurant**,
  **Treat**, **Price** (a rough price with delivery, or **No price**) and an optional
  **Picture** (**Choose…** or **Remove**), then **Done** or **Cancel**. **Remove**, **Up** and
  **Down** work on the selected treat.

Changes stay in the booth until you press **Save menu** — it reads **Save menu\*** while there
are unsaved changes. Problems the relay would refuse, like a link that isn't `https://`, are
spelled out before anything's sent. Under the button, the relay's answer: *The public page is up
to date.*, or why it isn't.

Needs booth 0.1.7 or later and engine 0.1.72 or later. An engine too old for treat menus turns
the panel off and says so. How the relay serves the
page is on [Relay](relay.md#the-treat-menu-442).

### Accounts

Each platform's sign-in and connections, in cards.

<!-- screenshot: the Accounts panel with Twitch signed in and a YouTube device code showing -->

**Twitch** and **YouTube** sign in from here, with a device code. The booth never sees the
platform's token.

1. Press **Sign in** (or **Sign in again**) on the card.
2. The card shows a code in large type, **Enter this code on Twitch:** (or Google), a link to
   the page, and how long the code lasts.
3. Open the page on any device — your phone is fine — enter the code and approve.
4. The card says **Signed in as** your account. **Cancel** stops a sign-in you didn't finish.

Every booth shows the same code while a sign-in is open, and they all close it when it ends.
If the engine refuses — no client set up, say — its message shows as it is, and says what to
set up. YouTube needs a client of its own for this: see [YouTube sign-in](youtube-sign-in.md).

Each card also shows:

- **Twitch** — whether the sign-in has every event scope, then **EventSub** and **Counts**, the
  two connections that read events and viewer numbers.
- **YouTube** — the channel and granted scopes, then **Chat events** and **Counts**. Both only
  run while a broadcast is live. Under them, **API quota today**: the day's YouTube API units as
  a gauge, with the 70 % warning and the 90 % cut-off marked.
- **StreamElements** and **Streamlabs** — signed in or not, the **Socket**, and the tips seen
  **Since start**. They have no sign-in button: their tokens go in on the engine's machine, and
  the card says which command to run. See [StreamElements](streamelements.md) and
  [Streamlabs](streamlabs.md).
- **Other connections** — the **Relay**, for Ko-fi, Buy Me a Coffee and Patreon tips. See
  [Relay](relay.md).

When a card's sign-in line says **Sign in again**, the platform needs you — the sign-in is
missing a scope, or was refused. The button turns to the accent colour as a nudge.

### Chat

Twitch and YouTube chat in one list.

<!-- screenshot: the Chat panel with mixed Twitch and YouTube lines, a highlight, and the reply box -->

Each line has a platform badge, the name in its colour with role marks, and the message with
emotes as pictures. Highlighted messages get the accent colour behind them; system lines, like
a raid notice, are muted. Deletes, bans and clears from the platforms take lines out as they
happen.

The list follows new lines. Scroll up to read back, and it stays put; **New messages ↓**
jumps back to the newest.

**Replying.** Type in the box at the bottom and press ++enter++ or **Send**. With both platforms
available, a drop-down picks **Both**, **Twitch** or **YouTube**. Click a line in chat to aim the
reply at that line's platform. The box's placeholder says where the reply goes, like *Reply to
Twitch and YouTube through Chatwright*. Your message shows when the platform sends it back —
there's no local echo.

**Clear** (shown when the chat provider offers it) clears chat from the overlay on stream, the
chat dock and this panel. It asks first. Nothing is deleted on Twitch or YouTube.

Chat comes through a chat provider plugin. If none is set, the panel says **No chat provider is
set. Choose one in the plugin manager.** — the link opens the plugin manager's **Providers** tab.
If the provider is down, the notice says so and why.

Chat stays in memory. The booth never writes it to disk or its settings.

## The scene editor

The **Scene editor** panel shows a scene on a canvas at program resolution, with its layers and
exact numbers beside it. By default it's a tab behind **Program**.

<!-- screenshot: the scene editor with a scene open, one item selected, the Layers list and Transform panel -->

### How edits save

Every change is an edit on the engine. It applies to the running show at once, and the engine
saves it to `castwright.toml`, keeping the previous version as `castwright.toml.bak`. If the
change applied but couldn't be saved, the editor says *Changed on the engine, but not saved to
the config:* and why.

Undo and redo are the engine's, so they cover every client's changes, not just this booth's:

- **Undo** — undoes the last change, whoever made it. ++ctrl+z++.
- **Redo** — ++ctrl+shift+z++.

The keys work when the editor has focus and you're not typing in a field — a text field keeps
its own ++ctrl+z++.

!!! warning "Don't mix booth edits and hand edits"
    A booth edit writes the engine's copy of the config over any hand edit the engine hasn't
    loaded yet. Edit in one place at a time — see [Getting started](getting-started.md#5-start-the-engine-and-open-the-booth).

If the editor says **This engine is too old for the scene editor.**, update the engine.

### Picking and managing scenes

The drop-down at the top picks the scene to edit. The one on program is marked
**● Main (on program)**. Editing a scene doesn't put it on program — use the Scenes panel for that.

Beside it:

- **New** — an empty scene. Asks for a name.
- **Duplicate** — a copy of this scene, items and all.
- **Rename** — asks for a new name.
- **Delete** — removes the scene. It doesn't ask; **Undo** brings it back.
- **From OBS…** — see [Importing from OBS](#importing-from-obs).

While the scene you're editing is on program, the live picture shows behind the boxes, so you
can line things up against it.

Any other scene shows its own preview there, redrawn about once a second and a bit softer than
the live picture. That needs booth 0.1.31 or later; before that, a scene off program is plain
outlines. The preview never starts a source, so one that isn't running shows its placeholder, or
nothing. A line under the canvas names it: *Preview (off program). Not live: Camera
(placeholder)*.

No preview at all? The same line says why:

- **…it needs the engine's full API token** — the booth is connected with a limited token.
- **…this engine is too old to draw one** — update the engine.

### Adding a source

**Add…**, under the layer list, opens **Add to the scene** with three ways in:

- **Existing** — any source already in the show, or another scene (listed as *Scene: …*) to
  nest. Pick it and press **Add**.
- **New source** — pick a kind, give it a name, fill in its fields, and press **Create**:

    | Kind | Fields |
    |---|---|
    | **Colour** | **Colour**, as `#rrggbb` |
    | **Image** | **File** |
    | **Text** | **Text**, **Width**, **Height**, **Font size** |
    | **Web page** | **URL**, **Width**, **Height** |
    | **Media file** | **File**, **Loop** |
    | **Audio** | **Device** — pick one the engine can capture, or type a PipeWire node name. A device already used by a source says so. |
    | **Test pattern** | **Pattern**, **Width**, **Height** |

- **Overlay** — **Overlay…** opens the overlay picker (next section).

A new item goes on top of the scene. An item with no picture — a mic, say — goes in without a
box; it's in the scene for the mix. Cameras and window captures are added in the config; see
[Sources and cameras](sources.md).

### Overlays

The overlay picker, **Add an overlay**, puts one of the pages the engine serves on stream —
like the gifter leaderboard or a goal's bar — in the scene as a browser source. The list comes
from the engine, so a new page shows up with no booth update.

1. Pick the page. Its options appear as a form, with a live preview beside it.
2. Set the **Source name** and **Size**.
3. Press **Add** to put it on top of the scene open in the editor, or **Copy URL** to use it
   somewhere else. With no scene open, **Add** is off but **Copy URL** still works.

The URL carries the overlay token: anyone with it can read your stream events, though not
change anything. Paste it only where you'd paste a password. If the booth can't get the overlay
token on its own, the picker asks you to paste it once; it's kept in the keyring and never
shown. Don't paste the API token there — the picker refuses it.

### Moving, resizing and cropping on the canvas

Click a box to select it.

- **Move** — drag the box.
- **Resize** — drag a handle. Corner handles keep the shape; hold ++shift++ to resize freely.
- **Crop** — hold ++alt++ and drag a handle. A source the engine hasn't had a frame from yet
  can't be cropped by dragging; use the crop numbers.
- **Snapping** — edges snap to the canvas and the other boxes. Hold ++ctrl++ to turn it off.
- **Nudge** — the arrow keys move the selected box 1 pixel, or 10 with ++shift++.
- ++delete++ or ++backspace++ takes the selected item out of the scene. ++esc++ deselects.

A drag is one edit, sent when you let go, and a run of nudges is one edit too — so one Undo takes
back the whole move. A locked item can be selected but not moved.

### Layers

The **Layers** list shows the scene's items, top of the stack first.

- **Click the eye** to hide or show an item. **Click the lock** to lock it in place.
- **Drag a row** to reorder, or use the buttons under the list: **▲** (raise), **▼** (lower),
  **⤒** (to the top), **⤓** (to the bottom).
- **Double-click a name** to rename the layer. A blank name, or the source's own name, clears
  it.
- **Duplicate** copies the selected item. **Remove** takes it out of the scene — the source stays
  in the show.

From the keyboard: the arrow keys pick a layer, ++space++ hides or shows it, ++l++ locks it, ++f2++
renames it.

### Transform

The **Transform** panel has exact numbers for the selected item:

- **X**, **Y**, **Width**, **Height**, in canvas pixels.
- **Rotation** — 0°, 90°, 180° or 270°.
- **Opacity**, in percent.
- **Fit** — **Stretch to the box**, or **Fit inside the box** (keeps the picture's shape) — and
  **Anchor**, where a fitted picture sits in its box.
- **Crop** — **Left**, **Top**, **Right**, **Bottom**, in the source's pixels.
- **Fit to canvas** (the biggest box of the picture's shape, centred), **Fill canvas** (the
  whole canvas), **Source size** (the picture's own size, where it is now) and **Reset crop**.

A sound-only item has no box to set. If it has one left over from before, **Remove box** takes
it out.

### Filters

Under the transform, **Filters** lists the selected item's picture filters, in drawing order.
The kinds come from the engine, so a new engine's filters show up with no booth update.

- Pick a kind and press **Add filter** to add one after the others. Hover a kind for what it
  does.
- Each filter has a tick box to switch it off and on — a switched-off filter keeps its
  settings — **↑** and **↓** to change the order, and **✕** to remove it.
- Its settings are fields under it. Hover a field for its range and default.

A nested scene has no filters of its own; put them on its items.

### Camera settings

Select a camera's item and its controls appear under the filters, under **Camera**: whatever the
device offers — a USB camera's exposure, white balance, focus and pan/tilt/zoom, or a Mevo's
exposure, white balance, zoom and pan.

- Sliders move the camera live as you drag, and save when you let go — one edit, undone like
  any other.
- Tick boxes, menus and typed numbers save at once. Buttons act once and aren't saved.
- A control an automatic mode overrides is greyed out. Hover it: *Set by an automatic mode:
  switch that off to set this by hand.*
- **Reset to the camera's defaults** puts every control back.

If another app holds a Mevo's controls, the panel shows its status only and says so. More on
camera controls in [Sources and cameras](sources.md#camera-controls).

### Importing from OBS

**Booth → Import from OBS…** (or **From OBS…** in the editor) brings an OBS scene collection into
the engine. The engine does the conversion; the booth picks, previews and applies.

1. **Pick a collection.** The dialog lists the collections in OBS's folder on the engine's
   machine, newest first. **Browse for a .json…** takes one exported from OBS on this computer
   instead. Press **Preview**.
2. **Read the preview.** It lists what it would make, and **Import notes** — things it dropped,
   windows to pick, audio to name.
3. **Pick a mode:**
    - **Merge in** (the default) — adds the scenes and sources beside the ones there now. Names
      already taken get a number.
    - **Replace the scenes** — the engine's scenes and sources become OBS's.
4. Press **Merge in** or **Replace**.

Afterwards, the dialog shows a thumbnail of each scene it added or replaced. Notes marked ⚠
need you: pick one and press **Show** to go to it in the editor. **Pick windows…** walks through
the window captures one at a time — the engine asks for each window on its own screen the first
time it starts that source.

**Undo import** puts the scenes back, as long as nothing else has changed since. After that,
use the editor's **Undo** — the whole import is one change. If you're not connected, the menu
item says *Connect to an engine first: the import runs there.*

## Keyboard shortcuts

| Keys | Where | What it does |
|---|---|---|
| ++ctrl+q++ | Anywhere | Quit the booth. |
| ++alt+b++ | Anywhere | Open the **Booth** menu. Then ++e++ Engine, ++t++ Theme, ++i++ Import from OBS, ++p++ Plugins, ++k++ API tokens, ++q++ Quit. |
| ++alt+k++ | Anywhere | Open the **Docks** menu. |
| ++space++ (hold) | Live button, focused | Go live or end, after 1.2 s. |
| ++enter++ | Chat reply box | Send. |
| ++ctrl+shift+m++ | Anywhere, while live | Drop a [marker](#marking-a-moment). ++cmd+shift+m++ on macOS. |
| ++enter++ | Marker note | Drop a marker with that note. |
| ++space++ | Hit list | Tick the selected row off, or back on. |
| ++r++ | Hit list | Replay the selected row's alert. |
| ++ctrl+z++ | Scene editor | Undo the last change, whoever made it. |
| ++ctrl+shift+z++ | Scene editor | Redo. |
| ++up++ ++down++ | Layer list | Pick a layer. |
| ++space++ | Layer list | Hide or show the layer. |
| ++l++ | Layer list | Lock or unlock the layer. |
| ++f2++ | Layer list | Rename the layer. |
| Arrow keys | Canvas | Nudge the selected item 1 px. |
| ++shift++ + arrow keys | Canvas | Nudge 10 px. |
| ++delete++ or ++backspace++ | Canvas | Take the selected item out of the scene. |
| ++esc++ | Canvas | Deselect. |
| ++shift++ + drag a corner | Canvas | Resize without keeping the shape. |
| ++alt++ + drag a handle | Canvas | Crop. |
| ++ctrl++ + drag | Canvas | Move or resize without snapping. |

## Plugins and API tokens

**Booth → Plugins…** opens the plugin manager, with four tabs: **Plugins**, **Providers**,
**Event rules** and **API tokens**. **Booth → API tokens…** opens it on the last one.

<!-- screenshot: the plugin manager's Plugins tab with one plugin selected -->

### Plugins

The list shows each plugin the engine found, with its **Version** and **State**: **Off**,
**Needs approval**, **Waiting**, **Starting**, **Running**, **Degraded**, **Crashed**,
**Restarting**, **Failed**, **Stopped** or **Broken manifest**. Hover a state for the reason.

Select a plugin to see its permissions, any warnings, and the last lines of its **Log** (with
tokens and keys blanked out). **Refresh log** reads it again. **Rescan** reads the engine's
plugins folder again — for a plugin you've just added.

**Enable…** opens a dialog listing what the plugin asks to do, in plain words. Nothing is granted
until you press **Enable**:

- It can do only what's ticked. Anything else it tries is refused.
- Permissions that change what goes out — switching scenes, editing scenes, recording, the
  stream's title, the mixer, themes — are marked in the warning colour and start unticked.
- **Go live and end the stream** is in bold red, marked *can take the show live or off air*,
  and starts unticked.
- Stream keys, destination URLs and platform tokens are never given to a plugin.

When a new version of a plugin asks for more than you approved, it stays off and the button
reads **Review permissions…**. The new permissions are marked *(new)*. **Approve** grants what's
ticked; **Deny** keeps it off with its old grant. On a running plugin the button reads
**Permissions…**, and **Save** replaces its grant.

**Restart** and **Disable** do what they say. A plugin that runs on its own and connects in (an
*attached* plugin) gets **Make token…**: it asks first, then shows the plugin's token once, for
you to put in the plugin's settings.

A plugin that offers docks gets an **Open** button for each. They're also under **Docks → Plugin
docks**.

### Providers

One provider per platform for each kind of thing: **Chat**, **Events**, **Viewers** and **Subs**,
with a column for Twitch and one for YouTube. Each can be **Engine** (except chat), a plugin, or
**Off**. Anything from a plugin that isn't the provider is dropped.

When a provider goes down, its slots go quiet rather than switching to another by themselves —
switching mid-stream can count totals twice.

### Event rules

An event rule sends a stream event to a plugin's action — an emote explosion on a tier 3 sub, a
rain of emotes on a raid of 10 or more. The tab lists your rules, with what sets each one off,
what it does, and whether it can fire right now. When it can't, it says why: its plugin isn't
running, say.

- **New rule** and **Edit** open the form. **When** picks the event, and the filters under it
  fit that event: **Platform**, a minimum **Amount**, a sub **Tier**, gifted subs only, or a
  channel points **Reward** by title or id. **Plugin** and **Action** pick what it does, from
  the plugins that are running. Each param gets a field, and a field can hold a fixed value or
  one of the event's, like `{count}` or `{user_login}`; the form lists which ones that event
  has. **Name** is optional, and the plugin hears it.
- **Remove** asks first. Undo in the scene editor brings a removed rule back.
- **Test** fires a made-up event at the selected rule. Nothing is recorded and nothing goes on
  the alert box; the line under the list says what the plugin answered.

Rules save to the engine's config file, comments and all, and the next event uses them — no
restart. The tab is in booth 0.1.12 and needs engine 0.1.106 or later. On an older engine it says it has no
event rules. The rules themselves are in [Alerts](alerts.md#plugin-effects).

### API tokens

Extra tokens for plugins and tools that shouldn't hold the full API token. Each has an id and
only the scopes you give it.

- **Make token…** asks for an **Id** and the **Scopes**, each with a plain description. Tick
  **Replace the token with this id** to swap out an existing one — its old secret stops
  working. Press **Make token**.
- The new token is shown once, with **Copy**. The engine keeps only a hash of it, so copy it
  now.
- **Revoke…** asks first, then cuts off anything connected with that token at once.
- **Refresh** reads the list again.

The details of scopes and attached plugins are in the [Plugin API](plugin-api.md).

## Themes

**Booth → Theme…** picks the booth's own look. The list comes from the engine; picking a theme
previews it on the whole booth straight away. **Use this theme** keeps it; **Cancel** puts the
old one back. The booth remembers its theme locally, so it opens themed before it connects.
While disconnected, only the built-in **Dark** and **Light** are there.

<!-- screenshot: the Theme dialog with a theme selected and the booth previewing it -->

The booth's theme and the one overlays wear on stream are separate. **Use on stream** makes the
selected theme the one every overlay wears, for every client. The theme on stream is marked
**· on stream** in the list.

**Bringing a theme in:**

- **Import file…** — a `.cwtheme.toml` file, or a `.cwtheme` package that carries its own fonts
  and images. You can also drop a file, or a web address, onto the dialog.
- **Import from URL…** — the same, from an `http` or `https` address.

Every theme goes through the engine's checker before it's previewed or installed. One that
fails lists its problems. Hover the import buttons for the size limits.

**Export…** saves the selected theme's file to your Downloads folder — as a `.cwtheme` package
when it carries fonts or images — never over an existing file, and says where it went.

**Editing:**

- **Edit a copy…** opens the theme editor on a copy of the selected theme — the way to start from
  a built-in.
- **Edit…** edits one of your own themes in place.

The editor has the theme's **Name**, **File name**, **Author**, **Version**, **Licence**, **Base**
(**Dark** or **Light**) and **Description**, then its tokens in groups: **Colours**, **Fonts**,
**Corners**, **Spacing** and **On stream** (what overlays wear, and the Twitch and YouTube
badges). A colour has a swatch to pick from. An empty field takes the base theme's value.

Every change previews live across the booth, after the engine's checker passes it. A value the
checker refuses is explained instead of applied. **Save** (or **Save as a new theme**) installs
it on the engine. A new theme never quietly replaces one already there — it asks first.

## Docks and layouts

### Rearranging panels

Every panel is a dock. You can:

- **Tab** it with another: drag its title bar onto the other.
- **Split** it beside another: drag it to an edge.
- **Pop it out** into a window of its own: drag it off the window, or double-click its title.
  Double-click a popped-out panel's title to dock it back.
- **Close** it with the close button on its title bar.

The **Docks** menu has a toggle for every panel, to show one you closed or hide one you don't
use. **Docks → Reset layout** puts everything back to the default.

### Layouts follow the profile

You don't save layouts by hand. The booth saves the arrangement a moment after you move
something, and keeps it on the engine, per profile. So:

- Another booth on the same show opens the same way, and follows when you move something.
- Switching profile in the top bar brings that profile's layout.
- A stream type can name a layout of its own, which wins while that type is active.

The booth also keeps a copy on this machine, for the moment before the engine answers and for
an engine that keeps no layouts. The window's own size and position are kept on this machine
only.

### URL docks

A web page can be a dock: a chat popout, an alert page, a control page.

1. **Docks → Add dock…**
2. Give it a title (the page's host if you leave it empty) and a URL: `http`, `https` or a
   plugin's `plugin://` address.
3. **Add dock**. It lands in a column of its own on the right; move it like any other.

Each URL dock has a bar across the top with the page's site, **Pop out** (or **Dock back**) and
**Remove**. Only the site shows in the bar, not the full address — chat and alert pages often
keep tokens in the URL, and the booth may be on screen in your stream. A link that opens a new
window opens in your browser instead.

URL docks are part of the layout, so a profile brings its docks back. A dock loads its page only
while it's showing, and drops it a minute after it's hidden, so docks behind tabs cost nothing.
Until then it reads **Loads when shown.**

**Plugin docks.** **Docks → Plugin docks** lists the docks running plugins offer, and **Plugins…**
to manage them. The layout keeps a plugin dock by the plugin, not its port, so it follows the
plugin when the port changes. A dock whose plugin is down says so instead of loading.

## When something's wrong

The booth's rule is to say what's wrong where you're looking, in plain words, and keep
retrying what it can. Where to look:

| What you see | Where | What to do |
|---|---|---|
| Red dot, **reconnecting…** | Top bar | The engine is down or unreachable. The booth retries every few seconds by itself. Check the engine's log: `journalctl --user -u castwright-engine -f`. |
| Red dot, **wrong token**, and the dialog **That token didn't work** | Top bar | Paste a fresh link from `castwright-engine control-url`. |
| **Not connected** in panels | Program, Polls, Credits, Accounts… | Same as above — every panel waits for the connection. |
| Red and amber lines under the top bar | Top bar | Preflight problems. Fix the red ones before going live. |
| **offline** pill | Sources, Destinations | **Hover the row** for the engine's reason. The health line says when it retries. |
| **Reconnecting** or **Stalled** | Stats → Outputs | The output dropped or stopped moving. Check your upload and the Destinations row. |
| Red **Dropped**, **Skipped** or **Missed frames** | Stats | 5 % or more lost: the network, the encoder or the renderer can't keep up. |
| **2 not live** badge on a scene | Scenes | **Hover the scene** for which sources and how they're showing. |
| **No picture from the engine. Trying again…** | Program | The engine isn't sending a picture. It retries by itself. |
| A plugin **Crashed** or **Failed** | Booth → Plugins… | **Hover its state** for the reason, and read its **Log**. |
| Chat notice in red | Chat | The chat provider is missing or down; the notice says which. |
| *Couldn't …:* lines | Any panel | The engine refused a request. The rest of the line is its reason. |

!!! tip "Reconnecting by hand"
    You rarely need to — the booth reconnects on its own and every panel redraws when it does.
    To point it at a different engine, or to retry a token, click the engine name in the top bar
    or use **Booth → Engine…**, and press **Connect**.

Closing the booth never stops the stream or the engine. To end the stream, hold the live button;
to stop the engine, see [Getting started](getting-started.md#7-go-live-and-stop).
