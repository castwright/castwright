# Bench streams

A repair stream has two things viewers keep asking about: what's on the bench, and what the
meters say right now. Castwright reads both off the data channel benchhud already feeds, puts
the job on an overlay, and answers `!volts`, `!amps` and `!temp` in chat on Twitch and
YouTube.

Everything here goes through the on-air whitelist (`[data] on_air`). If a key can't go on a
data-bound source, it can't go on the job card or into a chat reply either.

Needs the engine release after 0.1.104. It's been tested in CI only — not yet on the bench or
in real chat.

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
  platform goes by its own title, or the other's when its own can't be read. Titles are the
  ones the platforms last gave, read again when they're over five minutes old, and at once when
  the booth changes them.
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

## Whitelist changes

`job.fault` and `thermal.*` are now on the default whitelist. If you set `[data] on_air`
yourself, it replaces the default — add them there if you want them on stream.
