# Sources

Most source kinds explain themselves in the config. This page covers the ones that need
something set up outside Castwright too, plus camera controls and the browser source's two
opt-ins.

## RTSP cameras

Most wired IP cameras — the security-style 4K domes and bullets — speak nothing but RTSP, with
H.264 or H.265 over RTP. `kind = "rtsp"` reads them. A wired camera on the LAN beats a Wi-Fi
one: no signal to lose, no battery to run flat.

```toml
[[source]]
id = "overhead"
name = "Overhead"
kind = "rtsp"
uri = "rtsp://192.168.1.64:554/Streaming/Channels/101"
credentials_ref = "keyring:castwright/overhead"
transport = "tcp"      # tcp (default) or udp
latency_ms = 150       # the jitter buffer; default 150
codec = "auto"         # auto (default), h264 or hevc
audio = "drop"
```

Only `uri` is required. Everything else above is the default, except `credentials_ref` and
`audio`.

### The address

The path depends on the brand. The usual ones:

| Camera | Main stream | Sub stream |
| --- | --- | --- |
| Hikvision (and most rebadges) | `rtsp://<ip>:554/Streaming/Channels/101` | `…/Channels/102` |
| Dahua (and Amcrest, Lorex) | `rtsp://<ip>:554/cam/realmonitor?channel=1&subtype=0` | `…&subtype=1` |
| Reolink | `rtsp://<ip>:554/h264Preview_01_main` | `…_01_sub` |

Use the main stream. The sub stream is the camera's low-resolution preview.

**Never put the login in the uri.** `rtsp://admin:password@…` is refused when the config
loads, without the uri being quoted back — a uri ends up in logs, and a password in a log is a
password on a screen share.

### The login

The camera's user and password live in the keyring, as one `user:password` entry, the same way
stream keys do:

```sh
castwright-engine set-stream-key overhead
# paste viewer:the-password and press Enter
```

Then point `credentials_ref` at it: `keyring:castwright/overhead`. (`env:<VAR>` works too, for
tests.) The engine looks the login up each time the camera starts, so a changed password is
picked up by the next retry, and preflight says so before going live if it's missing.

The login goes to the camera through `rtspsrc`'s own user and password settings — never the
uri, the logged pipeline, the API or a source's offline reason. GStreamer's own debug output
(`GST_DEBUG=rtspsrc:5`) can show the camera's authentication exchange, so don't share one of
those logs without reading it first.

Make a separate user on the camera for this — a **viewer** or **operator** role that can watch
the stream and nothing else — rather than handing Castwright the admin login.

### Transport, latency and codec

- **`transport`**: `tcp` carries the video inside the RTSP connection. Nothing's lost on a
  LAN, and there are no UDP ports to open. `udp` is there for the camera that insists.
- **`latency_ms`**: how long the jitter buffer holds packets to put them back in order. A
  wired camera on a LAN needs very little; raise it only if the picture tears or stutters.
  The buffer never holds more than this, so a burst can't leave the picture running late.
- **`codec`**: `auto` reads what the camera sends from its stream description. Set `h264` or
  `hevc` to have the source refuse anything else.

Decoding follows the SRT camera's rules: VA-API where it's on, libav otherwise.
`CASTWRIGHT_SOURCE_VA=off` keeps every source off VA. `CASTWRIGHT_SRT_VA_DECODE=1` decodes
straight to system memory — leave it off on the G11, where it hung the GPU's gfx ring (#757).

**MJPEG isn't taken.** A camera stream set to MJPEG goes offline with "the camera sends MJPEG".
VA JPEG decode hung the G11's GPU, and a camera that does MJPEG does H.264 too — switch it.

Video only, as for the Mevo: the camera's audio track is never set up. Mics go through the
mixer.

### When it's offline

The source says why, in plain words:

- **can't connect to `<host>:554`**: the camera's off, unplugged or on another network.
- **`<host>` turned the login down**: wrong user or password in the keyring entry.
- **`<host>` wants a login**: the camera has auth on and there's no `credentials_ref`.
- **`<host>` has no stream at that path**: the uri's path is wrong for this brand.
- **connected, but no video from `<host>`**: the camera accepted the session and sends
  nothing. Keep that up for a minute across retries and the source says the camera looks
  stuck and needs a power cycle.

The engine retries with the usual backoff, logs the drop-out, and pings the camera while it's
down, the same as an SRT camera. Fallback slates and crops work per item, like any source — a
2× "zoom" is a scene item with a crop.

### Setting up the camera

Most of these cameras are built for a parking lot at 3 am, not a bench under studio light.
Before the first stream, in the camera's web page:

- **Turn off the supplement light, IR and night mode.** Set the day/night switch to **day**
  (or "colour"), not auto. Otherwise a shadow over the lens flips it to black-and-white and
  the IR LEDs light the bench up.
- **Set 30 fps** on the main stream, and the I-frame interval to 30 (one a second), so a
  reconnect gets a picture within a second.
- **Set the bitrate** to constant, around 8 Mbit/s for 4K H.265 or 16 Mbit/s for 4K H.264.
- **Turn off the smart codecs** — H.264+, H.265+, "smart stream" and the like. They stretch
  the keyframe interval and starve the picture of detail when nothing moves.
- **Turn off the on-screen date, time and camera name**, unless you want them on stream.
- **Turn off exposure and white balance automation** you don't want chasing the bench lights,
  or at least lock them once the lighting's set.

### Keep it off the internet

These cameras phone home by default. A camera on the stream has no reason to:

- **Turn off P2P and cloud** — Hik-Connect, EZVIZ, "Easy4ip", "P2P", whatever the brand calls
  it.
- **Turn off UPnP**, so it never opens a port on the router.
- **Change the admin password**, and point the camera's clock at a local NTP server, or none.
- **Block it at the router** if you can: a firewall rule, or a VLAN with no route out. The
  engine only needs to reach it on port 554.

## USB cameras: set the frame rate

**Give a USB camera an `fps`.** Without one the camera picks its own mode, and that can be its
fastest. The engine then decodes frames the program never shows. Our PIXY was sending 60 fps
to a 30 fps program; setting `fps = 30` halved what it cost, from 0.54 of a core to 0.27.

```toml
[[source]]
id = "pixy"
name = "PIXY"
kind = "v4l2"
device = "/dev/v4l/by-id/usb-…-video-index0"
format = "mjpeg"
width = 1920
height = 1080
fps = 30               # match [canvas] fps, unless the camera can't
```

It has to be a mode the camera really has, or the source won't start.
`v4l2-ctl -d <device> --list-formats-ext` lists them.

## Camera controls

A USB camera's exposure, white balance, focus, pan, tilt, zoom and whatever else it lists are
set by the engine itself, through the kernel — no `v4l2-ctl` needed. They live on the source
and go back on every time it starts, so a replug or a power blip doesn't lose them:

```toml
[[source]]
id = "pixy"
name = "PIXY"
kind = "v4l2"
device = "/dev/v4l/by-id/usb-…-video-index0"

[source.controls]
white_balance_automatic = 0
white_balance_temperature = 4800
```

The names are the ones `v4l2-ctl --list-ctrls` prints, so values saved under it carry over.
`CASTWRIGHT_V4L2_CTL=1` goes back to shelling out to `v4l2-ctl`, and so does any non-Linux
build.

- **Changing only controls doesn't restart the camera.** They're set on the running device.
- **Modes go first.** `auto_exposure` is set before `exposure_time_absolute`, and a value its
  mode leaves inactive comes back as skipped, with why, instead of being forced.
- **Over the API:** `GET /sources/{id}/controls` lists the controls, their values now and
  what's saved (`state:read`). `POST /sources/{id}/controls` `{"values": {…}, "save": true}`
  sets them (`scenes:edit`); `"save": false` is for a slider mid-drag. A bad value is a 400
  and sets nothing. Every client hears `source.controls` after a POST.

**The EMEET PIXY** adds its smart controls to the same list: AI mode (standard, tracking,
privacy), gesture control, privacy when no one's there, microphone mode, and the flip and
upside-down settings. They go over the camera's HID interface (`/dev/hidrawN`), which is
root-only by default. Without a udev rule giving the engine's user access, the PIXY shows its
standard controls only and the log says once why.

**A Mevo** opts in with one line on its SRT source:

```toml
[[source]]
id = "mevo"
name = "Mevo"
kind = "srt"
uri = "srt://192.168.1.50:4201"
camera = "mevo"     # controls at the uri's host, port 38000
```

That gives exposure compensation, white balance and tint, zoom and pan (the camera's own crop,
cut from the sensor rather than scaled up in the compositor), and battery, Wi-Fi and streaming
status. While the Mevo app holds the camera, Castwright shows status only and refuses changes
with a 409, rather than knocking the app off. `mevo-ctl` (`cargo run -p castwright-mevo --bin
mevo-ctl`) is the Mevo's `v4l2-ctl`: `status` (from the camera's mDNS announcement), `list
<host>`, `set <host> zoom=150`.

## Browser sources

Two keys on `kind = "browser"`, both off by default:

- **`paint = "gpu"`** paints the page on the GPU, in a second browser helper of its own, and
  hands each frame over as a DMA-BUF that the engine copies on the GPU. It pays off for a page that
  animates all the time — a 1080p starting-soon loop — and saves next to nothing on a
  mostly idle overlay, so it's per source. On our bench at 1080p30, setting it on Spritewright's
  avatar and emote pages together [took about 1.1 cores off](benchmarks/obs-vs-castwright.md#follow-up-painting-the-overlays-on-the-gpu)
  the scene that shows them, for about 225 MiB more VRAM. Linux only, and the engine needs the desktop's
  `DISPLAY` (Xwayland is fine). Without one, or if the picture check that runs before the page
  shows fails, the source paints on the CPU and the log says why. `CASTWRIGHT_BROWSER_GPU=0`
  puts every source back on the CPU.
  **Keep it to pages that keep moving.** Turning it on for all 13 of our bench's pages, instead of
  only those two, saved another 0.12 of a core and took about 300 MiB more VRAM. The full-screen
  Starting Soon page gained the most, about 0.2 of a core.
  **On engine 0.1.133 and older, keep it to pages 1920 px wide.** At some other widths, 400 px for
  one, it can crash the whole engine a few seconds after it starts
  ([#852](https://github.com/castwright/castwright/issues/852)). Newer engines are fine at any width.
- **`reload_when_active = true`** reloads the page each time a scene showing it goes on
  program, so a page that starts something when it loads — a countdown — starts it again.
  It's OBS's "Refresh browser when scene becomes active", and `import-obs` carries that
  setting over. A page that stays on program across a switch isn't reloaded.

### When a page doesn't load

If nothing answers at the page's address, the source draws nothing, so whatever's behind it
shows through. The booth shows it offline with the reason — "the page didn't load:
ERR_CONNECTION_REFUSED" — and the engine keeps retrying, waiting longer between tries, until
the page is back. If the scene item has a fallback, that shows instead.

- **Going live.** A page over the picture that's down only gets a warning. A page at the bottom of
  the scene — a Starting Soon screen — is the picture, so going live is refused until it loads.
  Engine 0.1.129 refuses for both. The booth's [**Go live anyway**](booth.md#going-live-and-ending) gets
  past it if you'd rather start without the page.
- **An error page from the server still shows.** A 404 or a 500 is a page the server sent, so
  it's drawn like any other.
- **A frame inside the page that can't load** doesn't count. The rest of the page stays up.
- **Engine 0.1.128 and older** drew Chromium's own white error page instead, over whatever was
  behind it.

### Looking inside the browser

For debugging only: set `CASTWRIGHT_BROWSER_DEBUG_PORT=<port>` (1024 or above) in the
engine's environment, and the browser helper opens Chromium's DevTools on
`127.0.0.1:<port>`. It's off unless set, and the helper picks it up from the engine. Needs
engine 0.1.93 or later.

- **`http://127.0.0.1:<port>/json/list`** lists the pages and frames each browser source holds.
- **`SystemInfo.getProcessInfo`** over the DevTools websocket lists Chromium's processes by
  type — renderers, GPU, network and so on.

It has to be this variable: CEF ignores `--remote-debugging-port` in
`CASTWRIGHT_BROWSER_FLAGS`. Anything on the machine can drive the pages while it's open,
so leave it off when you stream.
