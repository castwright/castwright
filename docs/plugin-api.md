<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Castwright plugin API, v1

A plugin is a separate program that adds to Castwright: chat, stream events, browser
sources, booth docks, and actions the booth and the Stream Deck can call. Chatwright (duplexchat
before its 2.0.0) is the first one. This document is the contract between the engine, plugins and the clients
that manage them. The JSON Schemas in [`schemas/plugin/v1/`](../schemas/plugin/v1/) are
the machine-readable half of it.

**One rule shapes all of it: the stream stays up.** A plugin is a process the engine can
kill. A plugin that hangs, crashes or floods the API can't stall program output.

**Licence.** This document and the schemas are MIT OR Apache-2.0
([`LICENSE-plugin-api`](LICENSE-plugin-api), [`schemas/plugin/LICENSE`](../schemas/plugin/LICENSE)),
so a plugin under any licence can copy them or generate types from them. The engine is
AGPL-3.0, and that doesn't change. A plugin talks to it over a socket and never links
against it. Don't depend on an engine crate, `castwright-api` included. (#242)

**Status.** This is v1 as agreed in #231 on 2026-12-07. The engine side is built by
#233–#239, the conformance suite by #240 and the Stream Deck key by #241. Until those
land, this document is ahead of the code. Where they disagree, fix whichever is wrong,
in the same PR.

Words used here:

- **Engine**: `castwright-engine`, the headless process with the API.
- **Plugin**: a program that connects with a *plugin token* and says `plugin.hello`.
- **Client**: anything else on the API with a token: the booth, the tablet page,
  the Stream Deck, overlay pages.
- **Provider**: whoever the engine takes chat, events or counts from for one platform.
  That's the engine itself, a plugin, or nobody.

## Contents

1. [Process model](#1-process-model)
2. [The manifest](#2-the-manifest)
3. [Scopes and tokens](#3-scopes-and-tokens)
4. [Connecting: `plugin.hello`](#4-connecting-pluginhello)
5. [Lifecycle](#5-lifecycle)
6. [Managing plugins: `plugins.*`](#6-managing-plugins-plugins)
7. [Actions](#7-actions)
8. [The chat stream](#8-the-chat-stream)
9. [Stream events from a plugin](#9-stream-events-from-a-plugin)
10. [Providers](#10-providers)
11. [`plugin://` URLs](#11-plugin-urls)
12. [Stream info](#12-stream-info)
13. [Versioning](#13-versioning)
14. [Schemas and the CI check](#14-schemas-and-the-ci-check)
15. [Not in v1](#15-not-in-v1)

## 1. Process model

**Out of process only.** A plugin is its own program, in any language. It talks to the
engine over the API the booth uses: JSON frames on the `/ws` WebSocket, plus HTTP for a few
things. Nothing loads into the engine. In-process kinds (WGSL filters, WASM) may come
later, with their own permission and licence decision. The manifest's `kind` field is
reserved for them.

A plugin runs one of two ways:

- **Managed.** The engine starts it from the manifest's `[run]`, watches it, restarts it
  when it dies, and stops it on exit.
- **Attached.** It's already running (a systemd unit, a launchd agent, something you started
  by hand) and connects with a token made for it. The engine tracks the connection but
  doesn't own the process. This is how the bench moves Chatwright over without touching
  `multichat.service` on day one.

Both kinds need a manifest. An attach-only plugin leaves out `[run]`. A managed plugin
can also attach: if it's running when the engine starts, and connects first, the engine
treats it as attached until it goes away.

### What a managed plugin gets

The engine starts `[run].command` with `[run].args`, in the plugin's folder, in its own
process group (a kill-on-close Job Object on Windows), with these in its environment:

| Variable | Value |
|---|---|
| `CASTWRIGHT_API` | The engine's base URL, e.g. `http://127.0.0.1:4466`. The WebSocket is `<CASTWRIGHT_API>/ws`. |
| `CASTWRIGHT_PLUGIN_ID` | The plugin's id. |
| `CASTWRIGHT_PLUGIN_TOKEN_FILE` | The path of a file holding its token, mode 0600, under the engine's runtime dir. A fresh token every start. The file is deleted, and the token revoked, when the plugin stops. |
| `CASTWRIGHT_PLUGIN_API` | The plugin API majors the engine supports, comma-separated, e.g. `1`. |

Nothing else of the engine's own environment that starts with `CASTWRIGHT_` reaches a
plugin. The rest (`PATH`, `HOME`, …) does. stdin is closed. On Linux a plugin gets SIGKILL
if the engine dies; elsewhere, exit when your socket closes and doesn't come back.

**A token never goes on a command line, in an environment variable or in a log.** Read the
file, then forget the path if you like. Send the token as `Authorization: Bearer <token>`.
The API also accepts `?token=` for browsers, but a plugin can set headers, so use the
header.

stdout and stderr go to a per-plugin rotating log in the engine's state dir. The plugin
manager shows it (`plugins.log`). Don't print secrets.

### Frames

The same as every other `/ws` client:

```text
→ {"id": 1, "method": "chat.get", "params": {"limit": 50}}
← {"id": 1, "result": {"messages": [...]}}
← {"id": 2, "error": {"code": 403, "message": "…"}}
← {"event": "chat.message", "data": {...}}
```

An error's `code` is the HTTP status the same call gets over HTTP. `id` is the caller's,
echoed back. The engine sends events whenever it likes, in between results.

## 2. The manifest

Each plugin is a folder under `<config>/castwright/plugins/<id>/` holding a
`castwright-plugin.toml`. `<config>` is the OS's config dir: `~/.config` on Linux,
`~/Library/Application Support` on macOS, `%APPDATA%` on Windows. The folder's name must
be the manifest's `id`.

This is Chatwright's:

```toml schema=manifest.schema.json
id = "chatwright"
name = "Chatwright"
version = "2.0.0"
api = "1"
licence = "MIT"
homepage = "https://github.com/castwright/chatwright"
description = "Two-way stream chat: one feed in, replies out. Twitch and YouTube today."

permissions = [
  "chat:publish",
  "chat:feed:youtube",
  "events:publish:twitch",
  "events:publish:youtube",
  "data:write:own",
  "actions:provide",
  "sources:provide",
  "docks:provide",
]

[run]
command = "chatwright"
args = ["--castwright"]
health = "/healthz"

[provides]
sources = [{ id = "overlay", name = "Chat overlay", path = "/overlay", size = [450, 700] }]
docks = [{ id = "dock", name = "Chat", path = "/dock" }]
actions = [
  { id = "chat.send", name = "Send to chat", params = "schemas/chat-send.json" },
  { id = "chat.clear", name = "Clear chat", params = "schemas/chat-clear.json" },
  { id = "chat.target.get", name = "Reply target" },
  { id = "chat.target.set", name = "Set reply target", params = "schemas/chat-target-set.json" },
]
```

| Key | Required | Meaning |
|---|---|---|
| `id` | yes | `[a-z0-9][a-z0-9-]*`, at most 40 characters, unique on the machine. `engine` and `off` are taken. |
| `name` | yes | Shown in the plugin manager. |
| `version` | yes | The plugin's own semver. Unrelated to `api`. |
| `api` | yes | The plugin API major it speaks: `"1"`. |
| `permissions` | yes | The scopes it may ever hold (section 3). Can be empty. |
| `kind` | no | `"process"`, the only v1 kind and the default. |
| `licence` | no | An SPDX expression, shown in the plugin manager. |
| `homepage`, `description` | no | Shown in the plugin manager. |
| `[run]` | no | `command`, `args`, `health`. Without it the plugin is attach-only. `command` is a path relative to the folder, an absolute path, or a bare name looked up in the folder and then on `PATH`. `health` is an HTTP path on the plugin's `base_url` that answers 2xx while it's well. |
| `[provides]` | no | `sources`, `docks` and `actions` it can offer. Each needs its matching `*:provide` permission. A source's `size` is its default `[width, height]`. An action's `params` is a JSON Schema file, relative to the folder. Without one, the action takes no params. |

**Discovery.** The engine scans the plugins folder at start and on `plugins.rescan`. A
folder without a manifest is ignored. A bad manifest shows up as `invalid`, with the reason,
and never stops the engine starting. Two folders claiming one id are both `invalid`. The
engine ignores keys it doesn't know, with a warning, so a manifest written for a later v1
still loads. The schema is stricter and refuses unknown keys, which catches typos in CI.

**Nothing runs until it's enabled.** A new plugin is `found`. Enabling it shows the
person its permissions, like a phone's install prompt. What they approve is saved in the
engine config:

```toml schema=none
[plugins.chatwright]
enabled = true
granted = ["chat:publish", "events:publish:youtube", "state:read", "data:write:own",
           "actions:provide", "sources:provide", "docks:provide"]
asked = ["chat:publish", "events:publish:twitch", "events:publish:youtube", "state:read",
         "data:write:own", "actions:provide", "sources:provide", "docks:provide"]
```

The grant is what was approved, intersected with the manifest. It can be less than the
manifest asks for, and here it leaves out `events:publish:twitch` because the engine is the
Twitch events provider. A plugin works with what it was given. Calls outside the grant get
403. `asked` is the manifest's `permissions` at the time the grant was approved, saved with
it so the engine can tell "approved less" from "asks for more now". An attached plugin also
has `token`, the id of the token made for it (section 3). A bad entry here is a warning at
start and leaves that plugin off; it never stops the engine.

**The manifest is the ceiling.** When a rescan finds a manifest asking for a scope outside
`asked` (or, if `asked` is missing, outside `granted`), the plugin goes to `needs-approval`
and is stopped until someone approves the new list. A manifest that asks for less just
shrinks the grant. At runtime a plugin can offer less than its manifest says, never more.

## 3. Scopes and tokens

Every WebSocket method and HTTP route needs one scope. A token carries a set of scopes,
and a call outside the set gets 403. **The tables below are normative.** The code's copy
is `crates/castwright-api/src/scopes.rs` (#233), and a test there fails for any route or
method without an entry. A new method or route adds its row in both places, in the same
PR.

### The scopes

| Scope | Allows |
|---|---|
| `state:read` | Reading the engine's state: status, stats, program, live, stream info, audio, profiles, stream type, catalog, themes, the preview, scene stills, auto switching, camera controls and stream markers. |
| `data:read` | Reading and watching on-air data keys, and the token's own `plugin.<id>.*`. Only `admin` reads off-air keys. |
| `data:write:own` | Writing keys under `plugin.<id>.*`. From #238, also the count keys of the slots it provides (section 10). Nothing else. |
| `chat:publish` | Publishing to the chat stream, for platforms where it's the chat provider. |
| `chat:read` | Reading the chat stream. |
| `chat:feed:youtube` | Hearing the engine's own YouTube chat feed while it's live: `chat.youtube.*` events (section 8). |
| `events:publish:twitch`, `events:publish:youtube`, `events:publish:external` | Publishing stream events for that platform. Twitch and YouTube also need the events slot (section 10). |
| `events:read` | Reading stream events, totals, goals, polls, predictions, credits, recaps and clips (with their files), the points leaderboard, the overlay pages, and the active theme's stylesheet. |
| `actions:provide` | Offering actions and answering `plugin.action`. |
| `actions:invoke` | Calling any running plugin's actions. |
| `points:read` | Reading viewers' points balances (section 9). |
| `points:spend` | Spending from a viewer's points (section 9). |
| `points:award` | Awarding a viewer new points, within the streamer's caps (section 9). |
| `sources:provide`, `docks:provide` | Offering browser sources and booth docks in `plugin.hello`. |
| `scenes:switch` | Switching the program scene, and the stream type. |
| `scenes:edit` | Reading and editing the scene config, and setting camera controls. |
| `live:control` | Going live, ending the stream, the go-live preflight, snoozing the next Twitch ad break, starting, stopping and titling radio outputs, and the [End stream steps](end-stream.md). The plugin manager shows it in red. |
| `record:control` | Starting, stopping, pausing and resuming recording. |
| `markers:write` | Dropping a stream marker, and nothing else: a deck key. |
| `predictions:run` | Opening, locking, resolving and cancelling the bench's "Will it live?" prediction, and nothing else: the deck's prediction keys. Resolving pays out viewer points. |
| `stream-info:write` | Setting the title, category and tags. |
| `audio:write` | Volume, mute, sync offset, bus sends, ducking settings, mic filters, a bus's or the guest send's level and mute, and Program's master gain, loudness and limiter. |
| `audio:duck` | Turning a strip's ducking on and off, and nothing else: a deck key. |
| `audio:monitor` | The headphones: their device, level and mute, and which strips are in them. |
| `themes:write` | Checking, installing and switching themes. |
| `admin` | Everything, including what no other scope reaches. Never grantable to a plugin, or to any token but the API token. |

**`markers:write` and `predictions:run` are for tokens, not plugins.** A deck key or a script can
hold them; a manifest that asks for either is refused, because they aren't in its scope list
(`schemas/plugin/v1/scope.schema.json`).

**Never grantable, by anyone: a stream key, a destination URL, or a platform token.** No
method or route returns one, and none ever will. `admin` holds every scope and still can't
read them. They stay in the keyring.

### Methods

| Scope | WebSocket methods |
|---|---|
| none: a plugin token | `plugin.hello` |
| `state:read` | `status.get`, `stats.get`, `catalog.get`, `filters.list`, `program.get`, `live.get`, `stream-info.get`, `audio.get`, `audio.devices`, `audio.filters`, `profiles.get`, `profiles.layout.get`, `stream-type.get`, `themes.list`, `themes.get`, `themes.active`, `scene.still`, `markers.get`, `ads.get`, `radio.list`, `radio.get`, `radio.listeners` |
| `data:read` | `data.get`, `data.watch`, `bench.job`, `dj.get` |
| `data:write:own` | `data.set` (inside its prefix; `admin` writes any key) |
| `chat:publish` | `chat.publish` |
| `chat:read` | `chat.get` |
| `events:publish:<platform>` | `stream-events.publish`, `stream-events.remove` (for the platform in the params) |
| `events:read` | `stream-events.get`, `goals.get`, `polls.get`, `predictions.get`, `credits.get`, `credits.rested`, `points.leaderboard`, `recaps.list`, `recaps.get`, `clips.list`, `uploads.list` |
| `actions:provide` | `plugin.action.result` |
| `actions:invoke` | `plugins.invoke`, `plugins.actions` |
| `points:read` | `points.get`, `points.balances` |
| `points:spend` | `points.spend` |
| `points:award` | `points.award` |
| `scenes:switch` | `program.switch`, `stream-type.set` |
| `scenes:edit` | `edit.get`, `edit.config`, `edit.apply`, `edit.undo`, `edit.redo` |
| `live:control` | `live.set`, `live.preflight`, `live.youtube-retry`, `ads.snooze`, `radio.start`, `radio.stop`, `radio.metadata`, `end-stream.get`, `end-stream.start`, `end-stream.skip`, `end-stream.cancel`, `end-stream.raid`, `end-stream.raid-skip` |
| `record:control` | `record.pause`, `record.resume` |
| `markers:write` | `markers.add` |
| `predictions:run` | `predictions.open`, `predictions.close`, `predictions.resolve`, `predictions.cancel` |
| `stream-info:write` | `stream-info.set` |
| `audio:write` | `audio.set`, `audio.program.set`, `audio.guest.set`, `audio.bus.set` |
| `audio:duck` | `audio.duck` |
| `audio:monitor` | `audio.monitor.set`, `audio.monitor.mode` |
| `themes:write` | `themes.check`, `themes.install`, `themes.use` |
| `admin` | `stats.reset`, `profiles.switch`, `profiles.layout.set`, `accounts.sign-in`, `accounts.cancel`, `stream-events.ack`, `stream-events.test`, `stream-events.alerts`, `stream-events.replay`, `stream-events.actions`, `stream-events.actions.set`, `stream-events.actions.test`, `goals.set`, `goals.reset`, `goals.delete`, `polls.start`, `polls.end`, `points.ledger`, `points.rollback`, `points.export`, `points.import`, `points.links`, `points.link`, `points.unlink`, `recaps.edit`, `recaps.post`, `clips.cut`, `clips.decide`, `credits.roll`, `treats.menu.get`, `treats.menu.set`, `treats.queue.get`, `treats.queue.add`, `treats.queue.mark`, `treats.queue.swap`, `treats.queue.remove`, `treats.queue.threshold`, `treats.queue.food-run`, `import.obs.collections`, `import.obs.preview`, `import.obs.apply`, `program.shm`, `program.shm.release`, `tokens.list`, `tokens.revoke`, `plugins.list`, `plugins.enable`, `plugins.disable`, `plugins.restart`, `plugins.grant`, `plugins.rescan`, `plugins.log`, `providers.get`, `providers.set`, `uploads.retry`, `uploads.cancel`, `uploads.queue` |

`edit.get` is under `scenes:edit` and not `state:read` because the scene config is the whole
config file. A plugin that wants the scene list reads `catalog.get` or `status.get`.
`live.preflight` is under `live:control` because it's the first half of going live.

### HTTP routes

| Scope | Routes |
|---|---|
| open, no token | `GET /`, `GET /health`, `GET /ui/*`, `GET /overlays/assets/{file}`, `GET /themes/{id}/fonts/{file}`, `GET /themes/{id}/images/{file}` |
| any valid token | `GET /ws` (each method is then checked as above) |
| `state:read` | `GET /status`, `GET /stats`, `GET /filters`, `GET /program`, `GET /live`, `GET /stream-info`, `GET /audio`, `GET /audio/filters`, `GET /audio/devices`, `GET /profiles`, `GET /profiles/{profile}/layout`, `GET /stream-type`, `GET /themes`, `GET /themes/active`, `GET /themes/{file}`, `GET /stream-events/alerts`, `GET /preview`, `GET /scenes/{id}/still`, `GET /auto-switch`, `GET /auto-switch/kinds`, `GET /sources/{id}/controls`, `GET /markers`, `GET /ads`, `GET /radio`, `GET /radio/{id}`, `GET /radio/{id}/listeners` |
| `data:read` | `GET /data`, `GET /data/{key}`, `GET /bench/job`, `GET /dj` |
| `data:write:own` | `POST /data` (inside its prefix) |
| `chat:read` | `GET /chat` |
| `events:publish:<platform>` | `POST /stream-events` (for the event's platform) |
| `events:read` | `GET /stream-events`, `GET /stream-events/totals`, `GET /goals`, `GET /polls`, `GET /predictions`, `GET /points/leaderboard`, `GET /recaps`, `GET /recaps/{session}`, `GET /clips`, `GET /uploads`, `GET /clips/{stream}/{file}`, `GET /credits`, `GET /overlays`, `GET /overlays/{name}`, `GET /overlays/sounds/{kind}`, `GET /themes/active.css` |
| `actions:invoke` | `GET /actions`, `POST /plugins/{id}/actions/{action}` |
| `points:read` | `GET /points/balances`, `GET /points/balances/{platform}/{user_id}` |
| `points:spend` | `POST /points/spend` |
| `points:award` | `POST /points/award` |
| `scenes:switch` | `POST /program/scene`, `POST /stream-type` |
| `scenes:edit` | `GET /edit`, `POST /edit`, `GET /edit/config`, `POST /edit/undo`, `POST /edit/redo`, `POST /sources/{id}/controls` |
| `live:control` | `POST /live`, `GET /live/preflight`, `POST /live/youtube/retry`, `POST /ads/snooze`, `POST /radio/{id}/start`, `POST /radio/{id}/stop`, `POST /radio/{id}/metadata`, `GET /end-stream`, `POST /end-stream`, `POST /end-stream/skip`, `POST /end-stream/cancel`, `POST /end-stream/raid`, `POST /end-stream/raid/skip` |
| `record:control` | `POST /record`, `POST /record/pause`, `POST /record/resume` |
| `markers:write` | `POST /markers` |
| `predictions:run` | `POST /predictions`, `POST /predictions/close`, `POST /predictions/resolve`, `POST /predictions/cancel` |
| `stream-info:write` | `POST /stream-info` |
| `audio:write` | `POST /audio/{source}`, `POST /program/audio`, `POST /guest`, `POST /buses/{bus}` |
| `audio:duck` | `POST /audio/{source}/ducking` |
| `audio:monitor` | `POST /monitor`, `POST /audio/{source}/monitor` |
| `themes:write` | `POST /themes/check`, `POST /themes/install`, `POST /themes/active` |
| `admin` | `POST /stats/reset`, `POST /profiles/switch`, `PUT /profiles/{profile}/layout`, `POST /accounts/{platform}/sign-in`, `POST /accounts/{platform}/cancel`, `POST /stream-events/alerts`, `POST /stream-events/replay`, `GET /stream-events/actions`, `PUT /stream-events/actions`, `POST /stream-events/actions/test`, `POST /goals`, `POST /goals/{id}/reset`, `DELETE /goals/{id}`, `POST /polls`, `POST /polls/end`, `GET /points/ledger`, `POST /points/rollback`, `GET /points/export`, `POST /points/import`, `GET /points/links`, `POST /points/link`, `POST /points/unlink`, `POST /recaps/{session}`, `POST /recaps/{session}/post`, `POST /clips/cut`, `POST /clips/decide`, `POST /credits/roll`, `GET /treats/menu`, `POST /treats/menu`, `GET /treats/queue`, `POST /treats/queue`, `POST /treats/queue/mark`, `POST /treats/queue/swap`, `POST /treats/queue/threshold`, `POST /treats/queue/food-run`, `DELETE /treats/queue/{id}`, `GET /import/obs/collections`, `POST /import/obs/preview`, `POST /import/obs/apply`, `POST /program/shm`, `DELETE /program/shm`, `GET /overlay-token`, `POST /overlay-token/rotate`, `GET /tokens`, `POST /tokens`, `DELETE /tokens/{id}`, `GET /plugins`, `POST /plugins/rescan`, `POST /plugins/{id}/enable`, `POST /plugins/{id}/disable`, `POST /plugins/{id}/restart`, `POST /plugins/{id}/grant`, `GET /plugins/{id}/log`, `GET /providers`, `POST /providers`, `POST /auto-switch/calibrate`, `POST /auto-switch/forget`, `POST /uploads/{id}/retry`, `POST /uploads/{id}/cancel`, `POST /uploads/queue` |

obs-websocket is separate. It keeps its own password and stays on loopback by default.

### Events

A connection only hears the events its scopes cover. An event not listed here is `admin`.

| Scope | Events |
|---|---|
| `state:read` | `program.scene`, `live`, `record`, `preflight`, `stream-info`, `stream-type`, `profile.switched`, `profile.layout`, `themes.changed`, `status`, `stats`, `audio.strip`, `audio.alert`, `audio.monitor`, `audio.guest`, `audio.bus`, `audio.program`, `audio.meters`, `source.controls`, `marker`, `ads`, `radio` |
| `scenes:edit` | `scene.edited` |
| `live:control` | `end_stream` |
| `data:read` | `data.changed` (for keys it watches and may read), `bench.job`, `dj.track` |
| `chat:read` | `chat.message`, `chat.delete`, `chat.delete-user`, `chat.clear` |
| `chat:feed:youtube` | `chat.youtube.message`, `chat.youtube.delete`, `chat.youtube.delete-user`, `chat.youtube.feed` |
| `events:read` | every `stream.*` event (`stream.event`, `stream.ack`, `stream.removed`, `stream.linked`, `stream.totals`, `stream.alerts`, `stream.error`), `goals`, `goals.test`, `poll`, `prediction`, `credits`, `recap`, `clips`, `upload`, `themes.active` |
| the plugin itself | `plugin.action` (with `actions:provide`), `plugin.shutdown`, `plugin.providers` |
| `admin` | `hello`, `plugin.state`, `providers`, `tokens`, `scene.item`, `accounts`, `import.obs.applied`, `overlay-token.rotated`, and the rest |

A plugin connection doesn't get the `hello` snapshot the booth gets. After `plugin.hello` it
reads what it needs with the `*.get` calls. **Viewers' message text** (a stream event's
`message`) reaches a non-`admin` token only when it asks with `messages=1` on its
connection or request. Chat is the exception: `chat:read` and `chat:feed:youtube` are a
request for chat text.

### Tokens

- **The API token** the booth, tablet page and Stream Deck use today is the `admin` token.
  Nothing about them changed.
- **The overlay token** (#215) is a token with `events:read` and `data:read`.
- **A plugin token** is bound to one plugin id and holds that plugin's grant; its `<id>` is
  the one in `plugin.<id>.*`. A managed plugin gets a fresh one each start (section 1),
  revoked when it stops. An attached plugin's token is made in the plugin manager, shown
  once, and kept by the person in the plugin's own config. Changing the grant changes what
  the token can do, at once.
- **Other tokens** (a Stream Deck key with only `actions:invoke`, say) are made with
  `POST /tokens` `{id, scopes, replace?}`, which returns the secret once. They're listed
  with `GET /tokens` or `tokens.list` and revoked with `DELETE /tokens/{id}` or
  `tokens.revoke`. All are `admin`. Making one is HTTP only, so a secret never travels in
  a WebSocket frame. They're stored as SHA-256 hashes, can never be `admin`, and revoking
  one closes its sockets.

## 4. Connecting: `plugin.hello`

A plugin opens `<CASTWRIGHT_API>/ws` with its token and sends `plugin.hello` first.
Anything else before it gets 403. A managed plugin has 10 seconds from being started.
An attached plugin has 10 seconds from connecting.

```json
{
  "id": 1,
  "method": "plugin.hello",
  "params": {
    "id": "chatwright",
    "version": "2.0.0",
    "api": "1",
    "base_url": "http://127.0.0.1:3131",
    "provides": {
      "sources": ["overlay"],
      "docks": ["dock"],
      "actions": ["chat.send", "chat.clear", "chat.target.get", "chat.target.set"]
    }
  }
}
```

- `id` and `version` must match its manifest. The token must be the one made for that id.
- `api` is the major the plugin speaks on this connection: one of `CASTWRIGHT_PLUGIN_API`.
- `base_url` is where it serves HTTP: its sources, docks and health path. **Loopback only
  in v1**: `http://127.0.0.1:<port>`, `http://[::1]:<port>` or `http://localhost:<port>`.
  It's required when it provides a source or a dock, or has a health path.
- `provides` names entries from the manifest's `[provides]`, by id: what this run offers.
  A plugin that can't serve its overlay today leaves it out.

The engine answers:

```json result=plugin.hello
{
  "id": 1,
  "result": {
    "api": "1",
    "api_versions": ["1"],
    "engine": { "version": "0.2.0" },
    "granted": ["chat:publish", "chat:feed:youtube", "events:publish:youtube", "data:write:own",
                "actions:provide", "sources:provide", "docks:provide"],
    "providing": ["chat.twitch", "chat.youtube"]
  }
}
```

- `granted`: the scopes it holds. Use it to decide what to run. A plugin without
  `events:publish:youtube` shouldn't bother reading YouTube's paid messages.
- `providing`: the provider slots it's selected for right now (section 10).
  `plugin.providers` says when that changes.
- `api_versions`: every major this engine speaks.

The plugin is then `running`. A refused hello gets an error and the socket is closed. For a
managed plugin, that counts as a crash.

| Code | Why |
|---|---|
| 400 | Params don't fit the schema. |
| 403 | Not a plugin token, or the token was made for another id. |
| 409 | `version` isn't the manifest's (rescan). `provides` names something the manifest doesn't, or needs a scope that wasn't granted. The plugin is already connected. The plugin is in `needs-approval` or disabled. |
| 409 | `api` isn't supported. `error.data.api_versions` lists what is. |

```json
{
  "id": 1,
  "error": {
    "code": 409,
    "message": "plugin API 2 isn't supported here; this engine speaks 1",
    "data": { "api_versions": ["1"] }
  }
}
```

**One connection per plugin.** A second hello for a plugin that's already connected is
refused, and the first connection stays. A plugin may open other connections for reading
(`chat.get` from a worker, say) with the same token. They work, as long as the hello'd
connection is open.

## 5. Lifecycle

| State | Means |
|---|---|
| `found` | Its manifest is fine and it isn't enabled. A disabled plugin goes back here. |
| `invalid` | Its manifest is broken. `reason` says how. |
| `needs-approval` | Enabled, but its manifest now asks for more than was granted. It stays down until approved. |
| `enabled` | Enabled and granted. A managed plugin is about to start. An attached plugin is waiting for it to connect, or to reconnect after a disconnect (`reason: "disconnected"`). |
| `starting` | Managed: started, waiting for `plugin.hello`. |
| `running` | It said hello and is connected. |
| `degraded` | Running, but its health check failed once or twice. |
| `crashed` | Managed: the process exited, its socket closed, it missed 3 health checks in a row, or its hello was refused. It moves on to `backoff` at once. |
| `backoff` | Managed: waiting to start it again. |
| `failed` | Managed: 5 crashes in 5 minutes. It stays down until `plugins.restart`. |
| `stopped` | Stopped on purpose: the engine is exiting, or it's mid-restart. |

```text
found ──enable──▶ enabled ──spawn──▶ starting ──hello──▶ running ◀──▶ degraded
  ▲                  ▲                   │                  │
  └────disable───────┤                   ▼                  ▼
                     │                crashed ──▶ backoff ──┘ (start again)
needs-approval ◀─────┘ rescan             │
                                          └─ 5 in 5 min ─▶ failed
```

- **Health.** The socket has to stay open. If the manifest has `health`, the engine also
  GETs `<base_url><health>` every 10 seconds, with a 2-second timeout. One or two misses
  in a row is `degraded`, and three is a crash. An attached plugin is never restarted, so
  for one, three misses just closes its socket.
- **Restart.** The engine's supervisor backoff: 1 s, doubling to 8 s, reset after 30 s up.
  Five crashes in five minutes is `failed`. A plugin that keeps dying doesn't get to spin.
- **Stop.** The engine sends `plugin.shutdown`, waits `grace_ms` (2 seconds), then sends
  SIGTERM, waits 2 seconds more, then SIGKILL. On Windows, after the grace period the Job
  Object is closed. An attached plugin gets `plugin.shutdown` and then its socket is
  closed. When the engine exits, plugins stop after the API stops serving, like the
  engine's other units.

```json
{ "event": "plugin.shutdown", "data": { "reason": "engine-exit", "grace_ms": 2000 } }
```

`reason` is `engine-exit`, `disabled`, `restart`, `revoked` (its token or grant was
withdrawn) or `update` (its manifest changed).

**While a plugin is down, nothing on air notices.** Its browser sources fail the way any
browser source fails: the fallback slate, then a retry. Its docks say it's down. Its
actions answer 503. Its provider slots go quiet, with no fallback to another provider
(section 10). Program output keeps rolling.

## 6. Managing plugins: `plugins.*`

These are for the booth's plugin manager and other `admin` clients. Plugins can't call
them.

| Method | Params | Does |
|---|---|---|
| `plugins.list` | none | Every plugin the engine knows, with its state, grant and what it offers. |
| `plugins.enable` | `{id, scopes?}` | Enables it and grants `scopes`, intersected with its manifest. |
| `plugins.disable` | `{id}` | Stops it if it's running and marks it `found`. Keeps the grant. |
| `plugins.restart` | `{id}` | Stops it and starts it again. Also the way out of `failed`. |
| `plugins.grant` | `{id, scopes}` | Replaces the grant. A running plugin restarts with the new token. |
| `plugins.rescan` | none | Reads the plugins folder again and answers like `plugins.list`. |
| `plugins.log` | `{id, lines?}` | The last lines of its log (200 by default, at most 2000). Tokens are redacted. |
| `providers.get`, `providers.set` | see section 10 | Who provides what. |

The HTTP mirror is under `/plugins` and `/providers` (section 3).

```json
{ "id": 7, "method": "plugins.enable", "params": { "id": "chatwright", "scopes": ["chat:publish", "chat:feed:youtube"] } }
```

`plugins.list` gives the menus what they need: each running plugin's sources and docks with
their `plugin://` URLs, and its actions with their params schemas. An entry whose manifest
has keys this engine doesn't know also carries `warnings`, one line per key.

```json result=plugins.list
{
  "id": 8,
  "result": {
    "plugins": [
      {
        "id": "chatwright",
        "name": "Chatwright",
        "version": "2.0.0",
        "licence": "MIT",
        "mode": "managed",
        "state": "running",
        "since": "2026-12-07T19:58:12Z",
        "permissions": ["chat:publish", "chat:feed:youtube", "events:publish:twitch",
                        "events:publish:youtube", "data:write:own", "actions:provide",
                        "sources:provide", "docks:provide"],
        "granted": ["chat:publish", "chat:feed:youtube", "events:publish:youtube", "data:write:own",
                    "actions:provide", "sources:provide", "docks:provide"],
        "base_url": "http://127.0.0.1:3131",
        "providing": ["chat.twitch", "chat.youtube"],
        "provides": {
          "sources": [{ "id": "overlay", "name": "Chat overlay", "path": "/overlay",
                        "size": [450, 700], "url": "plugin://chatwright/overlay" }],
          "docks": [{ "id": "dock", "name": "Chat", "path": "/dock", "url": "plugin://chatwright/dock" }],
          "actions": [
            { "id": "chat.clear", "name": "Clear chat" },
            { "id": "chat.send", "name": "Send to chat",
              "params": { "type": "object", "required": ["text"],
                          "properties": { "text": { "type": "string", "maxLength": 500 } } } }
          ]
        }
      },
      {
        "id": "echo",
        "state": "invalid",
        "reason": "castwright-plugin.toml: `api` must be \"1\"",
        "since": "2026-12-07T19:58:10Z"
      }
    ]
  }
}
```

Every state change goes to `admin` connections as `plugin.state`:

```json
{
  "event": "plugin.state",
  "data": { "id": "chatwright", "state": "backoff", "reason": "exited with status 2", "since": "2026-12-07T20:14:03Z" }
}
```

A `reason` is for a person to read. It never holds a token, a path under the runtime dir,
or chat text.

## 7. Actions

An action is something a plugin can do when asked: Chatwright's **Send to chat**,
**Clear chat** and **Reply target**. The manifest declares it, `plugin.hello` offers it,
and the booth, the tablet page and the Stream Deck call it. The plugin needs no inbound
port for this. Calls arrive down its own WebSocket.

A client with `actions:invoke` calls:

```json
{
  "id": 21,
  "method": "plugins.invoke",
  "params": { "plugin": "chatwright", "action": "chat.send", "params": { "text": "BRB, swapping the board" } }
}
```

The engine checks `params` against the action's schema. If it fits, the engine sends the
plugin:

```json
{
  "event": "plugin.action",
  "data": {
    "call_id": "c-8f2e",
    "action": "chat.send",
    "params": { "text": "BRB, swapping the board" },
    "timeout_ms": 5000
  }
}
```

The plugin does it and answers with its result. The result can be any JSON it likes, and
the caller gets it as it was sent:

```json
{ "id": 9, "method": "plugin.action.result", "params": { "call_id": "c-8f2e", "result": { "sent": 2 } } }
```

```json result=plugins.invoke
{ "id": 21, "result": { "result": { "sent": 2 } } }
```

Or it fails, and the caller gets the plugin's code and message:

```json
{
  "id": 9,
  "method": "plugin.action.result",
  "params": { "call_id": "c-8f2e", "error": { "code": 502, "message": "YouTube refused the message" } }
}
```

What `plugins.invoke` can answer:

| Code | Why |
|---|---|
| 200 | The plugin's result. |
| 400 | `params` don't fit the action's schema. The plugin never sees them. |
| 404 | No such plugin, or it doesn't offer that action right now. |
| 503 | The plugin isn't running. |
| 504 | No answer in 5 seconds, or the plugin disconnected mid-call. A late answer is dropped. |
| 4xx/5xx | The plugin's own error, passed through. |

Over HTTP it's `POST /plugins/{id}/actions/{action}`, with the params as the body.

### Calls from event rules

A stream event can call an action too (#683, engine 0.1.99 or later). The person writes rules in the engine config,
`[[alerts.actions]]` (see [`alerts.md`](alerts.md)): a sub fires an emote effect, a raid a
rain of the raider's emotes. The plugin hears the same `plugin.action`, checked against the
same schema, plus one field, `trigger`, that says which rule fired and for what event:

```json
{
  "event": "plugin.action",
  "data": {
    "call_id": "c-8f31",
    "action": "emotes.rain",
    "params": { "channel": "41245072", "count": 12 },
    "timeout_ms": 5000,
    "trigger": { "rule": "raid-rain", "kind": "raid", "platform": "twitch", "event_id": 1192, "test": false }
  }
}
```

`trigger` is additive, so a plugin that doesn't care ignores it, and one that does can tell
a rule's call from a person's. `test: true` is a test event, or the booth's test button:
play the effect, count nothing. `event_id` is left out when a rule test made the event up.
The plugin answers with `plugin.action.result` as usual. The engine doesn't hold the event
for it: an error, a timeout or a plugin that's down is a line in the engine's log.

**Finding actions without `admin`.** `plugins.list` is the plugin manager's and says too
much for a Stream Deck key. `plugins.actions` (`GET /actions`), with `actions:invoke`, lists
only running plugins and their actions, which is what a key's property inspector needs:

```json result=plugins.actions
{
  "id": 22,
  "result": {
    "plugins": [
      {
        "id": "chatwright",
        "name": "Chatwright",
        "actions": [
          { "id": "chat.clear", "name": "Clear chat" },
          { "id": "chat.send", "name": "Send to chat",
            "params": { "type": "object", "required": ["text"],
                        "properties": { "text": { "type": "string", "maxLength": 500 } } } }
        ]
      }
    ]
  }
}
```

## 8. The chat stream

**The engine relays chat. It doesn't publish it.** No IRC, no InnerTube in the engine. A
provider (chatwright, by default) reads chat and publishes it. The engine keeps one stream
that every client can read: the booth's chat panel, the tablet page, later overlays.
Replying is the provider's own action (`chat.send`), so the engine never holds a sign-in
that can write to chat. The one thing the engine hands over is YouTube chat it already
receives for Super Chats and removals: [the YouTube chat feed](#the-youtube-chat-feed), for
a provider to use.

### `ChatMessage`

```json schema=chat-message.schema.json
{
  "id": "b6f1c0de-5a5e-4f00-9d3b-2f1a7c9e8d11",
  "at": "2026-12-07T20:15:42.120Z",
  "platform": "twitch",
  "channel": "iammrcupp",
  "user": {
    "id": "41245072",
    "login": "solder_fumes",
    "display": "Solder_Fumes",
    "color": "#1E90FF",
    "roles": ["subscriber", "vip"]
  },
  "parts": [
    { "type": "text", "text": "that cap is cooked " },
    { "type": "emote", "url": "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/1.0", "alt": "Kappa" }
  ],
  "kind": "chat",
  "provider": "chatwright"
}
```

| Field | Meaning |
|---|---|
| `id` | The platform's message id. With `platform`, it's what `chat.delete` names. |
| `at` | When it was sent, RFC 3339, as the platform says. |
| `platform` | `twitch` or `youtube`. |
| `channel` | Whose chat: the login on Twitch, the channel id on YouTube. |
| `user` | `id` and `display` always. `login`, `color` (`#rrggbb`) and `roles` when the platform has them. Known roles: `broadcaster`, `moderator`, `vip`, `subscriber`, `member`, `verified`. |
| `parts` | The message in order: `{type: "text", text}` and `{type: "emote", url, alt}`. Emote URLs are https. |
| `kind` | `chat`, `system` (from the platform: a raid notice, a mode change) or `highlight` (highlighted, pinned or paid). |
| `provider` | The plugin that published it. Set by the engine. |

A Super Chat or a cheer is a stream event (section 9). The provider may also publish its
chat line as a `highlight`, which is what the chat panel shows.

### Events

`chat.message` (a `ChatMessage`), and three removals:

```json
{ "event": "chat.delete", "data": { "platform": "twitch", "id": "b6f1c0de-5a5e-4f00-9d3b-2f1a7c9e8d11" } }
```

```json
{ "event": "chat.delete-user", "data": { "platform": "youtube", "user": { "id": "UCq3V1Xf0dZ1oD4mJ8m8m8mQ" } } }
```

```json
{ "event": "chat.clear", "data": {} }
```

`chat.delete` is one message, `chat.delete-user` is everything from one user (a ban or a
timeout), and `chat.clear` is one platform's chat, or every platform's when `platform` is
left out. Clients drop what they're told to drop, everywhere they show it.

### Publishing

A chat provider publishes exactly the frame clients will hear, as `chat.publish`'s params:

```json
{
  "id": 30,
  "method": "chat.publish",
  "params": {
    "event": "chat.message",
    "data": {
      "id": "LCC.CjkKGkNKX2E",
      "at": "2026-12-07T20:16:03Z",
      "platform": "youtube",
      "channel": "UCq3V1Xf0dZ1oD4mJ8m8m8mQ",
      "user": { "id": "UCx9b0zW2c4n6m8p0r2t4v6x", "display": "Flux Pen" },
      "parts": [{ "type": "text", "text": "is that the 2019 board again?" }],
      "kind": "chat"
    }
  }
}
```

```json result=chat.publish
{ "id": 30, "result": { "accepted": true } }
```

- Only from the selected chat provider for that platform (section 10). Anyone else gets
  `{accepted: false, reason: "not-provider"}`. That isn't an error. The message is
  dropped and counted in `plugin.<id>.dropped`.
- `chat.clear` without a platform clears only the platforms the caller provides.
- **Limits:** 2048 bytes of text per message across its parts, 200 parts, 50 messages a
  second per provider. Over a limit is `accepted: false` (`too-long`, `rate-limit`).
- The engine sets `provider`, and replaces whatever was sent. The caller is the plugin its
  token was made for. The API token isn't a plugin, so it's never a chat provider.

### Reading

```json
{ "id": 31, "method": "chat.get", "params": { "limit": 50 } }
```

The last messages, oldest first, at most 200. Over HTTP it's `GET /chat?limit=50`. Then
listen for `chat.*`.

**The ring is in memory only.** The engine keeps the last 200 messages. It never writes
chat to disk or to a log, and a restart forgets it.

**On air:** chat text isn't a data key, and no native on-air source shows it. A future
chat overlay page would be an explicit opt-in, the same rule as stream events' message
text. A provider's own overlay (Chatwright's `plugin://chatwright/overlay`) is the
provider's business: it's a browser source the person chose to put in a scene.

### The YouTube chat feed

While it's live, the engine holds YouTube's `liveChatMessages.streamList` open for Super
Chats, memberships, removals and polls (#219), and YouTube pushes every chat message down it.
A plugin granted `chat:feed:youtube` hears those messages as they arrive, so a chat provider
can show YouTube chat without polling for it (#529). The feed costs nothing on top of the
stream, which is open anyway.

**It isn't the chat stream.** Nothing here reaches `chat.message` by itself. A provider that
uses the feed publishes what it shows with `chat.publish`, as it does for chat it reads
itself. There's no `.get` for it, and no history past what YouTube sends on the first open.

```json
{
  "event": "chat.youtube.message",
  "data": {
    "id": "LCC.CjkKGkNKX2E",
    "at": "2026-12-07T20:16:03.512Z",
    "platform": "youtube",
    "video": "dQw4w9WgXcQ",
    "user": {
      "id": "UCx9b0zW2c4n6m8p0r2t4v6x",
      "display": "Flux Pen",
      "roles": ["member"],
      "avatar": "https://yt4.ggpht.com/a/flux-pen.jpg"
    },
    "parts": [{ "type": "text", "text": "is that the 2019 board again? :_benchwave:" }],
    "kind": "chat",
    "type": "textMessageEvent"
  }
}
```

- The `ChatMessage` fields, minus `channel` and `provider`, plus `video` (the broadcast it's
  from), `type` (YouTube's own: `textMessageEvent`, `superChatEvent`, `superStickerEvent`,
  `newSponsorEvent`, `memberMilestoneChatEvent`, `membershipGiftingEvent`,
  `giftMembershipReceivedEvent`; an open list) and `user.avatar` when there's one.
- Roles: `broadcaster`, `moderator`, `member`, `verified`.
- `parts` is text only, as the Data API gives it: a custom emoji is its `:shortcode:`. A
  sticker or a new member has no text, so `parts` can be empty.
- A paid or membership item is `kind: "highlight"`, with `amount` (`"$5.00"`) and `tier`
  for Super Chats and Stickers, and `system`, YouTube's own line for it.
- Removals come as `chat.youtube.delete` (a deleted message) and `chat.youtube.delete-user`
  (a ban or a timeout), shaped like `chat.delete` and `chat.delete-user`:

```json
{ "event": "chat.youtube.delete-user", "data": { "platform": "youtube", "user": { "id": "UCq3V1Xf0dZ1oD4mJ8m8m8mQ" } } }
```

**When the feed is healthy.** Each message is handed on as YouTube pushes it. YouTube
closes each open after about 10 s, and the engine reopens as soon as it does, while the
day's quota affords it (#539): the quota ledger spreads what's left of the day over a 6-hour
stream (or [`planned_hours`](youtube-sign-in.md#making-it-last)), so on a fresh day that's an open about every 12 s, stretched toward 60 s as the
quota runs down. Chat sent while no open is held arrives with the next one. Each open costs
5 units, so a fresh day runs about 1,500 units an hour live. The engine's
`CASTWRIGHT_YOUTUBE_EVENTS_MIN_GAP_S` sets a floor between opens to spend less, at the cost of
latency. After each open the engine says so:

```json
{ "event": "chat.youtube.feed", "data": { "state": "reading", "video": "dQw4w9WgXcQ", "channel": { "id": "UCx9b0zW2c4n6m8p0r2t4v6x", "title": "The Bench" }, "expect_s": 80 } }
```

`state` is `reading`, `paused` (the quota), `error` (it's retrying), `ended` (the chat is
over) or `stopped` (off air). The next `chat.youtube.feed` comes within `expect_s` seconds,
or the feed is gone. `ended` and `stopped` have `expect_s: 0`. There's no feed while the
engine is off air or has no YouTube sign-in, so a provider keeps its own reader for then.

- **Right after go-live, "the chat is over" means "not up yet"** (#624). For the first 2
  minutes after the reader starts, YouTube can answer `liveChatNotFound`, `liveChatEnded`
  or `liveChatDisabled` before the broadcast's chat exists. The feed says `error` and retries
  on its usual backoff until the chat reads. After those 2 minutes, the same answer is
  `ended`, for good.
- **`stopped` is the last word on a broadcast.** A feed that ended says `stopped` once more
  when the engine goes off air, so a provider following `video` knows the engine has let go
  of it — follow it while live, whatever the feed's health, and drop it on `stopped`.

**`video` and `channel` are what the engine is live on** (#555). The engine goes live on the
channel that owns its stream key, and refuses YouTube when its sign-in is another channel's,
so this is the stream viewers are watching. The broadcast can be Unlisted, so a provider
should follow it by `video` rather than look for it on a channel page. `channel` is left out by
engines older than this change.

## 9. Stream events from a plugin

Follows, subs, gifts, cheers, Super Chats, raids and donations share one model:
**`StreamEvent`**, from Phase 2d (#214). Its normative definition is the Rust type in
[`crates/castwright-core/src/stream_events.rs`](../crates/castwright-core/src/stream_events.rs).
[`stream-event.schema.json`](../schemas/plugin/v1/stream-event.schema.json) mirrors it, so
a plugin can generate types without reading AGPL code. CI serializes real `StreamEvent`s
and checks them against it, so the two can't drift apart unnoticed.

A plugin with `events:publish:<platform>` publishes one:

```json
{
  "id": 40,
  "method": "stream-events.publish",
  "params": {
    "platform_id": "LCC.CjkKGkNKX2Fsb2xh",
    "at": "2026-12-07T20:21:09Z",
    "platform": "youtube",
    "kind": "super_chat",
    "user": { "id": "UCx9b0zW2c4n6m8p0r2t4v6x", "display": "Flux Pen" },
    "amount": { "micros": 5000000, "currency": "USD" },
    "usd_cents": 500,
    "message": "for the flux budget"
  }
}
```

```json result=stream-events.publish
{ "id": 40, "result": { "accepted": true, "id": 1187 } }
```

- **Twitch and YouTube events need both the scope and the slot.** The publisher must be the
  selected events provider for that platform (section 10). Otherwise it gets
  `accepted: false, reason: "not-provider"`. `external` events (a donation relay, a script)
  need only `events:publish:external`.
- The engine checks the event the same way it checks `POST /stream-events`: sizes, an
  RFC 3339 `at`, an amount that fits the kind. A bad one is a 400.
- A redelivery, with the same `(platform, platform_id)`, is `accepted: false, reason: "duplicate"`.
- The engine sets `id`, `gift_of`, `ack`, `hidden` and `message_removed`, and replaces
  whatever was sent.
- `POST /stream-events` takes the same body. With a plugin token it follows the same rules.
  With the `admin` token it keeps today's behaviour: the platform is always `external`.

A moderator's removal, a ban or a deleted message, goes in as `stream-events.remove`, from
the same provider, with the same shape as the engine's own `Removal`:

```json
{
  "id": 41,
  "method": "stream-events.remove",
  "params": { "platform": "youtube", "user": { "id": "UCx9b0zW2c4n6m8p0r2t4v6x" }, "event_id": "LCC.CjkKGkNKX2Fsb2xh" }
}
```

The rules are #259's and #256's. Leave out `message_id` and `event_id` to hide all of that
user's events this stream. Give `message_id` to drop one message's text. Give `event_id` to
hide one event. Clients hear `stream.removed` as they do today.

`stream.event` reaches `events:read` connections with the engine's fields filled in:

```json
{
  "event": "stream.event",
  "data": {
    "id": 1187,
    "platform_id": "LCC.CjkKGkNKX2Fsb2xh",
    "at": "2026-12-07T20:21:09Z",
    "platform": "youtube",
    "kind": "super_chat",
    "user": { "id": "UCx9b0zW2c4n6m8p0r2t4v6x", "display": "Flux Pen" },
    "amount": { "micros": 5000000, "currency": "USD" },
    "usd_cents": 500,
    "message": "for the flux budget"
  }
}
```

### Viewer points

Viewers earn points on both platforms (#684): for each minute live while they're chatting,
and as bonuses for follows, subs, cheers, Super Chats and raids, all set in the engine's
`[points]` config. A **wallet** is one viewer on one platform, named by the platform's own
user id, so a Twitch account and a YouTube account are two wallets — until the viewer links
them (`!link` in chat). A linked pair shares one wallet: `points.get`, `points.spend` and `points.award`
take either account's ids and land on the same balance, and the row says who it's linked to
in `linked`. Every change is a ledger entry the streamer can audit and roll back.

A plugin with `points:read` reads a balance:

```json
{ "id": 50, "method": "points.get", "params": { "platform": "twitch", "user_id": "41245072" } }
```

```json result=points.get
{ "id": 50, "result": { "platform": "twitch", "user_id": "41245072", "name": "Solder_Fumes", "login": "solder_fumes", "balance": 1240 } }
```

With `points:spend` it spends:

```json
{
  "id": 51,
  "method": "points.spend",
  "params": { "platform": "twitch", "user_id": "41245072", "amount": 300, "note": "party hat", "ref": "order-8812" }
}
```

```json result=points.spend
{
  "id": 51,
  "result": {
    "balance": 940,
    "entry": {
      "id": 5521, "at_ms": 1797796800000,
      "wallet": { "platform": "twitch", "user_id": "41245072" },
      "delta": -300, "balance": 940, "reason": "spend", "by": "plugin:spritewright",
      "key": "spend:plugin:spritewright:order-8812", "note": "party hat"
    }
  }
}
```

- **A spend is atomic.** Short of points, it's refused with 409 and `data: {"balance": n}`,
  and nothing changes.
- **`ref` makes a retry safe.** A second spend with the same `ref` from the same plugin is
  the first one again, `duplicate: true`, charged once. Use one per purchase.
- A spend is a ledger entry with `reason: "spend"`, `by: "plugin:<id>"` and the `note`.
  Over HTTP it's `POST /points/spend` with the params as the body.

With `points:award` it awards new points: a mini-game's prize, a quest's reward. `reason` is
required and goes in the ledger:

```json
{
  "id": 53,
  "method": "points.award",
  "params": { "platform": "youtube", "user_id": "UCx9b0zW2c4n6m8p0r2t4v6x", "amount": 250, "reason": "won the slime race", "ref": "race-112" }
}
```

```json result=points.award
{
  "id": 53,
  "result": {
    "balance": 5450,
    "entry": {
      "id": 5530, "at_ms": 1797797100000,
      "wallet": { "platform": "youtube", "user_id": "UCx9b0zW2c4n6m8p0r2t4v6x" },
      "delta": 250, "balance": 5450, "reason": "award", "by": "plugin:spritewright",
      "key": "award:plugin:spritewright:race-112", "note": "won the slime race"
    }
  }
}
```

- **Awards are capped** by the streamer's `[points]` config: `award_max` per call (default
  1000, more is a 400) and `award_per_hour` per plugin over any rolling hour (default 10000).
  Over the hourly cap it's a 429 with `data: {"used", "cap", "left", "retry_in_ms"}`, and
  nothing changes. While points are off, or either cap is `0`, it's a 409.
- **`ref` makes a retry safe**, the same as a spend's: paid once, `duplicate: true` after.
- A viewer with no wallet gets one, and a linked account's award lands in the shared wallet.
  The streamer can roll any award back. Over HTTP it's `POST /points/award`.

`points.leaderboard` {platform?, limit?} (`events:read`, `GET /points/leaderboard`) lists the
wallets with points, most first, ten by default, for an overlay. A linked pair is one row,
and `name` is what the streamer calls their points:

```json
{ "id": 52, "method": "points.leaderboard", "params": { "limit": 3 } }
```

```json result=points.leaderboard
{ "id": 52, "result": { "name": "points", "leaderboard": [
  { "platform": "youtube", "user_id": "UCx9b0zW2c4n6m8p0r2t4v6x", "name": "Flux Pen", "balance": 5200 },
  { "platform": "twitch", "user_id": "41245072", "name": "Solder_Fumes", "login": "solder_fumes", "balance": 940,
    "linked": { "platform": "youtube", "user_id": "UCa1b2c3d4e5f6g7h8i9j0k1", "name": "Solder Fumes" } }
] } }
```

The ledger, rollbacks, export and import, and linking or unlinking by hand, are `admin` (the
booth's): see
[`crates/castwright-api/src/points.rs`](../crates/castwright-api/src/points.rs).

## 10. Providers

The engine reads Twitch EventSub (#217) and YouTube's official API (#219). chatwright sees
many of the same things: Twitch's `USERNOTICE` subs, raids, gifts and cheers, and YouTube's
Super Chats and members through InnerTube. Two producers of one sub make a doubled
leaderboard, and IRC and EventSub don't share ids, so de-duplicating by id can't fix that.
**So each kind of thing has one provider per platform.**

| Slot | Values | Default |
|---|---|---|
| `chat.twitch`, `chat.youtube` | a plugin id or `off` (the engine never reads chat) | `chatwright` |
| `events.twitch` | `engine`, a plugin id, or `off` | `engine` (EventSub) |
| `events.youtube` | `engine`, a plugin id, or `off` | `engine` (official API) |
| `viewers.twitch`, `viewers.youtube` | `engine`, a plugin id, or `off` | `engine` |
| `subs.twitch`, `subs.youtube` | `engine`, a plugin id, or `off` | `engine` |

YouTube through chatwright's InnerTube is the **opt-in fallback** for when the API quota is
tight: set `events.youtube` and `viewers.youtube` to `chatwright`. InnerTube is unofficial.
That's the trade.

They live in the engine config:

```toml schema=none
[providers]
chat.twitch = "chatwright"
chat.youtube = "chatwright"
events.twitch = "engine"
events.youtube = "engine"
viewers.youtube = "engine"
```

- **Anything from a producer that isn't the slot's provider is dropped and counted**
  (`plugin.<id>.dropped`). For chat and events, that's `accepted: false, reason: "not-provider"`.
- **Count keys follow the slot.** The `viewers.<platform>` and `subs.<platform>` data keys
  take writes only from that slot's provider. A plugin holding the slot writes them with
  `data.set` under `data:write:own`.
- **No automatic fallback.** When the provider is down, its slots go quiet and
  `plugin.state` says why. Switching providers mid-stream is how totals get counted twice,
  so it's a person's decision (`providers.set`), never the engine's.
- A plugin hears its own slots in `plugin.hello`'s `providing`, and again whenever they
  change:

```json
{ "event": "plugin.providers", "data": { "providing": ["chat.twitch", "chat.youtube", "events.youtube"] } }
```

`providers.get` returns every slot, and `providers.set` takes just the slots it changes and
answers with all of them. Both are `admin`, and `admin` connections hear `providers` after a
change.

```json
{ "id": 50, "method": "providers.set", "params": { "events.youtube": "chatwright", "viewers.youtube": "chatwright" } }
```

```json result=providers.set
{
  "id": 50,
  "result": {
    "chat.twitch": "chatwright",
    "chat.youtube": "chatwright",
    "events.twitch": "engine",
    "events.youtube": "chatwright",
    "viewers.twitch": "engine",
    "viewers.youtube": "chatwright",
    "subs.twitch": "engine",
    "subs.youtube": "engine"
  }
}
```

`providers.set` refuses `engine` for a chat slot, and a plugin id the engine doesn't know,
with a 400. A slot set to a plugin that's disabled is allowed. It's just quiet.

`providers.set` keeps its changes in `providers.json`, beside the engine's `tokens.json`,
and the engine reads that file over `[providers]` at start. So the config holds the
defaults and the file holds what someone chose since.

### `duplexchat` is an alias, for one release

duplexchat renamed itself Chatwright in its 2.0.0 — new id, new binary, `plugin.chatwright.*`
keys. **For one release the engine takes `duplexchat` wherever it looks a plugin id up**, so
an upgrade in place keeps working. Needs engine 0.1.110 or later. To upgrade, unpack Chatwright
2.0 over the old `plugins/duplexchat/` folder and rescan — the same steps as Chatwright's own
[upgrade notes](https://github.com/castwright/chatwright/blob/main/docs/CASTWRIGHT.md).

- A slot saved as `duplexchat` (`[providers]`, `providers.json`, `providers.set`) is
  Chatwright's. Either id counts as the provider, so duplexchat 1.x still works until it's
  upgraded.
- `[plugins.duplexchat]` and its `plugins.json` entry are Chatwright's grant: no new
  approval, as long as the manifest asks for nothing more. A token made for `duplexchat`
  serves Chatwright, and may write `plugin.chatwright.*` as well as its own keys.
- Chatwright may stay in `plugins/duplexchat/`. That's the one folder allowed to hold a
  different id; nothing on disk moves.
- `plugin://duplexchat/…` URLs and event rules naming `duplexchat` reach Chatwright.
- The first scan that finds Chatwright copies `plugin.duplexchat.*` data keys to
  `plugin.chatwright.*` where those have no value yet. It copies; the old keys stay.

Whatever the engine saves next — slots, grants, scenes — carries `chatwright`, so the alias
can go in the release after.

## 11. `plugin://` URLs

A scene that stores `http://127.0.0.1:3131/overlay` breaks when Chatwright ends up on 3132.
So scenes and docks store the plugin, not its port:

```text
plugin://<id>/<path>?<query>
plugin://chatwright/overlay?size=22
```

- The engine resolves it against the plugin's `base_url` from `plugin.hello` when the
  browser source loads. The path and query pass through as written, so
  `plugin://chatwright/overlay?size=22` becomes `http://127.0.0.1:3131/overlay?size=22`.
- When the plugin comes back on a different `base_url`, every source using it reloads.
  The source checks on every health poll; a changed address fails it once, and the restart
  opens the new one about a second later.
- While the plugin is down, or isn't known, the source fails like any browser source: the
  fallback slate, then a retry. The reason names the plugin and its state ("plugin
  `chatwright` isn't running (backoff)", "no plugin `echo` is installed"). Program output
  keeps rolling, and other browser sources on the same helper are untouched.
- **The engine never adds its own token to a plugin URL.** A plugin's pages authenticate
  however the plugin likes.
- The booth resolves dock URLs the same way, from `plugins.list`, whose sources and docks
  carry their `url`. `catalog.get` offers running plugins' sources in the add-source menu as
  `plugin_sources`, the ones each plugin's hello offers (the key is absent when there are
  none):

  ```text
  "plugin_sources": [{ "plugin": "chatwright", "id": "overlay", "name": "Chat overlay",
                       "size": [450, 700], "url": "plugin://chatwright/overlay" }]
  ```

- The OBS importer maps `http://127.0.0.1:3131/...` (and `localhost:3131`) to
  `plugin://chatwright/...` when Chatwright (or duplexchat 1.x) is installed, and a running plugin's current
  `base_url` to its `plugin://` URL. It's off unless asked: `castwright-engine import-obs
  --plugin-urls`, or `plugin_urls: true` on `import.obs.preview` / `import.obs.apply`. Each
  mapped source gets a note naming the source and the plugin, never the URL.

## 12. Stream info

**The engine owns the title, category and tags** (#88). Two forms writing the same title is
how titles get clobbered. A plugin that wants to read them asks `stream-info.get` with
`state:read`. `stream-info:write` exists, but Chatwright's manifest doesn't ask for it, and
Chatwright's `/info` panel isn't offered as a dock under Castwright. It keeps working
for OBS.

**Off air, a plugin's call never reaches YouTube**, with or without `ask_youtube`. Every YouTube read spends the user's daily
API quota, so while nothing's live, `stream-info.get` answers a plugin with what's kept for the
next go-live: `"youtube": {"broadcast": null, "pending": true, "title": …}`, with an empty title
if nothing's been set. A YouTube change through `stream-info.set` is kept the same way and
applied when the user goes live. Twitch's part is read as usual. On air, both ask YouTube. The
same goes for any scoped token.

## 13. Versioning

- **The plugin API has its own version**, apart from the engine's and the plugin's. It's a
  major number, `"1"`. The manifest's `api` and `plugin.hello`'s `api` name it.
- **Inside a major, changes are additive only.** A v1 change can add methods, events,
  optional params, result and event fields, scopes, provider slots and platforms, and
  values in lists documented as open (roles, `reason`s, slots). It can't remove or rename
  any of them, change a type, or make an optional param required.
- **So clients and plugins ignore what they don't know**: unknown fields, unknown events,
  unknown values in open lists, unknown scope names in `granted`. A plugin that validates
  the engine's output against these schemas should treat extra fields as fine, which they
  are. The result and event schemas leave `additionalProperties` open for that reason.
- **The engine speaks the current major and the one before it.** `plugin.hello`'s answer
  and `CASTWRIGHT_PLUGIN_API` list them. When v2 ships, v1 keeps working for at least one
  engine release cycle. A plugin asking for a major the engine doesn't speak is refused with
  409, plus `api_versions`.
- **A new major gets a new folder**, `schemas/plugin/v2/`, beside v1. Files under `v1/`
  only ever change in additive ways.
- **A plugin's own version is its business.** Chatwright's semver covers Chatwright. A
  plugin API change never forces a plugin release unless it's a new major, and a plugin
  adds a new major in its own minor release.
- **Conformance.** `castwright-plugin-fake` (#240) is a fake engine that runs a scripted
  suite against a plugin, with no GPU, GStreamer or real engine, and exits non-zero on a
  failure. A plugin's CI can run it. It's MIT OR Apache-2.0, like this spec.

## 14. Schemas and the CI check

Everything is in [`schemas/plugin/v1/`](../schemas/plugin/v1/), in JSON Schema 2020-12.
[`index.json`](../schemas/plugin/v1/index.json) maps every method to its params and result
schemas and every event to its data schema, for code generators.

| File | Checks |
|---|---|
| `manifest.schema.json` | `castwright-plugin.toml`, as JSON |
| `scope.schema.json` | One grantable scope |
| `plugin-hello.schema.json` / `plugin-hello-result.schema.json` | `plugin.hello` and its answer |
| `plugin-state.schema.json` | `plugin.state` |
| `plugin-shutdown.schema.json`, `plugin-providers.schema.json` | `plugin.shutdown`, `plugin.providers` |
| `plugin-action.schema.json` | `plugin.action`, and `plugin.action.result` under `$defs/result` |
| `plugins-invoke.schema.json` | `plugins.invoke` and its result, and `plugins.actions`'s result |
| `plugins-admin.schema.json` | the other `plugins.*`, and `providers.*` |
| `chat-message.schema.json` | `ChatMessage` |
| `chat-event.schema.json` | `chat.*` events, and `chat.publish`'s params |
| `chat-get.schema.json` | `chat.get` and its result |
| `youtube-chat-feed.schema.json` | `chat.youtube.*` events |
| `stream-event.schema.json` | `StreamEvent` (#214), and `Removal` under `$defs/removal` |
| `points.schema.json` | `points.get`, `points.spend`, `points.award`, `points.leaderboard` and their results |
| `publish-result.schema.json` | What `chat.publish`, `stream-events.publish` and `stream-events.remove` answer |
| `error.schema.json` | The `error` of an error frame |

**Every example in this document is checked in CI**
(`crates/castwright-core/tests/plugin_api_spec.rs`):

- A ` ```json ` block that is a call frame is checked against its method's params schema.
  An event frame is checked against its event's data schema. An error frame is checked
  against `error.schema.json`.
- A result frame is tagged ` ```json result=<method> ` and checked against that method's
  result schema.
- Anything else names its schema: ` ```json schema=<file> ` or ` ```toml schema=<file> `.
  TOML is converted to JSON first. `schema=none` marks a block that isn't the API's (the
  engine's own config, above).
- An untagged JSON block that isn't a frame fails the test, and so does a method or event
  missing from `index.json`. So does a method or event in `index.json` that this document
  never mentions.

The same test checks that the Rust `StreamEvent` and `Removal` serialize into JSON that
`stream-event.schema.json` accepts.

## 15. Not in v1

Deliberately left out, so nothing here pretends to cover them:

- **In-process plugins** (WGSL filters, WASM). They'll be new `kind`s, with their own
  permission and licence decision.
- **Plugins on another machine.** `base_url` is loopback only. A LAN plugin needs a story
  for TLS and for tokens crossing the network first.
- **A plugin's own config UI and storage.** A plugin keeps its settings itself, and its
  dock is where it edits them. There's no `config` section in the manifest and no state dir
  handed to the plugin yet.
- **Chat replies, badges, pinned messages and polls** in `ChatMessage`. Additive later.
- **Dependencies between plugins**, and plugin-to-plugin events beyond `plugins.invoke`.
- **Distribution**: a plugin index, signatures, auto-update. Installing is putting a folder
  in place.
