# Sources

Most source kinds explain themselves in the config. This page covers the ones that need
something set up outside Castwright too.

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

Decoding follows the SRT camera's rules: VA-API on the G11 where it's on
(`CASTWRIGHT_SRT_VA_DECODE=1` decodes straight to system memory; `CASTWRIGHT_SOURCE_VA=off`
keeps every source off VA), libav otherwise.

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
