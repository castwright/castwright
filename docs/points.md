# Viewer points

Channel points only exist on Twitch. These work on Twitch and YouTube both: viewers earn them
by hanging out and chatting, and by following, subbing, cheering, Super Chatting and raiding.
Plugins spend them (cosmetics, emote effects) and can award them (a mini-game's prize, a
quest's reward), and "Will it live?" predictions on bench
streams stake them ([Bench streams](bench.md)). Every change goes in a
ledger, so a balance can always be explained, and undone when it shouldn't be there.

Points are **off** until you turn them on. Needs engine 0.1.100 or later; linking accounts and
the points overlay need 0.1.106 or later; plugin awards need 0.1.121 or later.

**Tried in real chat** (2026-12-28, engine 0.1.144): `!points` on Twitch and YouTube, and
`!addpoints` on Twitch, adding and taking away — all typed by the broadcaster. Not tried
live yet: `!give`, `!link`, earning by watching, plugin awards, or any of it from an ordinary viewer.

!!! warning "Running StreamElements too?"
    Its bot has its own `!points` and `!addpoints`. With both on, both answer, and one `!addpoints`
    changes the viewer's balance in both. Turn those commands off in StreamElements, or leave
    points off here.

## Config

```toml
[points]
enabled = true
name = "points"            # what chat replies call them
per_minute = 10            # each minute live, to everyone who chatted lately
chat_window_minutes = 10   # "lately"
follow = 50
sub = 500                  # a sub or resub, a YouTube membership or milestone
gift_per_sub = 250         # to the gifter, per sub or membership gifted
per_100_bits = 100         # a cheer: 100 bits → 100 points
per_usd = 100              # a Super Chat or Super Sticker, per US dollar
raid = 200                 # to the raider
raid_per_viewer = 1        # plus this per viewer they brought
cooldown_secs = 30         # between one viewer's commands
give = true                # whether !give works
link = true                # whether !link works (!unlink always does)
link_minutes = 5           # how long a link code, then its confirm, stays good
award_max = 1000           # the most one plugin award can give
award_per_hour = 10000     # the most one plugin can award in any rolling hour
```

Every key is optional; the values above are the defaults. Set a bonus to `0` to turn it off.
`chat_window_minutes` is at least 1; `link_minutes` is 1 to 60. `award_max` and
`award_per_hour` are at most 1000000, and either one at `0` turns plugin awards off.
A Super Chat in another currency converts through `[goals.rates]`; one with no rate earns
nothing rather than a guess.

## How it earns

- **Watching while chatting.** Each minute the stream is live, everyone who chatted in the
  last `chat_window_minutes` gets `per_minute`. The broadcaster doesn't pay themselves.
  Who chatted survives an engine restart mid-stream — it comes back from the stream's chatter
  counts (the same ones the [recap](recap.md#top-chatters) uses: who and how many, never what
  they said). The window still counts from each viewer's last message, so the time the
  engine was down eats into it, and the first minute after a restart pays a minute after the
  engine is back: downtime never earns. The counts are saved every 15 seconds, so a crash
  can forget the last few seconds of who chatted. Needs stream events on (they are by
  default) and engine 0.1.120; before that, or with the recap's
  [`count_chatters`](recap.md#how-long-the-counts-are-kept) off, people need to chat again
  after a restart.
- **Bonuses** come from the stream events the engine already records. A redelivered event
  (EventSub resending, a YouTube reconnect) pays once, across restarts too. Test events,
  refunds, anonymous gifts and the people who *received* a gifted sub earn nothing; the
  gifter gets the gift bonus.
- **A wallet is one viewer on one platform**, keyed by the platform's user id — until they
  [link](#linking-twitch-and-youtube) their Twitch and YouTube accounts into one.

## Chat commands

Replies go out through the chat plugin ([Chatwright](https://github.com/castwright/chatwright))
on the platform the command came from.

| Command | Who | Does |
|---|---|---|
| `!points` | anyone | your balance |
| `!points <name>` | anyone | someone else's |
| `!give <name> <n>` | anyone | moves `n` of yours to them |
| `!addpoints <name> <n>` | mods, broadcaster | adds `n` (negative takes away) |
| `!setpoints <name> <n>` | mods, broadcaster | sets the balance to `n` |
| `!link` | anyone | starts linking this account with your other platform's |
| `!link <code>` / `!link confirm` | anyone | the other two steps (below) |
| `!unlink` | anyone | ends your link |
| `!unlink <name>` | mods, broadcaster | ends someone else's |

`<name>` is a login or display name, `@` optional, of someone the engine has seen in chat or
an event on that platform. Each viewer gets one command per `cooldown_secs`; a command inside
the cooldown is ignored, not answered. Mods skip the cooldown.

## Linking Twitch and YouTube

Someone who watches on both platforms can put both accounts in one wallet. It's three steps,
because the code shows up in public chat:

1. On Twitch (or YouTube), type `!link`. The reply has a six-character code (capital letters and digits).
2. In the other platform's chat, type `!link <code>` within `link_minutes`.
3. Back on the first platform, type `!link confirm`. The reply names the account that used
   the code, so if someone else grabbed it first, don't confirm — just `!link` again.

Then it's one wallet: whatever the YouTube account had moves onto the Twitch account, and from
then on everything aimed at either account lands there — watch points (paid once a minute,
not twice, when they chat on both), bonuses, `!points`, `!give` to or from either name,
mods' `!addpoints` and `!setpoints`, and plugin spends. The leaderboard shows the pair once.

- **One link per account.** A linked account asking again is told to `!unlink` first.
- **`!unlink` keeps the points on Twitch.** The YouTube account starts again from zero. A mod
  can `!unlink <name>` for someone.
- **To split it back the way it came in, roll back the link** instead
  (`POST /points/rollback` with either `link` entry's id). Twitch hands back what YouTube
  brought, or what's left of it if some was spent — a rollback never makes points — and the
  link ends. Only the link that's in place rolls back; an unlink doesn't.
- Codes live in memory and run out: an engine restart drops any in flight, never a finished
  link. Wrong codes go through the same per-viewer cooldown as every other command.
- The booth can link and unlink by hand: `POST /points/link`, `POST /points/unlink`, and
  `GET /points/links` lists them.

## Plugin awards

A plugin with the `points:award` scope can hand out new points: a Spritewright mini-game
paying its winner, a quest plugin's reward. That's a bigger deal than spending — an award
makes points out of nothing — so it's its own scope, and it has two caps a buggy plugin
can't get past:

- **Per call:** `award_max` (default 1000). More than that is refused.
- **Per plugin, per rolling hour:** `award_per_hour` (default 10000), all viewers together.
  An award that would take the plugin over it is refused, and the error says how much is
  left and when the oldest award in the window ages out. The count comes from the ledger,
  so a restart doesn't reset it, and an award you've rolled back still counts — the cap is
  about what the plugin tried to print.

Awards only work while points are on. An award to someone with no wallet yet makes one, and
one to a linked YouTube account lands in the shared Twitch wallet. Each is a ledger entry
with `reason: "award"`, `by: "plugin:<id>"` and the plugin's reason in `note`, so you can
see who paid what and why, and roll back any of them like everything else.

You grant it in the booth when you enable the plugin: **Give viewers points, up to a cap per
award and per hour**. Needs booth 0.1.19 and engine 0.1.121 or later.

## The ledger

Every change is an entry: the wallet, how much, the balance after, why (`watch`, `follow`,
`sub`, `gift`, `cheer`, `super_chat`, `raid`, `give`, `add`, `set`, `spend`, `rollback`,
`import`, `link`, `unlink`, `award`, and for predictions `bet`, `payout`, `refund`) and who did it. It lives in the engine's state folder,
`stream-events/points/ledger.jsonl`, one line per change, written before anything moves.

- **Roll back** any entry with `POST /points/rollback {"id": n}`. A give rolls back both sides.
  An entry on an account that's linked now comes out of the shared wallet.
  An entry rolls back once. A balance never goes below zero, so rolling back a bonus that was
  already spent takes back what's left, and the rollback entry says how much that was.
- **Export** with `GET /points/export`: every balance and the whole ledger as JSON.
- **Import** with `POST /points/import`. An export with its `ledger` replaces this one (the old
  file stays beside it as `ledger.before-import-<time>.jsonl`) and must add up to its balances.
  A file with `balances` only sets each wallet to its number, with an `import` entry per change
  — handy for moving balances over from another bot. A linked YouTube account's row sets
  nothing; its points are on the Twitch row. Links come along with a whole ledger.

## The API

| Call | Scope |
|---|---|
| `points.get` / `GET /points/balances/{platform}/{user_id}` | `points:read` |
| `points.balances` / `GET /points/balances` | `points:read` |
| `points.leaderboard` / `GET /points/leaderboard?platform=&limit=` | `events:read` |
| `points.spend` / `POST /points/spend` | `points:spend` |
| `points.award` / `POST /points/award` | `points:award` |
| `points.ledger` / `GET /points/ledger?platform=&user_id=&since=&limit=` | admin |
| `points.rollback` / `POST /points/rollback` | admin |
| `points.export` / `GET /points/export` | admin |
| `points.import` / `POST /points/import` | admin |
| `points.links` / `GET /points/links` | admin |
| `points.link` / `POST /points/link {a, b}` | admin |
| `points.unlink` / `POST /points/unlink {platform, user_id}` | admin |

`points.get`, `points.spend` and `points.award` take either account of a linked pair and use the shared
wallet; a row carries `linked` with the other account.

A plugin's spend is atomic and refuses a short balance with a 409; an award over a cap is
refused with a 400 (per call) or a 429 (per hour). A `ref` makes a retry of either safe.
The [plugin API](plugin-api.md#viewer-points) has the details.

## The overlay

`/overlays/points` is a points leaderboard in the gifter leaderboard's look: the top `limit`
viewers (default 5), on both platforms or one (`platform=twitch|youtube`; a linked viewer
counts on both), a linked pair as one row with both badges. The heading defaults to "Top" and
your `name`. It asks the engine for the board every `every` seconds (default 5), since
balances move all stream. `limit` is 1 to 20, `every` is 2 to 60, and `badges=off` drops the
platform badges. Add it from the booth's overlay picker like the others.

## Not yet

- A live event when a balance changes. Poll `points.get` or the leaderboard for now.
