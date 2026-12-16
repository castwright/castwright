# Auto scene switching

The engine can cut scenes for you, two ways: by watching a camera for a microscope arm
swinging in or parking, and by following which app has focus. It's built for one bench —
an overhead camera looking down at a blue work mat, a scope on a boom arm — so it's opt-in
and does nothing without an `[auto_switch]` table. No outside service, no screenshots over
a websocket: the engine reads the camera's frames itself.

## The config

```toml
[auto_switch]
source = "overhead-cam"       # the camera that sees the mat and the arm, by source id
scope_scene = "scope"         # the scene for the arm swung in
overhead_scene = "overhead"   # the scene for the arm parked
mat = [0.04, 0.03, 0.625, 0.62]  # where the mat is: left, top, right, bottom, 0–1
interval_ms = 400             # time between looks, 100–60000
hold = 3                      # looks in a row that must agree
hud = "benchhud"              # the app that means "back to the cameras"

[auto_switch.apps]            # window class = scene id
"org.sigrok.pulseview" = "logic"
openboardview = "board"
```

Only `source`, `scope_scene` and `overhead_scene` are needed; the rest are the defaults
above. Every scene and source named has to exist, or the config is refused with the reason.

## The arm

Each look, the engine takes the watched camera's latest frame, small, and measures how much
of the mat rectangle is covered by something white (the scope head and boom) and how much is
still mat blue. After `hold` looks agree (about 1.2 s at the defaults), the arm has moved:

```text
arm swung in   and the overhead scene is on program  → scope scene
arm parked     and the scope scene is on program     → overhead scene
```

Anything else on program is left alone, so a scene you picked by hand is never fought. A
picture that hasn't changed for 30 looks counts as frozen, and nothing switches until it
moves again.

### Calibrating

It needs a reference picture for each position before it does anything. With the engine
running:

```bash
castwright-engine auto-switch calibrate in       # arm over the work
castwright-engine auto-switch calibrate parked   # arm parked
castwright-engine auto-switch status             # what it sees right now
```

Calibrate a position again to add another reference (different lighting, say);
`auto-switch forget in|parked` drops that position's references. The two positions have to
look different enough to be told apart, or it stays uncalibrated and says so in the log.

References are PNGs in `~/.local/state/castwright/auto-switch/refs/{in,parked}/`
(`CASTWRIGHT_AUTO_SWITCH_DIR` moves the `auto-switch` folder). They're measured again with
the config's `mat` each time they load, so moving the mat rectangle doesn't need a new
calibration.

`status` shows the references, whether it's calibrated, where it thinks the arm is, whether
the picture is frozen, the scene on program, and this look's `white`, `blue` and what it
`sees`.

## Focus

On Linux (KDE Plasma on Wayland), a KWin script tells the engine each time an app window gets
focus. An app listed in `[auto_switch.apps]` gets its scene. The `hud` app gets whichever
camera scene the arm says. Anything else leaves the scene alone, and only a change of app
counts, so clicking around inside one app does nothing.

Apps are matched by KWin's window class or desktop file name, in any case. The engine `.deb`
installs the script as `castwright-focus`; turn it on in System Settings → Window Management →
KWin Scripts. It calls the engine over the session bus
(`io.github.castwright.AutoSwitch`), and does nothing when the engine isn't running.

## Over the API

```text
GET  /auto-switch                                  state:read
POST /auto-switch/calibrate {"position": "in"}     admin
POST /auto-switch/forget    {"position": "parked"} admin
```

The CLI commands call these on the running engine. A 404 means the config has no
`[auto_switch]`.
