# Ending the stream

One hold runs the whole goodbye: outro scene → credits → raid → off air. You set the steps, and
the booth shows where it's up to.

It's optional. Without it, ending the stream just stops it, the way it always has.

Needs engine 0.1.141 or later and booth 0.1.28 or later.

**What's been tried on a real stream** (2026-12-28):

- **Worked:** the ending scene and its hold, a raid prompt nobody answered, going off air, and the
  credits on engine 0.1.144. That roll was only the title — there were no supporters to list.
  The longer roll with [Made with](#made-with) has only been checked off air (engine 0.1.146).
- **Didn't:** the credits on 0.1.143, which [aired a blank screen](#getting-the-credits-to-finish)
  until `max_s`. Use 0.1.144 or later if you roll them.
- **Not tried yet:** an actual raid.

## Set it up

List the steps in the engine's config, then restart the engine:

```toml
[end_stream]
steps = [
  { scene = "ending", hold_s = 20 },
  { scene = "credits", until = "credits-rest", max_s = 60 },
  { raid = "ask", timeout_s = 60 },
  "stop-outputs",
  "stop-recording",
]
```

They run top to bottom:

| Step | What it does |
|---|---|
| `{ scene = "ending", hold_s = 20 }` | Switches to the scene, then waits. Leave `hold_s` out to move on right away. |
| `{ scene = "credits", until = "credits-rest", max_s = 60 }` | Switches to the scene, starts the credits, and waits for them to finish. `max_s` is the longest it waits (120 if you leave it out). |
| `{ raid = "ask", timeout_s = 60 }` | Asks you in the booth who to raid, then waits for the raid to go. No answer in `timeout_s` (60 if you leave it out) skips the raid. |
| `{ raid = "somechannel" }` | Raids that Twitch channel without asking, and waits for the raid to go. |
| `{ hold_s = 10 }` | Waits. |
| `"stop-outputs"` | Goes off air everywhere. |
| `"stop-recording"` | Stops the recording. |

- **Include `"stop-outputs"`.** Without it, the steps finish and you're still live.
- **`"stop-recording"` is for a recording you started yourself.** One that started when you went
  live stops with the outputs, and this step then says *nothing was recording*.
- **Waits are 1 to 600 seconds.**
- **Raids go before `"stop-outputs"`.** Twitch won't raid from a channel that's off air.

A mistake in the steps — a scene that doesn't exist, a raid after the stop — is a config error that
names the step.

### Raids take about 90 seconds

**Twitch doesn't raid right away.** It starts a 90-second countdown, and the raid goes when that
runs out or when you click **Raid Now** in your Twitch chat. The raid step waits for that, so you
don't go off air first. Click **Raid Now** and it moves on by itself.

If Twitch never says the raid went, the step moves on after 100 seconds and says so. **Skip step**
moves on sooner, and leaves the raid counting down.

**Engine 0.1.141 doesn't wait.** It moves on as soon as Twitch accepts the raid, so put
`{ hold_s = 95 }` after the raid step there. On 0.1.142 and later, take that hold out: it adds 95
seconds after the raid has already gone.

### Sign in to Twitch again for raids

Raids need a permission older sign-ins don't have: `channel:manage:raids`. Press **Sign in** on the
booth's Twitch card ([Accounts](booth.md#accounts)). Until you do, the raid step fails and says so,
and the rest carries on.

Raids are Twitch only.

### Made with

The credits end with **Made with**: the open-source tools behind the stream, each with its GitHub
address on screen and its logo where it has one. It's on by default; `made_with=off` leaves it out.
Needs engine 0.1.146 or later.

Which tools: `tools=auto`, the default, lists Castwright, Booth and the tools among your enabled
plugins (Chatwright, Spritewright, Questwright, Announcewright). The page can't see anything else you
use, so name the rest yourself. `auto` can go in the list, for example
`tools=auto,burnwright,benchhud`. Or list exactly the ones you want, in order:
`tools=castwright,chatwright,spritewright`. The names are castwright, booth, chatwright,
spritewright, questwright, announcewright, burnwright, benchhud and benchhud-intake.

Your own logos (a channel, a shop, a label) go after the tools. List them in the config, each a
picture file on the engine's machine (SVG, PNG, JPEG or WebP, up to 4 MB, at most 16):

```toml
[credits]
logos = [
  { name = "YOLO Electronics Repair", file = "/home/me/logos/yolo.svg" },
  { name = "Audiophore", file = "/home/me/logos/audiophore.png" },
]
```

The engine reads each file when the credits page asks for it. A file that's missing just doesn't
show. A change to the list takes a restart.

### Getting the credits to finish

Put the credits [overlay](booth.md#overlays) in the scene, with these options:

- **`start=command`**, so it waits for the step to start it.
- **`end=stop`** or **`end=clear`**, so it has an end. With `end=loop` the credits never finish, and
  the step waits the full `max_s`.

**Give a long roll enough `max_s`.** The roll moves at a fixed speed, so more names take longer, and
the step moves on at `max_s` even if it's still going. On the bench, the title, nine tools and four
logos took about 30 seconds with no supporters listed. We haven't timed one with a lot of names.

If the overlay isn't open or doesn't answer, the step moves on after `max_s`. It never gets stuck.

**On engines up to 0.1.143, turn off `reload_when_active` on the credits source.** The page can
still be reloading when the step tells it to roll, and then the step airs a blank screen until `max_s`.
From 0.1.144 the engine tells the page again once it has loaded.

### If a step fails

The sequence says why and carries on, so a refused raid doesn't keep you on air. To stop there
instead, add `required = true` to the step:

```toml
{ scene = "ending", hold_s = 20, required = true }
```

If a required step fails before `"stop-outputs"`, **you're still live**.

## In the booth

Hold the live button to end, as usual. A block opens under the top bar with every step, a mark for
each, and a countdown on the current one. The raid's own countdown needs booth 0.1.29 or later.

- **Skip step** ends the current wait and moves on. It's greyed out while something's in progress,
  like a scene switch or the outputs stopping.
- **Cancel (stay live)** stops the sequence where it is. Nothing after it runs. Once the outputs are
  down it just reads **Cancel**.
- **At a raid step set to `"ask"`**, type a Twitch channel and press **Raid**, or press
  **Skip raid**.
- **Hold the button again** to end now. It cancels the rest and goes off air. A recording you started
  yourself keeps running.

**Cancel calls off a raid that's still counting down.** So does holding the button again. If Twitch
won't cancel it, the raid step turns red and says to do it in your Twitch chat. Engine 0.1.141 doesn't
call it off, so there you always have to.

Failed steps show in red with the reason. When it's over, the result stays up for 8 seconds.

**Only the booth's hold and the calls below run the sequence.** `POST /live` with `{"live": false}`,
and stopping the stream through the OBS WebSocket, still go straight off air.

## From the API

All of these need `live:control`, and answer with the new state.

| HTTP | WebSocket | |
|---|---|---|
| `GET /end-stream` | `end-stream.get` | The steps, and the run if there's been one |
| `POST /end-stream` | `end-stream.start` | Start. With no `[end_stream]`, it stops the outputs and the recording |
| `POST /end-stream/skip` | `end-stream.skip` | End the current step |
| `POST /end-stream/cancel` | `end-stream.cancel` | Stop here |
| `POST /end-stream/raid` | `end-stream.raid` | Answer `raid = "ask"`: `{"target": "somechannel"}`. `@name` and twitch.tv links work too |
| `POST /end-stream/raid/skip` | `end-stream.raid-skip` | No raid this time |

The `end_stream` event (`live:control`) carries the same state after every change:

```json
{
  "configured": true,
  "steps": [
    { "kind": "scene", "scene": "ending", "hold_s": 20, "required": false },
    { "kind": "stop-outputs", "required": false }
  ],
  "run": {
    "state": "running", "configured": true, "step": 0, "cancelling": false,
    "waiting": "hold", "until_ms": 1798502420000, "remaining_ms": 20000,
    "started_ms": 1798502400000, "ended_ms": null,
    "steps": [
      { "kind": "scene", "scene": "ending", "hold_s": 20, "required": false, "state": "running" },
      { "kind": "stop-outputs", "required": false, "state": "pending" }
    ]
  }
}
```

- **`run`** is `null` until the first one, then stays after it ends. Its `state` is `running`,
  `done`, `cancelled` or `failed`. `done` means it got to the end, so check the steps for failures.
- **`waiting`** is `action` (something's in progress), `hold`, `credits-rest`, `raid-target`,
  `raid-go` (Twitch is counting down) or `null`. Count down from `until_ms` yourself: the event isn't sent every second.
- **Each step's `state`** is `pending`, `running`, `done`, `skipped`, `failed` or `cancelled`, with a
  `message` when there's something to say. A raid step has its `target` once it's known. `done` on a
  raid means it went, unless its `message` says Twitch never confirmed it or you moved on first.
- **A `409`** means it can't do that now: already running, not live or recording, nothing to skip,
  or not asking for a raid. A target that isn't a channel name is a `400`.

**For your own credits page:** a roll the engine starts sends a `credits` event with an `at_ms`. When
your roll finishes, call `credits.rested` with that `{"at_ms": …}` (WebSocket only, `events:read`).
It answers `{"moved": true}` if a step was waiting on it.
