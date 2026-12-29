# Internet radio

Castwright can send Program's audio to an Icecast or SHOUTcast server, with no video attached —
the job BUTT usually does. Each radio output starts and stops on its own, so a radio-only show
works without going live anywhere else.

Needs engine 0.1.140 or later.

!!! note "What's been tried"
    MP3, Opus and Vorbis have run against a real Icecast 2.5 on the same machine: listeners,
    reconnecting, and a wrong password. **SHOUTcast and a real server over TLS haven't been tried
    yet** — those are only covered by automated tests.

## Set one up

Add a `[[radio]]` to the [config](getting-started.md):

```toml
[[radio]]
id = "night"
name = "Night radio"
host = "radio.example.net"
port = 8443
mount = "/live"
tls = true
bitrate_kbps = 192
genre = "Bass"
```

Then store the server's source password. It goes in the system keyring, never in the config:

```bash
castwright-engine set-radio-password night
```

Paste it and press Enter. Nothing shows as you type. The last word is the radio's `id`.

Restart the engine after editing the file. A new password doesn't need a restart — it's read each
time the radio starts.

Now press **Start** in the booth's [Radio panel](booth.md#radio), or
[start it from the API](#from-the-api).

## The settings

| Key | Default | |
|---|---|---|
| `id` | required | What the password command and the API call it |
| `name` | required | What the booth shows |
| `protocol` | `"icecast"` | `"icecast"` (Icecast 2.4 or later) or `"shoutcast"` (v1) |
| `host` | required | A name or address only: no `https://`, no port, no path |
| `port` | required | The port listeners use. For SHOUTcast, the engine sends to the one above it |
| `mount` | required on Icecast | The mount point, like `/live`. SHOUTcast v1 has none |
| `tls` | `false` | Encrypt the connection. [More below](#tls-or-nothing) |
| `username` | `"source"` | Icecast only |
| `password_ref` | the entry `set-radio-password` makes | Another place to read the password: `keyring:<service>/<account>` or `env:<VAR>` |
| `codec` | `"mp3"` | `"mp3"`, `"opus"` or `"vorbis"`. The last two go out in Ogg |
| `bitrate_kbps` | `128` | 8 to 512 |
| `mode` | `"cbr"` | `"vbr"` lets the rate move around `bitrate_kbps` |
| `sample_rate` | `44100`, or `48000` for Opus | In Hz. Opus takes 8000, 12000, 16000, 24000 or 48000 |
| `channels` | `2` | `1` for mono |
| `stream_name` | `name` | The name listeners and directories see |
| `description`, `genre`, `url` | none | Sent to the server with the stream. SHOUTcast v1 doesn't get the description |
| `public` | `false` | Ask the server to list the stream in its public directory |
| `reconnect_delay_s` | `5` | How long to wait before trying again |
| `retry_limit` | `10` | Failed retries in a row before it gives up. `0` never gives up |
| `with_go_live` | `false` | Also start with Go Live and stop when you go off air |
| `now_playing` | `"cdj"` | `"cdj"` takes titles from the CDJs when there are any. `"manual"` only shows what you send. [More below](#now-playing) |

It carries Program's mix — everything your stream's viewers hear, mic and alerts included. There's
no way to pick a different [mix bus](audio.md) yet.

**Not sure about the codec? Keep MP3.** Every player takes it, and Now Playing works.

### TLS or nothing

With `tls = true`, the connection is encrypted and the certificate checked before the engine sends
anything, password included. If that fails, the radio reports an error. It never falls back to
plain text.

The certificate has to come from a public authority, such as Let's Encrypt. A self-signed one is
refused.

With `tls = false`, the source password crosses the network readable to anyone on the way. Fine on
your own network, a bad idea over the internet.

## With Go Live, or without

- **By default a radio is separate.** Going live doesn't start it, and ending the stream doesn't
  stop it.
- **`with_go_live = true` ties it to the stream.** It starts when you go live and stops when you go
  off air. If you'd already started it yourself, it keeps running after the stream.
- **A radio can't hold up your stream.** Each one runs on its own, so a dead radio server doesn't
  delay or fail going live.

## Now Playing

Set the title from the booth's Radio panel or the API, up to 512 characters on one line. The engine
sends the current title again after a reconnect, since the server forgets it.

- **MP3 and Vorbis** both work. On MP3, characters outside Western European ones — a long dash, `♫` —
  can come through as codes, so stick to a plain hyphen.
- **Opus needs engine 0.1.141 or later.** Icecast ignores a title sent alongside an Opus
  stream, so the engine puts it inside the stream instead. It changes without reconnecting.
- **On MP3 and Vorbis, set the title once the radio is live.** On engine 0.1.141 and older, setting it
  while the radio is stopped fails with *the server answered 404 to the metadata update*, and the
  title is lost. Opus doesn't have this problem.

Opus and Vorbis title changes have been checked against a real Icecast 2.5 server.

### From the CDJs

With the [CDJs set up](dj.md#config), a radio that's live gets each new track as `Artist - Title`. There's
nothing else to switch on.

- **You don't need a video stream.** Starting the radio is enough. Engine 0.1.140 is the exception:
  it only reads the CDJs while you're live with `DJ` in the stream's title.
- **A radio-only show doesn't keep a tracklist.** That, and `!id` in chat, still need a
  [DJ stream](dj.md#when-it-runs).
- **You can still send your own title.** It stays until the next track.
- **A track with no title is skipped**, and the last one stays up.
- **`now_playing = "manual"`** keeps the CDJs out of it. Use that when the radio should show one fixed
  title all night.

This hasn't been tried with real CDJs.

## When it can't connect

| State | What's happening |
|---|---|
| `disconnected` | Stopped |
| `connecting` | Reaching the server |
| `live` | On air |
| `reconnecting` | It dropped. The engine waits `reconnect_delay_s` and tries again |
| `error` | It gave up. Fix the cause, then start it again |

A missing or refused password goes straight to `error`, because trying again won't fix it.
Common errors:

| The error says | Do this |
|---|---|
| `no source password in the keyring` | Run the `set-radio-password` command it gives you |
| `the server refused the source user or password (401)` | Check `username`, and store the password again |
| `the server refused the mount (403)` | Something else may be streaming to that mount, or your user isn't allowed on it |
| `the server doesn't take PUT (405)` | The server is probably older than Icecast 2.4 |
| `TLS to … failed` | Check that `port` is the server's TLS port, and that its certificate is a public one |

## From the API

| HTTP | WebSocket | Scope | |
|---|---|---|---|
| `GET /radio` | `radio.list` | `state:read` | Every radio: `{"radios": […]}` |
| `GET /radio/{id}` | `radio.get` | `state:read` | One radio |
| `POST /radio/{id}/start` | `radio.start` | `live:control` | Start it. Answers right away and connects afterwards |
| `POST /radio/{id}/stop` | `radio.stop` | `live:control` | Stop it |
| `POST /radio/{id}/metadata` | `radio.metadata` | `live:control` | Set Now Playing: `{"song": "Artist - Title"}` |
| `GET /radio/{id}/listeners` | `radio.listeners` | `state:read` | Ask the server for its listener count now |

The WebSocket methods take the `id` as a parameter.

```bash
curl -s -X POST -H "Authorization: Bearer $TOKEN" http://127.0.0.1:4466/radio/night/start
```

- **Each radio** comes back with `id`, `name`, `protocol`, `server`, `host`, `port`, `mount`,
  `tls`, `codec`, `bitrate_kbps`, `with_go_live`, `state`, `error`, `retries`, `listeners`,
  `bytes_sent`, `uptime_s`, `now_playing`, `now_playing_from` (`cdj` or `manual`) and `started_by`
  (`api`, `live` or `null`).
- **The `radio` event** (`state:read`) carries the same fields whenever the state, listeners or Now
  Playing change. While a radio is live, the engine asks the server for listeners every 15 seconds.
- **An unknown `id` is a 404.** A server that refuses the title, or won't give a listener count, is
  a 409 with the reason.

## Coming from obs-radio-output

A tool that drives OBS's [obs-radio-output](https://github.com/Tech-Noid-Systems/obs-radio-output)
plugin over obs-websocket can drive Castwright's radio the same way. Send `CallVendorRequest` with
the vendor name `obs-radio-output`:

| Request | |
|---|---|
| `radio.status` | Whether it's on, plus the server and codec. `state` says `connected` where Castwright says `live` |
| `radio.start`, `radio.stop` | |
| `radio.pushMetadata` | Set Now Playing: `{"title": "Artist - Title"}` |
| `radio.getListeners` | The last count, up to 15 seconds old. `-1` when there isn't one |

- **The plugin has one output and Castwright can have several.** These requests go to the first
  `[[radio]]` in your config unless you add its `id` to the request data.
- **`radio.applyConfig` is refused.** Radios are set up in the config file.
- **Failures come back as `"ok": false`** with an `error`, inside a request that itself succeeded —
  the way the plugin does it.
