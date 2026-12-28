# Auto scene switching and transitions

The engine can cut scenes for you. Rules live on the scene they switch away from, the way
filters live on a source, and how a switch looks — a cut or a fade — is set apart from what
triggers it. Nothing switches by itself unless a rule says so: a scene with no rules stays
put.

No outside service, no screenshots over a websocket. The engine reads its own camera
frames, its own source health, and window focus from KDE.

## Rules

```toml
[[scene]]
id = "overhead"
[[scene.switch]]
when = "arm-in"              # the scope arm swung in
to = "scope"
[[scene.switch]]
when = "source-lost"
source = "overhead-cam"      # down for after_ms (2000 by default)
to = "pixy-cam"

[[scene]]
id = "intro"
[[scene.switch]]
when = "after"
seconds = 90
to = "overhead"
transition = { type = "fade", ms = 800 }   # this rule only

[[switch]]                   # show-wide: from any scene
when = "focus"
app = "openboardview"
to = "board"
```

A rule is `when`, `to` and an optional `transition`. The kinds:

| `when` | Settings | Fires when |
|---|---|---|
| `arm-in` | — | The scope arm swings in. Needs the [arm detector](#the-arm-detector). |
| `arm-parked` | — | The arm parks. Needs the arm detector. |
| `focus` | `app` | That app gets focus: its window class or desktop file name, any case. Needs the [KWin script](#focus). |
| `after` | `seconds` (1–86400) | The scene has been on program that long. Once per visit. |
| `source-lost` | `source`, `after_ms` (2000, up to 600000) | That source has been stalled, offline or failed that long. Once per visit. A source still starting doesn't count. |

`source-lost` counts from the loss, so if you pick the scene back by hand while the camera's
still dead, it falls back again.

**Order:** the program scene's own rules first, then the show-wide `[[switch]]` rules, then
the older `[auto_switch]` keys. The first match wins. A rule can't switch a scene to itself.

## Transitions

```toml
[transition]                 # the show's default; a cut when absent
type = "fade"
ms = 300

[[scene]]
id = "scope"
transition = { type = "fade", ms = 500 }   # how switching *into* this scene looks
```

`type` is `cut` or `fade`, and a fade is at most 10000 ms. A switch uses the rule's
transition, else the target scene's, else `[transition]`, else a cut.

Switches by hand go by the same chain now: `POST /program/scene`, `program.switch` and
obs-websocket's `SetCurrentProgramScene` take the target scene's transition, then the
show's — OBS's per-scene transition override. A request that names a transition still wins.

## The arm detector

`[auto_switch]` is a sensor: it watches a camera for a microscope arm over a blue work mat,
and feeds `arm-in` and `arm-parked`. It's built for one bench — an overhead camera looking
down, a scope on a boom arm — so leave it out if that's not yours.

```toml
[auto_switch]
source = "overhead-cam"          # the camera that sees the mat and the arm
mat = [0.04, 0.03, 0.625, 0.62]  # where the mat is: left, top, right, bottom, 0–1
interval_ms = 400                # time between looks, 100–60000
hold = 3                         # looks in a row that must agree
steady = 0.1                     # how much those looks may wobble, above 0 to 1
```

Only `source` is needed; the rest are the defaults. Each look, the engine takes the camera's
latest frame, small, and measures how much of the mat is covered by something white (the
scope head and boom) and how much is still mat blue. After `hold` looks agree — about 1.2 s
at the defaults — the arm has moved. A picture that hasn't changed for 30 looks counts as
frozen, and the arm reads as unsure until it moves.

**A glitch doesn't switch.** The looks behind a move also have to agree on *how much* white
the camera sees: after the oldest one (the arm may still have been on its way), they can't
spread by more than `steady`. A smear or a flicker that jumps around keeps the switch waiting,
and the log says `auto switch: arm in looks unsteady (...), waiting for it to settle`. A frame
identical to the one before — a camera holding a smeared frame until its next keyframe — isn't
counted at all. A real arm move costs a look or two more while it settles, so `hold = 3`
usually stays right. Needs engine 0.1.98 or later.

Since engine 0.1.90, the first settled reading counts even though the arm didn't move. At engine start, and after
the references change, it puts program on the camera the arm says — parked while
`scope_scene` is on → `overhead_scene`, in while `overhead_scene` is on → `scope_scene`. So
an engine that starts on the wrong camera doesn't sit there until the arm moves. Any other
scene on program is left alone.

After the camera drops out or freezes, that first reading only corrects a camera the auto
switch put on itself, still on program as it was when the picture went. A camera you picked
by hand stays until the arm actually moves — a Wi-Fi blip doesn't undo it. Each switch the
arm makes logs the looks behind it (white and blue shares, and the limits they were held to),
so a false switch can be traced from the log.

### Calibrating

The detector needs a reference picture for each position. With the engine running:

```bash
castwright-engine auto-switch calibrate in       # arm over the work
castwright-engine auto-switch calibrate parked   # arm parked
castwright-engine auto-switch status             # what it sees right now
```

Calibrate a position again to add another reference (different lighting, say);
`auto-switch forget in|parked` drops that position's references. The two positions have to
look different enough to be told apart, or the arm rules don't fire and the log says so.
With no `[auto_switch]` table, calibrating answers 409: there's no arm detector.

References are PNGs in `~/.local/state/castwright/auto-switch/refs/{in,parked}/`
(`CASTWRIGHT_AUTO_SWITCH_DIR` moves the `auto-switch` folder). They're measured again with
the config's `mat` each time they load, so moving the mat rectangle doesn't need a new
calibration.

### The older keys

Before rules, `[auto_switch]` held the switching too. Those keys still work, read as the
matching rules, so an existing config needs no change:

```toml
[auto_switch]
source = "overhead-cam"
scope_scene = "scope"         # arm in, from overhead → scope
overhead_scene = "overhead"   # arm parked, from scope → overhead
hud = "benchhud"              # this app's focus → whichever camera scene the arm says

[auto_switch.apps]            # app = scene
"org.sigrok.pulseview" = "logic"
```

`scope_scene` and `overhead_scene` go together, or neither. They come last in the order, so a
scene's own rules win over them.

## Focus

On Linux (KDE Plasma on Wayland), a KWin script tells the engine each time an app window gets
focus. Only a change of app counts, so clicking around inside one app does nothing. The engine
`.deb` installs the script as `castwright-focus`; turn it on in System Settings → Window
Management → KWin Scripts. It calls the engine over the session bus
(`io.github.castwright.AutoSwitch`), and does nothing when the engine isn't running.

## Over the API

```text
GET  /auto-switch                                  state:read
GET  /auto-switch/kinds                            state:read
POST /auto-switch/calibrate {"position": "in"}     admin
POST /auto-switch/forget    {"position": "parked"} admin
```

`GET /auto-switch` shows the program scene's `rules` and how long it's been on program
(`in_scene_s`). With a detector it also shows the references, whether it's calibrated, where
it thinks the arm is, whether the picture is frozen, and this look's `white`, `blue` and what
it `sees`; with none, `detector` is `null`. `GET /auto-switch/kinds` lists every rule kind and
transition with its settings and ranges, for an editor. The `auto-switch` CLI commands call
these on the running engine.

Auto switching runs when there's an `[auto_switch]` table or any rule. Rules and transitions
are read from the live config, so changing them needs no restart.
