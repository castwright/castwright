# Polls

One poll on Twitch and YouTube at once, with one combined result. Viewers vote in the poll
their app already shows: no `!vote 2`, no third-party bot. Start it from the booth's Polls
panel or the API, and put the poll overlay in a scene.

## The rules

- **One at a time.** Starting a second poll while one is open is refused.
- **The limits are the shorter platform's.** A 60-character question and 25 per option
  (Twitch), 2–4 options (YouTube), 15 seconds to 30 minutes (Twitch). A poll that passes
  these never bounces off either platform for its shape.
- **The engine's timer ends it**, on both platforms at once. A platform's final tally can
  arrive after that, and it still updates the result.
- **One platform failing doesn't stop the other.** The poll runs where it could open, and
  says which platform is missing and why. With neither, it doesn't start.
- **A tie is a tie.** Nothing breaks it.

## Twitch

A native Twitch poll, opened and ended through Helix, with counts from EventSub. It needs
the `channel:manage:polls` permission, which older sign-ins don't have: they keep reading
events, but polls report `sign_in_again` until you sign in again from the booth.

Native polls need Affiliate or Partner. Without that, the Twitch part counts chat votes
instead: `1` to `4` in chat, one vote per viewer, and the last one counts. That needs a chat
plugin reading Twitch chat ([duplexchat](https://github.com/castwright/duplexchat)). With
none, Twitch reports `no_chat` rather than quietly counting nothing.

## YouTube

A poll in the live chat, closed with its final tally kept. YouTube needs a live chat, so off
air it's `not_live`. Running counts come from the live chat stream the engine already holds
open, so they move every 10 seconds or so (slower as the day's quota runs down), not on every
vote. Opening and closing a poll costs 50 quota units each.

## On stream

`/overlays/poll` shows the question, combined bars and the time left while it's open, then
the result. Add these to its URL (`/overlays/poll?token=…&split=on`):

| Option | Default | What it does |
|---|---|---|
| `split` | `off` | Each platform's count under each bar |
| `hold` | `10` | Seconds the result stays up after the poll ends, 0–60 |
| `numbers` | `count` | `count`, `percent` or `both` |

It's text only, themed like the other overlay pages.

## Over the API

```text
polls.get                       GET  /polls        events:read
polls.start {question,          POST /polls        admin
             options, duration_s}
polls.end   {id?}               POST /polls/end    admin
event poll  {"poll": …}                            events:read
```

`polls.get` gives the open poll (or `null`), the last few polls, and the limits. `polls.start`
answers 409 while one is open, 400 over a limit, and 502 when neither platform could open it,
saying why for each. The `poll` event follows every change: started, counts moved, ended, a
final tally.

Each platform's part of a poll has a `state` (`running`, `closed` or `missing`) and, when
missing, a `code`:

| Code | Means |
|---|---|
| `sign_in_again` | Twitch's sign-in predates the polls permission |
| `not_signed_in` | That platform isn't signed in |
| `not_live` | YouTube has no live chat to poll in |
| `no_chat` | Twitch can't run native polls and no chat plugin reads Twitch chat |
| `off` | Platforms are off on this engine (`CASTWRIGHT_PLATFORMS=off`) |
| `failed` | The platform refused; the message says why |

The overlay token can read polls but can't start or end them. The full shapes are in
[the plugin API](plugin-api.md).
