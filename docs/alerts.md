# The alert box

The engine serves its own alert box at `/overlays/alerts` — a browser source like any other, no third-party overlay service. It shows one alert at a time from the engine's queue, so pause, skip and replay act on every copy of the page at once.

## Which events make an alert

Every kind is off until `[alerts]` turns it on. That way the native box can run beside another alert source and take over one kind at a time.

```toml
[alerts]
gap_ms = 800                     # quiet time between two alerts

[alerts.kinds.follow]
enabled = true

[alerts.kinds.cheer]
enabled = true
min = 100                        # bits; money kinds count whole units of their own currency
template = "{user} cheered {bits} bits"
sound = "/home/me/sounds/cheer.ogg"   # a local file, never a URL
volume = 0.8
duration_ms = 7000
```

The kinds, by where they come from:

- **Twitch:** `follow`, `sub`, `resub`, `gift`, `cheer`, `raid`, `redemption`, `hype_train`, `charity`.
- **YouTube:** `follow` (a new subscriber, below), `super_chat`, `super_sticker`, `member`, `member_milestone`, `member_gift`.
- **Tips:** `donation`, from StreamElements, Streamlabs, Ko-fi and Buy Me a Coffee.
- **Purchases:** `purchase`, merch and store purchases through StreamElements (below).

Template placeholders: `{user}`, `{amount}`, `{count}`, `{bits}`, `{money}`, `{viewers}`, `{tier}`, `{level}`.

### Purchases

A merch or store purchase through [StreamElements](streamelements.md) is a `purchase` event. It's off like every other kind, so turn it on:

```toml
[alerts.kinds.purchase]
enabled = true
```

The default wording is "{user} made a purchase". The viewer's message is the buyer's own, else what they bought (`Hoodie, Sticker ×3`), and it shows only with `text=on`. A purchase isn't a tip: it adds to no tip total, goal or credits group. A purchase with no price still makes an alert.

### New YouTube subscribers

A new YouTube subscriber is a `youtube` `follow` — free, like a Twitch follow, so it fills no paid-sub goal. `[alerts.kinds.follow] enabled = true` turns on both platforms. The box says "{user} subscribed" for YouTube unless `[alerts.kinds.follow] template` says otherwise, and a template set there is used for both.

The engine checks for new subscribers once a minute while live, through the same YouTube sign-in as the viewer counts. The first check only notes who's already there. There are two limits:

- **Only public subscriptions show.** YouTube lists a subscriber only if they keep their subscriptions public, so a private one never alerts. There's no way around this from the API.
- **Once per channel per stream.** Someone who unsubscribes and subscribes again alerts once, however often they press the button.

Each check costs one unit of the day's YouTube quota, about 60 an hour on top of the viewer counts.

## Page options

Add these to the overlay URL (`/overlays/alerts?token=…&look=plain`). The token comes from `castwright-engine overlay-token`; it reads stream events and on-air data, nothing else.

| Option | Default | What it does |
|---|---|---|
| `position` | `center` | Where the box sits in the page: `center`, `top`, `bottom`, `left`, `right`, or a corner — `top-left`, `top-right`, `bottom-left`, `bottom-right`. Text lines up with the side it sits on. |
| `margin` | `13` | Space between the box and the page's edges, in px, 0–400. Left out, it's 0.6em — 13 px at the stock font size. |
| `look` | `card` | `card` is a themed panel with a coloured kind label and a time bar. `plain` is white text with a 1 px dark outline and a soft shadow, and nothing behind it — for an alert laid straight over the camera. |
| `size` | `0` | The alert's main line, in px, up to 200. `0` uses the look's own size: 30 px for `card`, 36 px for `plain`. Anything from 1 to 7 is 8. In the plain look the kind label and the message scale with it. |
| `text` | `off` | `on` shows the viewer's message under the alert. |
| `sound` | `on` | `off` mutes the alert sounds on this copy of the page. |

The engine checks the values when it serves the page: a bad one (`position=bottom-centre`, `margin=-5`) gets a 400 that says which option and why, instead of a page that quietly ignores it. An option the page doesn't know is ignored.

## Over a camera

Size the browser source to the corner you want and place it there, rather than laying a full-canvas page over the whole frame. A full-canvas source costs a 1920×1080 render for a box a quarter that size, and a centred alert lands on the work.

For a 480×360 box in the bottom-right corner of a 1920×1080 canvas, 40 px in from the edges — the margin is in the scene transform (1920 − 480 − 40 = 1400, 1080 − 360 − 40 = 680), so the page itself takes `margin=0`:

```toml
[[source]]
id = "cw-alerts"
name = "Castwright alerts"
kind = "browser"
url = "http://127.0.0.1:4466/overlays/alerts?token=…&text=on&look=plain&position=bottom-right&margin=0"
width = 480
height = 360
audio = "drop"

# in each scene
[[scene.items]]
source = "cw-alerts"

[scene.items.transform]
x = 1400.0
y = 680.0
width = 480.0
height = 360.0
```

The plain look reads on a light mat, a dark microscope image and a white page alike. There's no emote-explosion effect, and there won't be — it covers the board.

## Moving from StreamElements alerts

The switch works one kind at a time, since every kind starts off. Leave the StreamElements alert box running until the native one covers what you use, then remove it. These steps are for an OBS browser source; in Castwright itself it's the `[[source]]` above.

1. **Turn on the kinds you want** under `[alerts.kinds.*]`, including `purchase` if you sell merch through StreamElements. Then turn the same kinds off in the StreamElements alert box, so nothing alerts twice.
2. **Add a browser source** pointing at `http://<engine>:4466/overlays/alerts?token=…`, sized to the box rather than the canvas — 480×360 is a good start for one line of plain text plus a message.
3. **Add the page options.** `look=plain` for text straight over the camera, `position` for the corner the box sits in, `margin=0` if the source's own placement sets the gap, and `text=on` if you showed viewer messages before.
4. **Place it** in the corner, in every scene that had the old alert box. Same corner as `position`, so the text hugs the edge.
5. **Test each kind** with `stream-events.test`. StreamElements' emulate button works too: a test tip or purchase goes through the engine and plays the box without reaching any totals.

What doesn't carry over: StreamElements' per-alert images, animations and emote effects. The native box is text and a sound per kind.
