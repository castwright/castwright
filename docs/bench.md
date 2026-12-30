# Bench streams

A repair stream has three things viewers keep asking about: what's on the bench, what the
meters say right now, and whether it's going to make it. Castwright reads the first two off
the data channel benchhud already feeds, puts the job on an overlay, answers `!volts`, `!amps`
and `!temp` in chat on Twitch and YouTube — and runs a "Will it live?" prediction, paid in
[viewer points](points.md), on both platforms at once.

Everything here goes through the on-air whitelist (`[data] on_air`). If a key can't go on a
data-bound source, it can't go on the job card or into a chat reply either.

Needs engine 0.1.105 or later. To read benchhud, tell the engine where it is and restart it:

```toml
[data]
benchhud = "http://127.0.0.1:8780"
```

**Tried in real chat:**

- **With benchhud's own readings** (2026-12-29, engine 0.1.145): `!volts` and `!amps` on Twitch, with
  the supply at 0 V.
- **With readings set by hand over the API** (2026-12-28, engine 0.1.144): `!volts` on Twitch and
  YouTube, and `!amps` on Twitch.
- **Not tried yet:** benchhud's readings on YouTube, and `!temp` with a real reading. The job card gets
  the right values from benchhud off air, but the job overlay hasn't been on a stream.

## The job on the bench

The card is built from the `job.*` keys:

| Key | From | What it is |
|---|---|---|
| `job.device` | benchhud's job feed | The device: `iPhone 12`, `MacBook Pro A2338` |
| `job.status` | benchhud's job feed, or you | Where it's at (below) |
| `job.fault` | you, over the API | The bench's one-line fault: `No power after a drop` |
| `job.board_id` | benchhud's job feed | The board number, `820-02020` |
| `job.id` | benchhud's job feed | benchhud's job id |

**`job.fault` is new, and it isn't the customer's `symptoms`.** Symptoms are free text typed
from what a customer said, and they never go on air — Castwright refuses any key with
`symptoms`, `serial` or `customer` in it, whatever the whitelist says. A fault is the short
line you'd say out loud on stream. benchhud doesn't send one yet, so set it yourself:

```sh
curl -X POST http://127.0.0.1:4466/data -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"key": "job.fault", "value": "No power after a drop"}'
```

It belongs to its job: when benchhud switches to another job (or none), `job.fault` is
cleared. If benchhud ever sends a `fault` field on its job card, that's taken instead.

### The four statuses

On air, a job is one of four. benchhud and benchhud-intake each have their own words, so they
map onto these:

| On air | benchhud | benchhud-intake | Or set `job.status` to |
|---|---|---|---|
| **Diagnosing** | `open`, `in_progress` | `awaiting_arrival`, `intake`, `diagnosing`, `repairing` | `diagnosing` |
| **Waiting on parts** | `waiting` | `awaiting_parts` | `waiting_on_parts` |
| **Fixed** | `done` | `ready`, outcome `repaired` | `fixed` |
| **Dead** | `scrapped` | outcome `unrepairable` | `dead` |

Case, spaces and dashes don't matter (`Waiting on parts` works). A status that maps to none of
them — `quoted`, a bare `closed` — shows its own words with no colour.

### The overlay

`/overlays/job?token=<overlay token>` — add it as a browser source. It hides itself when
nothing's on the bench.

| Option | Default | |
|---|---|---|
| `title` | `On the bench` | The heading. Empty hides it. |
| `fault` | `on` | Show `job.fault`. |
| `board` | `off` | Show `job.board_id`. |

### The API

```text
bench.job                    GET /bench/job          data:read
← {"job": {"device", "fault"?, "board_id"?, "id"?,
           "status": "diagnosing" | "waiting_on_parts" | "fixed" | "dead" | null,
           "status_raw"?, "status_label"?} | null}
event bench.job              the same, each time the card changes
```

The overlay token can read it.

## `!volts`, `!amps`, `!temp`

Anyone in chat, either platform:

```text
viewer: !volts
castwright: @viewer PSU 12.00 V · DMM 3.301 V
```

The rules, in the order they're checked:

- **Only on a bench stream.** The stream's title has to have `BENCH` as a whole word, in
  capitals: `BENCH: iPhone 12 no power` counts, `bench day` and `BENCHMARK night` don't. Each
  platform goes by its own title, or the other's when its own can't be read or isn't set. (On
  engine 0.1.151, with no YouTube title set in Castwright, they can go unanswered in YouTube
  chat for up to the first five minutes of a stream. Set one, or use a newer engine.) Titles are the
  ones the platforms last gave, read again when they're over five minutes old, and at once when
  the booth changes them. It goes by the title, not by whether you're live, so on Twitch they
  answer off air too.
- **One answer per cooldown**, per command, per platform: a `!volts` on Twitch doesn't hold up
  `!amps`, or `!volts` on YouTube. Moderators and the broadcaster skip it.
- **Only on-air readings.** A reading the whitelist keeps off stream is never given; if
  there's nothing left, the reply says there's no live reading.

What each reads, by default:

| Command | Reads |
|---|---|
| `!volts` (`!voltage`) | `psu.voltage`, and `dmm.value` when the DMM's unit is volts |
| `!amps` (`!current`) | `psu.current`, and `dmm.value` when the DMM's unit is amps |
| `!temp` (`!temps`) | every `thermal.*` key, and `dmm.value` when the DMM's on temperature |

While benchhud's meter feed is down (`benchhud.meter` is `false`), its last PSU and DMM values
are stale, so they aren't given.

Engines up to 0.1.144 leave the unit off benchhud's PSU readings and leave its DMM out.

### Thermals

benchhud has no thermal feed, so here's the shape for one: `thermal.<name>`, one key per probe
or spot, set by whatever reads the thermal camera or thermocouple, with the API token.

```json
{"key": "thermal.board", "value": "41.2 °C"}
{"key": "thermal.cpu", "value": 63.5}
```

A string reads as written; a number reads as °C. The name after `thermal.` is the label
(`thermal.pmic_area` → `pmic area 52 °C`). `thermal.*` is on the default whitelist.

### Config

```toml
[bench]
meters = true             # false: the commands never answer
title_keyword = "BENCH"   # whole word, case and all; "" answers on any stream
cooldown_secs = 30        # per command, per platform; at most 3600

[bench.keys]              # what each command reads: keys or prefix.*; still on-air only
volts = ["psu.voltage", "dmm.value"]
amps = ["psu.current", "dmm.value"]
temp = ["thermal.*", "dmm.value"]
```

All optional; those are the defaults. A bad `[bench]` is a warning at start, and the defaults
apply.

Replies go out through the platform's chat plugin (its `chat.send` action), the same way
`!points` answers. No chat plugin for a platform, no replies there.

## "Will it live?"

A prediction on the job on the bench, paid in viewer points, on Twitch and YouTube at the same
time. Not Twitch's own predictions: those spend Twitch channel points and don't exist on
YouTube. Needs `[points] enabled = true` and engine 0.1.107 or later (the overlay, the deck
keys and `predictions:run` need engine 0.1.118 or later, and the
deck keys a Stream Deck plugin newer than 0.1.4). It's been tested in CI only —
not yet in real chat, on stream or on a real deck.

### Running one

From the booth's [Predictions panel](booth.md#predictions), or from the Stream Deck: the
**Prediction** key opens it, and its next press locks it — no more bets. **Resolve prediction**
keys settle it: one set to *Yes wins*, one to *No wins*, one to *Refund every stake*. They're
holds, not taps (1 s by default), because paying out can't be undone. See the
[Stream Deck README](https://github.com/castwright/castwright/tree/main/streamdeck) for what each
key shows.

Or over the API — from a script, say — with a token that has `predictions:run` (the deck's) or
the API token:

```text
predictions.open {question?}                 POST /predictions            predictions:run
predictions.close                            POST /predictions/close      predictions:run
predictions.resolve {outcome: "yes" | "no"}  POST /predictions/resolve    predictions:run
predictions.cancel                           POST /predictions/cancel     predictions:run
predictions.get                              GET /predictions             events:read
event prediction                             after every change           events:read
```

`hello` carries it too, under `predictions` — the same as `predictions.get` gives, or `null`
when points are off on this engine — so a client doesn't need to ask on every connect.

`predictions:run` runs the prediction and nothing else. A deck token for the prediction keys
is `{"id": "deck", "scopes": ["predictions:run", "events:read"]}` — `events:read` so the keys
can see where it stands.

Opening one ties it to the job on the bench right then (`job.id`). From there, **the job
settles it**: that job going **fixed** resolves it `yes` (it lived), going **dead** resolves
it `no`. A prediction opened with nothing on the bench is only settled by hand. Resolve or
cancel it yourself any time.

Chat hears each step on both platforms — opened, bets closed, the result — unless
`announce = false`.

### On stream

`/overlays/predictions?token=<overlay token>` — add it as a browser source. While bets are open
it shows the question, the job's device, the points on yes and no, and how many viewers bet
each way, with the `!bet` line under it. Locked, it says so. Settled, it lights the winning
side (or says every stake went back) for `hold` seconds, then hides. Nothing going, it's
hidden.

| Option | Default | |
|---|---|---|
| `hold` | `15` | Seconds the result stays up, 0–120. |
| `numbers` | `both` | `points`, `percent` (a share of the pot) or `both`. |
| `bettors` | `on` | How many viewers bet each way. |
| `device` | `on` | The job's device under the question. |

It's text only and wears the active theme like the other overlay pages. A theme can set
`--cw-pred-yes` and `--cw-pred-no` for the two bars.

### Betting

```text
viewer: !bet yes 500
castwright: @viewer 500 points on yes. Pot: 1,700.
```

- `!bet yes <points>` or `!bet no <points>`; `all` stakes the whole balance (up to the cap).
  `!bet` on its own says where it stands.
- One side per viewer. Betting again on the same side adds to it, up to `max_bet` in all.
- Bets go in only while it's open. The broadcaster doesn't bet.
- Someone who's [linked](points.md#linking-twitch-and-youtube) their Twitch and YouTube
  accounts bets from the one wallet on either platform, counts as one viewer, and is paid
  there.

### Paying out

**Parimutuel.** The winners split the whole pot in proportion to their stakes — everyone gets
their stake back plus their share of the losing side. Shares are whole points; the few points
rounding leaves go one at a time to the biggest remainders, so the pot is paid out exactly,
never a point more or less.

- **Nobody called it:** nobody bet on the winning side, so every stake goes back.
- **Cancelled:** every stake goes back.

Every point moves through the [ledger](points.md#the-ledger): a `bet` entry per stake, and one
line of `payout` or `refund` entries to settle. That line is keyed to the prediction, so it
pays once — even across a crash or a restart. Bets are rebuilt from the ledger on start;
`stream-events/points/predictions.json` only keeps the question, the job and whether bets
are still open.

### Config

```toml
[bench.prediction]
question = "Will it live?"   # when the call doesn't give one; at most 60 characters
min_bet = 10
max_bet = 10000              # the most one viewer stakes on one prediction
auto_resolve = true          # the job's fixed / dead settles it
announce = true              # say it in chat on both platforms
```

## Whitelist changes

`job.fault` and `thermal.*` are now on the default whitelist. If you set `[data] on_air`
yourself, it replaces the default — add them there if you want them on stream.
