# Twitch ad breaks

Twitch runs ads whether you're mid-sentence or not. Castwright shows you when the next break is
coming, counts down the one that's running, and can put a scene up while it plays.

It never starts an ad, and it never snoozes one on its own. Twitch only — YouTube's ads aren't
covered.

Needs an engine newer than 0.1.138, and booth 0.1.25 or later for the banner. It's tested against
a stand-in for Twitch, not a real ad break yet.

## Turn it on

**Sign in to Twitch again.** Ads need two permissions older sign-ins don't have:
`channel:read:ads` to see the breaks, and `channel:manage:ads` to snooze them. Press **Sign in
again** on the booth's Twitch card ([Accounts](booth.md#accounts)). Until you do, the banner says
**Sign in to Twitch again to see ad breaks**, and everything else on Twitch works as before.

## In the booth

A banner sits under the top bar while you're live:

| It says | What it means |
|---|---|
| **Next ad in 8 min (1:00 long)** | Twitch has a break scheduled. Under a minute away, the banner turns amber. |
| **Ad break: 1:12 left** | Viewers are watching ads. **(scheduled)** after it means Ads Manager ran the break. |
| **No ad break scheduled** | Twitch has nothing coming up. |
| **Pre-roll free for 12 min** | New viewers get no ad on the way in for that long. |

**Snooze (3 left)** pushes the next scheduled break back. The number is how many snoozes Twitch
is giving you, and the banner says when the next one comes. If Twitch says no, the banner shows
why.

Off air there's no banner.

## A scene for the break

Off by default. Name a scene, restart the engine, and it goes on program when a break starts:

```toml
[ads]
break_scene = "brb"
```

When the break ends, the scene you were on comes back. Change scenes yourself during the break and
Castwright leaves it where you put it. A scene that isn't in the config is an error at start.

Viewers who don't get the ad — subscribers, usually — see that scene the whole time, and so does
YouTube. Pick one worth looking at.

## How it knows

Twitch tells the engine when a break starts and how long it runs, but not when it ends. The engine
works the end out from those two. It reads the schedule when you go live, after each break, after a
snooze and every 5 minutes in between — never off air.

## From the API

| HTTP | WebSocket | Scope | |
|---|---|---|---|
| `GET /ads` | `ads.get` | `state:read` | The break running now and the next one |
| `POST /ads/snooze` | `ads.snooze` | `live:control` | Snooze the next break; answers with the new state |

The `ads` event (`state:read`) carries the same state each time it changes. It isn't sent every
second, so count down from `break_ends_at` yourself:

```json
{
  "live": true, "in_break": false,
  "break_ends_at": null, "break_length_s": null, "automatic": null,
  "next_break_at": 1690931298000, "next_break_length_s": 60,
  "snoozes_left": 3, "next_snooze_at": 1690932198000, "preroll_free_s": 90,
  "scopes_ok": true, "message": null
}
```

- **Times** are milliseconds since the Unix epoch, `null` when there's nothing to say. Off air the
  whole schedule is `null`.
- **`scopes_ok: false`** means the sign-in is missing a permission, and `message` says so.
- **A snooze that can't happen** is a `409`: off air, nothing scheduled, no snoozes left, or a
  missing permission. It's a `404` with no Twitch sign-in, and a `502` when Twitch can't be reached.

For a deck key, the data keys are `ads.in_break`, `ads.remaining_s` and `ads.next_in_s`. Overlays
that go out on stream can't read them unless you allow it.
