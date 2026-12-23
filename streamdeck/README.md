# Castwright for Stream Deck

A Stream Deck plugin that drives a Castwright engine over the LAN — go live, cut scenes, mute the mic, ride the music, throw up the BRB slate, record, and see at a glance whether anything's down. Built for an MK.2 on the desk talking to the engine on the bench machine.

## Keys

| Key | Press | Shows |
|---|---|---|
| **Go live / End** | Hold (1 s by default) to go live; hold again to end. A tap re-runs preflight. | Red with the on-air clock while live. Off air: `READY`, or the preflight problems — fatal count and the first thing that's wrong. A refused go-live shows the reason for a few seconds. |
| **Scene** | Puts the scene on program (cut, or a fade if set). | Lit blue on program, red when that program is on air. |
| **BRB slate** | Cuts to the slate scene (`brb`); press again to go back to the scene it replaced. | Amber while the slate is up. |
| **Mic mute** | Toggles the strip's mute (`mic`). | Green `LIVE` or red `MUTED`. |
| **Volume** | Steps the strip (`music`) up or down by 3 dB, or mutes it. | Level in dB and a bar. |
| **Record** | Starts or stops recording, on air or off. | Recording clock and a red dot. |
| **Engine status** | Steps through what's down. | `OK` (with bitrate while live), or how many units are offline or stalled and which. |
| **Rig profile** | Switches to its profile (an id from the config), or with none set, to the next one. Off air only. | `BENCH / ACTIVE` (green), `PROFILE / Test rig`, `… / OFF AIR / FIRST` on air |
| **Next on the hit list** | Ticks the event it shows off the hit list (`stream-events.ack`), so the desk sees it too. Nothing left: the key flashes. | The oldest event nobody has ticked yet: name, what it was (`BITS 100`, `GIFT ×5`, `$5`, `RAID 42`) and how many are left. `ALL DONE` when the list is clear, `OFF AIR` with no stream. A gift's recipients fold under the gift, like on the desk. |
| **Alert box** | Set to *Pause / resume*: holds the alert queue, and lets it go on the next press. Set to *Skip*: ends the alert on screen. | `ALERTS / ON`, `PLAYING`, or amber `PAUSED` with how many wait. The skip key names the alert on screen. |
| **Data value** | Reads the value again. | A data channel value, big: `viewers.total`, `subs.twitch`, `session.bits`, a benchhud reading. Large numbers shorten (`12.3K`). Viewer counts show `—` off air. |
| **Marker** | Drops a stream marker (`markers.add`) with the note set on the key, for clips and VOD chapters later. The engine keeps it with the stream and asks Twitch for one too. On air only. | `DROP` on air, `OFF AIR` off it. After a press, green `MARKED #3` and whether Twitch got one (`+ TWITCH`, `TWITCH SIGN-IN` when the sign-in lacks the scope). |
| **Prediction** | Opens the bench's "Will it live?" prediction (`predictions.open`: the `[bench.prediction]` question, on the job on the bench), then on the next press locks it (`predictions.close`) so no more bets go in. Locked, a press just flashes: settling is the resolve keys' job, or the job's own fixed / dead. | `PREDICT / OPEN` (outlined blue), with how the last one went (`LAST: YES`, `LAST: REFUND`). Green `BETS OPEN` with the pot while bets go in, amber `LOCKED` with the pot once locked. `NO POINTS` when viewer points are off. |
| **Resolve prediction** | Set to *Yes wins*, *No wins* or *Refund every stake*. Hold (1 s by default) to settle the open or locked prediction: `predictions.resolve` pays the winners, `predictions.cancel` gives every stake back. A tap does nothing — paying out can't be undone. | Its side's points (the whole pot for refund) and `HOLD`, filling while held. Green `PAID 1,600` or `REFUNDED` after. `NONE` when nothing's going. |
| **Plugin action** | Calls a running plugin's action (`plugins.invoke`) with the params set on the key: Chatwright's *Clear chat*, or *Send to chat* with a canned `{"text": "BRB, swapping the board"}`. A failure flashes the key and says why for a few seconds (`NO ANSWER`, `BAD PARAMS`). | The action and the plugin, outlined blue. Amber `PLUGIN DOWN` while the plugin isn't running, and `NOT OFFERED` when it runs without that action. The inspector lists running plugins and their actions, with a field per param. |

Page 2 is Stream Deck's own Next/Previous Page.

**Offline means offline.** The engine sends a status heartbeat every second; if the plugin hears nothing for 3.5 s it drops the connection and every key goes to `OFFLINE`. A quiet connection gets a WebSocket ping, and the engine's pong counts as a heartbeat. A pulled cable doesn't close a TCP socket, so waiting for one would leave a stale `LIVE` on the deck — this doesn't. It reconnects on its own and takes the engine's word on what's live when it's back.

## Setup

1. Install the plugin: download `com.castwright.streamdeck.streamDeckPlugin` from a `streamdeck-v*` release (or build it with `npm run pack`, into `dist/`) and double-click it. The **Castwright MK.2** profile comes with it.
2. Select any Castwright key and fill in **Engine (all keys)**: the engine's host, port (`4466`), and API token. The token is the part after `#token=` in `castwright-engine control-url` on the engine machine.
3. The engine has to listen on the LAN for this, not just loopback: `CASTWRIGHT_BIND=0.0.0.0:4466` (or the machine's LAN address).

A deck that only uses plugin action keys doesn't need the API token. A token with just `actions:invoke` (`POST /tokens` on the engine, `{"id": "deck", "scopes": ["actions:invoke"]}`) is enough. It gets no status heartbeat, so the plugin pings it, and the other keys show nothing useful with it. A marker key on a scoped token needs `markers:write` to drop markers and `state:read` to know when it's on air. The prediction keys on a scoped token need `predictions:write` to open, lock and settle and `events:read` to see where it stands (`{"id": "deck", "scopes": ["predictions:write", "events:read"]}`). With only `events:read` they show the prediction and say `NO SCOPE` on a press.

The host and token live in the plugin's global settings — Stream Deck keeps those in the macOS keychain. They're never in the profile or the repo. The token goes in an `Authorization` header, never a URL, and never into a log line.

The default profile expects BENCH's scene ids (`starting-soon`, `overhead-camera`, `scope-camera`, …), a `brb` scene for the slate, and `mic` and `music` strips. A key whose scene or strip the engine doesn't have says `NO SCENE` or `NO STRIP`; pick another from its inspector.

## Releases

The plugin versions on its own. release-please treats `streamdeck/` as its own component: `feat`/`fix` commits that touch it go into a `streamdeck-vX.Y.Z` release, separate from the engine's `vX.Y.Z`. The release workflow attaches the packed `.streamDeckPlugin`, and CI packs one on every PR as an artifact.

`package.json` holds the version. Stream Deck wants four parts in `manifest.json`, so `scripts/sync-version.mjs` writes `X.Y.Z.0` there (the build runs it, CI checks it, and the release workflow runs it on the release PR).

## Developing

```bash
npm ci
npm test          # unit tests, the client against a stand-in engine, and the built plugin
npm run build     # bin/plugin.js and the profile
npm run watch     # rebuild and restart the plugin on save (needs `npx streamdeck link com.castwright.streamdeck.sdPlugin` once)
```

- `src/engine/` — the connection and the state built from the engine's events. Losing the connection wipes the state.
- `src/keys/` — what each key draws for a state (pure, so it's tested without Stream Deck) and the long press.
- `src/actions/` — the Stream Deck side: one class per key.
- `profiles/mk2.json` — the default layout; `scripts/make-profile.mjs` turns it into the `.streamDeckProfile`.
- `scripts/fake-engine.mjs` — a stand-in engine on loopback that follows `crates/castwright-api`. Run it to try keys with no rig: `CASTWRIGHT_API_TOKEN=<throwaway> PORT=4477 node scripts/fake-engine.mjs`. `POST /_fake/{live,fatal,clear,pause,resume,kick,unit-down,unit-up,event,viewers}` (with the token) flips its state; `pause` is the pulled cable, `event` sends a stream event (go `live` first to keep it), `viewers` sets `viewers.total`.

`test/plugin.test.ts` runs the built bundle the way Stream Deck does, against a stand-in Stream Deck and the stand-in engine. `test/real-engine.test.ts` is read-only against a real engine and runs only when `CW_ENGINE_HOST`, `CW_ENGINE_PORT` and `CW_ENGINE_TOKEN` are set.
