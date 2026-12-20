# Viewer points

Channel points only exist on Twitch. These work on Twitch and YouTube both: viewers earn them
by hanging out and chatting, and by following, subbing, cheering, Super Chatting and raiding.
Plugins spend them (cosmetics, emote effects), and "Will it live?" predictions on bench
streams stake them ([Bench streams](bench.md)). Every change goes in a
ledger, so a balance can always be explained, and undone when it shouldn't be there.

Points are **off** until you turn them on. Needs engine 0.1.100 or later.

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
```

Every key is optional; the values above are the defaults. Set a bonus to `0` to turn it off.
`chat_window_minutes` is at least 1.
A Super Chat in another currency converts through `[goals.rates]`; one with no rate earns
nothing rather than a guess.

## How it earns

- **Watching while chatting.** Each minute the stream is live, everyone who chatted in the
  last `chat_window_minutes` gets `per_minute`. The broadcaster doesn't pay themselves.
  Who chatted is kept in memory, so after an engine restart people need to say something
  again before they earn.
- **Bonuses** come from the stream events the engine already records. A redelivered event
  (EventSub resending, a YouTube reconnect) pays once, across restarts too. Test events,
  refunds, anonymous gifts and the people who *received* a gifted sub earn nothing; the
  gifter gets the gift bonus.
- **A wallet is one viewer on one platform**, keyed by the platform's user id. Someone on
  both Twitch and YouTube has two wallets for now.

## Chat commands

Replies go out through the chat plugin ([duplexchat](https://github.com/castwright/duplexchat))
on the platform the command came from.

| Command | Who | Does |
|---|---|---|
| `!points` | anyone | your balance |
| `!points <name>` | anyone | someone else's |
| `!give <name> <n>` | anyone | moves `n` of yours to them |
| `!addpoints <name> <n>` | mods, broadcaster | adds `n` (negative takes away) |
| `!setpoints <name> <n>` | mods, broadcaster | sets the balance to `n` |

`<name>` is a login or display name, `@` optional, of someone the engine has seen in chat or
an event on that platform. Each viewer gets one command per `cooldown_secs`; a command inside
the cooldown is ignored, not answered. Mods skip the cooldown.

## The ledger

Every change is an entry: the wallet, how much, the balance after, why (`watch`, `follow`,
`sub`, `gift`, `cheer`, `super_chat`, `raid`, `give`, `add`, `set`, `spend`, `rollback`,
`import`, and for predictions `bet`, `payout`, `refund`) and who did it. It lives in the engine's state folder,
`stream-events/points/ledger.jsonl`, one line per change, written before anything moves.

- **Roll back** any entry with `POST /points/rollback {"id": n}`. A give rolls back both sides.
  An entry rolls back once. A balance never goes below zero, so rolling back a bonus that was
  already spent takes back what's left, and the rollback entry says how much that was.
- **Export** with `GET /points/export`: every balance and the whole ledger as JSON.
- **Import** with `POST /points/import`. An export with its `ledger` replaces this one (the old
  file stays beside it as `ledger.before-import-<time>.jsonl`) and must add up to its balances.
  A file with `balances` only sets each wallet to its number, with an `import` entry per change
  — handy for moving balances over from another bot.

## The API

| Call | Scope |
|---|---|
| `points.get` / `GET /points/balances/{platform}/{user_id}` | `points:read` |
| `points.balances` / `GET /points/balances` | `points:read` |
| `points.leaderboard` / `GET /points/leaderboard?platform=&limit=` | `events:read` |
| `points.spend` / `POST /points/spend` | `points:spend` |
| `points.ledger` / `GET /points/ledger?platform=&user_id=&since=&limit=` | admin |
| `points.rollback` / `POST /points/rollback` | admin |
| `points.export` / `GET /points/export` | admin |
| `points.import` / `POST /points/import` | admin |

A plugin's spend is atomic and refuses a short balance with a 409; a `ref` makes a retry safe.
The [plugin API](plugin-api.md#viewer-points) has the details.

## Not yet

- Linking a Twitch and a YouTube account to one wallet.
- A leaderboard overlay. The leaderboard call is there for it.
- Plugins awarding points. They can read and spend, not add.
- A live event when a balance changes. Poll `points.get` or the leaderboard for now.
