# R19 — stream events: platform APIs, scopes and quota

Spike for castwright/castwright#213, under the Phase 2d epic #212. It checks the Twitch and YouTube APIs the stream-events design relies on, without touching a real channel.

- `src/main.rs`: an EventSub WebSocket client run against the Twitch CLI's mock server. It covers the welcome, subscribing inside the deadline, events, keepalives and `session_reconnect`.
- `run-mock.sh`: starts the mock server (`twitch event websocket start-server -S`), runs the client, triggers events, forces a reconnect, then checks that an unused socket gets closed. Output goes in `results/`.
- `fixtures/`: Twitch payloads recorded from the CLI, and YouTube payloads written from the API reference. #217 and #219 use them as test data.
- `quota.py`: YouTube quota for one stream, by how often the live-chat stream is reopened.
- `src/bin/yt_probe.rs`: the YouTube billing probe (`create`, `opens`, `post`). It runs where the engine's YouTube sign-in lives and never prints it. Results are in `results/youtube-billing.md`.

```bash
brew install twitchdev/twitch/twitch-cli
CARGO_TARGET_DIR=/tmp/r19 cargo build && BIN=/tmp/r19/debug/r19-stream-events ./run-mock.sh
python3 quota.py
```

## Results (2026-12-06, Twitch CLI 1.1.24)

- **Session flow works as documented.** The 12 subscriptions were accepted in 22 ms, each with `cost: 0`, `max_total_cost: 10`. All 10 triggered events arrived once. On `session_reconnect`, the client opened the new URL and got its welcome before closing the old socket. The 3 events after the reconnect arrived, and the subscriptions carried over without subscribing again. Keepalives came every 10 s.
- **The subscribe deadline is real.** A socket that never subscribed was closed at 10.002 s with `4003 connection unused`.
- **Anonymous gifts:** the mock still fills `user_*` with a placeholder (`ananonymousgifter`), while the docs say real anonymous events carry null `user_*` fields. Key off `is_anonymous`, never off whether the user is null.
- **Gift recipients:** each gifted sub also arrives as `channel.subscribe` with `is_gift: true`. Count gifts from `channel.subscription.gift`, and new subs only from `channel.subscribe` where `!is_gift`, or gifts get counted twice.
- **The CLI can't mock** `channel.bits.use`, `channel.chat.*`, or hype train v2. Those fixtures come from the docs.
- **YouTube `streamList` closes on the server after about 10 s** (30 s RPC deadline). Keeping it open really means reopening it with the last `pageToken`. At 5 units per open, every 10 s costs 1,872 units an hour, so a 4-hour stream would use 75 % of the daily quota. See `quota.py` and the write-up on #213.
- **YouTube billing, measured on an unlisted test broadcast:** `streamList` is billed **5 units per open, not per response**. 5 opens, 6 chat posts and 10 list/insert calls came to exactly 155 units on the quota page; per-response billing would have been 175. One open delivered 3 responses as lines arrived. Reopening 25 s later with the page token returned exactly the lines posted in the gap. See `results/youtube-billing.md`.
