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

The kinds: `follow`, `sub`, `resub`, `gift`, `cheer`, `raid`, `redemption`, `hype_train`, `charity` (Twitch), `super_chat`, `super_sticker`, `member`, `member_milestone`, `member_gift` (YouTube), `donation` — tips from StreamElements, Streamlabs, Ko-fi and Buy Me a Coffee — and `purchase`, merch and store purchases through StreamElements.

A new YouTube subscriber is a `youtube` `follow` — free, like a Twitch follow — and the box says "{user} subscribed" for it unless `[alerts.kinds.follow] template` says otherwise (a template set there is used for both platforms). The engine looks for new subscribers once a minute while live; YouTube lists only public subscriptions, so someone who keeps theirs private never shows, and a channel alerts once per stream however often it toggles the button.

Template placeholders: `{user}`, `{amount}`, `{count}`, `{bits}`, `{money}`, `{viewers}`, `{tier}`, `{level}`.

## Page options

Add these to the overlay URL (`/overlays/alerts?token=…&look=plain`):

| Option | Default | What it does |
|---|---|---|
| `position` | `center` | Where the box sits in the page: `center`, `top`, `bottom`, `left`, `right`, or a corner — `top-left`, `top-right`, `bottom-left`, `bottom-right`. Text lines up with the side it sits on. |
| `margin` | `13` | Space between the box and the page's edges, in px. Left out, it's 0.6em — 13 px at the stock font size. |
| `look` | `card` | `card` is a themed panel with a coloured kind label and a time bar. `plain` is white text with a 1 px dark outline and a soft shadow, and nothing behind it — for an alert laid straight over the camera. |
| `size` | `0` (30 px card, 36 px plain) | The alert's main line, in px. In the plain look the kind label and the message scale with it. |
| `text` | `off` | `on` shows the viewer's message under the alert. |
| `sound` | `on` | `off` mutes the alert sounds on this copy of the page. |

## Over a camera

Size the browser source to the corner you want and place it there, rather than laying a full-canvas page over the whole frame. A full-canvas source costs a 1920×1080 render for a box a quarter that size, and a centred alert lands on the work.

For the bottom-right corner of a 1920×1080 canvas with a 24 px margin — the margin is in the scene transform (1920 − 513 − 24 = 1383), so the page itself takes `margin=0`:

```toml
[[source]]
id = "cw-alerts"
name = "Castwright alerts"
kind = "browser"
url = "http://127.0.0.1:4466/overlays/alerts?token=…&text=on&look=plain&position=bottom-right&margin=0"
width = 513
height = 432
audio = "drop"

# in each scene
[[scene.items]]
source = "cw-alerts"

[scene.items.transform]
x = 1383.0
y = 624.0
width = 513.0
height = 432.0
```

The plain look reads on a light mat, a dark microscope image and a white page alike. There's no emote-explosion effect, and there won't be — it covers the board.
