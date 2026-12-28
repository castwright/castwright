# StreamElements tips and purchases

The engine reads tips and merch purchases from StreamElements and records them as stream events. A tip is
`platform: external`, `kind: donation`, with the name, amount, currency and message. The
message stays off air unless an overlay opts in, like every other viewer message. Tips count
toward goals and session totals like any other donation.

**Tips and purchases are recorded only while you're live.** Off air the engine takes only test
events, so a real tip or purchase that comes in then is dropped — StreamElements doesn't send
it again. (Ko-fi, Buy Me a Coffee
and Patreon are different: the [relay](relay.md) holds those until the show starts.)

The engine connects out to StreamElements' Socket API (`realtime.streamelements.com`), so no
public URL or port forward is needed.

## Sign in

1. In the StreamElements dashboard, open your account's **Channels** page and choose
   **Show secrets**. Copy the **JWT token**.
2. On the engine's machine, run this and paste the token when asked. It isn't shown.

   ```bash
   castwright-engine streamelements-login
   ```

The token is stored in the keyring as `castwright/streamelements`. A running engine picks it
up within a minute; no restart. A JWT is recognised by its shape. For an OAuth2 token or an
overlay token, name the method: `castwright-engine streamelements-login oauth2` or
`… apikey`. From a pipe, the command reads the token as one line.

`CASTWRIGHT_KEYRING_SERVICE` moves the entry like every other sign-in, and
`CASTWRIGHT_PLATFORMS=off` leaves StreamElements out entirely.

## What's kept, and what isn't

- **Tips** (`event` of type `tip`) become donations.
- **Merch and store purchases** (`merch`, `purchase`) become `purchase` events: an alert and a
  hit-list line, but not a tip, so they add to no tip total or goal. The message is the
  buyer's, else what they bought (`Hoodie, Sticker ×3`). A purchase with no price (a
  membership comes as `-1`) still makes an alert. The alert is off until
  `[alerts.kinds.purchase] enabled = true` — see [the alert box](alerts.md#purchases).
- **The emulate button** in StreamElements sends `event:test`. A test tip is kept with
  `test: true`: it plays the alert box but never reaches totals, goals or the leaderboard.
  A test purchase works the same way.
  A test tip carries no currency, so it takes `[streamelements] currency` (default `USD`).
- **Follows, subs, cheers, raids and the rest** that StreamElements relays from Twitch are
  ignored. EventSub is the source for those, so nothing is counted twice.

## Status

`status.platforms.streamelements` says how the socket is doing, for the booth's Accounts view:

| Field | Meaning |
| --- | --- |
| `state` | `waiting` (no token, or StreamElements refused it), `connecting`, `live`, `offline` (dropped, retrying), or `off` |
| `signed_in` | a token is stored |
| `message` | why it's waiting or offline |
| `channel` | the StreamElements channel id, once authenticated |
| `tips`, `purchases`, `tests`, `ignored` | tips and purchases received (off-air ones included, though they aren't recorded), tests, and relayed events ignored, since the engine started |
| `restarts`, `retry_in_ms` | new sockets after a drop, and when the next try is |

A dropped socket is replaced after a backoff (1 s, doubling to a minute). Tips sent while it's
down are lost; StreamElements doesn't replay them. A refused token isn't tried again until a
new one is stored. None of this touches program output.

## Config

Optional, in the engine config:

```toml
[streamelements]
currency = "CAD"  # the currency test tips are shown in
eio = 4           # Engine.IO version to ask for: 4, or 3 for a socket.io 2 server
```
