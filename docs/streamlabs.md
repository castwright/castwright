# Streamlabs tips

The engine reads tips from Streamlabs and records them as stream events: `platform: external`,
`kind: donation`, with the name, amount, currency and message. The message stays off air unless
an overlay opts in, like every other viewer message. Tips count toward goals and session totals
like any other donation.

**Tips are recorded only while you're live.** Off air the engine takes only test events, so a
real tip that comes in then is dropped — Streamlabs doesn't send it again. (Ko-fi, Buy Me a Coffee
and Patreon are different: the [relay](relay.md) holds those until the show starts.)

The engine connects out to the Streamlabs Socket API (`sockets.streamlabs.com`), so no public
URL, port forward or relay is needed.

## Sign in

1. In the Streamlabs dashboard, open **Settings → API Settings → API Tokens** and copy the
   **Your Socket API Token** value.
2. On the engine's machine, run this and paste the token when asked. It isn't shown.

   ```bash
   castwright-engine streamlabs-login
   ```

The token is stored in the keyring as `castwright/streamlabs`. A running engine picks it up
within a minute; no restart. From a pipe, the command reads the token as one line.

`CASTWRIGHT_KEYRING_SERVICE` moves the entry like every other sign-in, and
`CASTWRIGHT_PLATFORMS=off` leaves Streamlabs out entirely.

The socket token is the sign-in Streamlabs' own socket server checks, and it's read-only: it
can see alerts, not touch the account. Regenerating it in the dashboard revokes the old one;
store the new one with `streamlabs-login` again.

## What's kept, and what isn't

- **Donations** (`event` of type `donation`) become donations. One event can carry several;
  each is kept.
- **Test alerts** from the Streamlabs dashboard carry `isTest`. A test donation is kept with
  `test: true`: it plays the alert box but never reaches totals, goals or the leaderboard. A
  donation without a currency takes `[streamlabs] currency` (default `USD`).
- **Follows, subs, bits, raids, Super Chats and the rest** that Streamlabs relays from Twitch,
  YouTube and other accounts (anything whose `for` isn't `streamlabs`) are ignored. EventSub
  and YouTube live chat are the source for those, so nothing is counted twice. So are
  Streamlabs' own bookkeeping events (`streamlabels`, `alertPlaying`…).

## Status

`status.platforms.streamlabs` says how the socket is doing, for the booth's Accounts view:

| Field | Meaning |
| --- | --- |
| `state` | `waiting` (no token, or Streamlabs refused it), `connecting`, `live`, `offline` (dropped, retrying), or `off` |
| `signed_in` | a token is stored |
| `message` | why it's waiting or offline |
| `tips`, `tests`, `ignored` | donations received (off-air ones included, though they aren't recorded), test donations, and events ignored, since the engine started |
| `restarts`, `retry_in_ms` | new sockets after a drop, and when the next try is |

A dropped socket is replaced after a backoff (1 s, doubling to a minute). Tips sent while it's
down are lost; Streamlabs doesn't replay them. A refused token ("Authentication error") isn't
tried again until a new one is stored. None of this touches program output, and the token —
which rides in the socket URL — never shows up in a log or a status message.

## Config

Optional, in the engine config:

```toml
[streamlabs]
currency = "CAD"  # the currency for a donation that carries none
eio = 4           # Engine.IO version to ask for: 4, or 3 (Streamlabs takes both)
```
