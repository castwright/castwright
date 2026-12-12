# YouTube streamList billing (2026-12-06)

One **unlisted** test broadcast, scheduled and never streamed to. `yt_probe` ran on the bench with the engine's own YouTube sign-in. Ids are left out here.

| Step | Calls | Result |
|---|---|---|
| `create` | `liveBroadcasts.insert` ×1 | `lifeCycleStatus: created`; live chat works before the broadcast goes live |
| `opens 2` (quiet chat) | `liveBroadcasts.list` ×1, `streamList` ×2 | each open held 10.8 s / 10.4 s; 1 empty response with a `nextPageToken` |
| A: 1 open, lines posted at +2/+4/+6 s | `list` ×1, `streamList` ×1, `liveChatMessages.insert` ×3 (+3 `list`) | held 10.6 s, **3 responses** in the one open (pushed as lines arrived); line 3 landed after close |
| B: 2 opens, 25 s apart, 3 lines posted in the gap | `list` ×1, `streamList` ×2, `insert` ×3 (+3 `list`) | open 1 (no token): the 3 earlier lines (backlog); open 2 (with token): **exactly lines 4–6**, nothing missed, no duplicates |

**Quota page (Queries per day), read ~25 min after the last call: 155 units.** It showed 12 for the first ~10 min; the figure lags.

| Billing model | Expected total |
|---|---|
| **5 units per `streamList` open** (5 opens = 25) + 120 for 6 inserts + 10 for `liveBroadcasts.list`/`insert` at 1 each | **155** ✅ |
| 5 units per response (1 + 1 + 3 + 2 + 2 = 9 responses = 45) | 175 |
| `streamList` free | 130 |

So `streamList` is **billed per open**, not per response. A busy chat costs no more than a quiet one. `liveBroadcasts.insert` costs 1 unit, matching the current quota table.
