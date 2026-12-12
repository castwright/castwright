#!/usr/bin/env bash
# R19: drive the spike client against the Twitch CLI's mock EventSub WebSocket server.
# Needs `twitch` (brew install twitchdev/twitch/twitch-cli). Localhost only.
set -u
PORT=${PORT:-18419}
BIN=${BIN:-target/debug/r19-stream-events}
OUT=${OUT:-results}
mkdir -p "$OUT"
twitch event websocket start-server -S -p "$PORT" > "$OUT/server.log" 2>&1 &
SERVER=$!
trap 'kill $SERVER 2>/dev/null' EXIT
sleep 2
WS="ws://127.0.0.1:$PORT/ws"; API="http://127.0.0.1:$PORT/eventsub/subscriptions"

# 1. Subscribe, receive events, survive a server-initiated reconnect.
"$BIN" "$WS" "$API" 45 > "$OUT/session.jsonl" &
CLIENT=$!
sleep 4
t(){ twitch event trigger "$@" --transport=websocket -p "$PORT" > /dev/null 2>&1 || twitch event trigger "$@" --transport=websocket > /dev/null 2>&1; }
for ev in channel.follow channel.subscribe channel.subscription.gift channel.cheer channel.raid stream.online; do
  twitch event trigger "$ev" --transport=websocket >> "$OUT/trigger.log" 2>&1
done
twitch event trigger channel.subscription.gift -a -C 3 --transport=websocket >> "$OUT/trigger.log" 2>&1
sleep 2
twitch event websocket reconnect -p "$PORT" >> "$OUT/trigger.log" 2>&1 || twitch event websocket reconnect >> "$OUT/trigger.log" 2>&1
sleep 3
for ev in channel.follow channel.cheer stream.offline; do
  twitch event trigger "$ev" --transport=websocket >> "$OUT/trigger.log" 2>&1
done
wait $CLIENT

# 2. Connect and never subscribe: the server should close the socket after ~10 s (4003).
R19_NO_SUBSCRIBE=1 "$BIN" "$WS" "$API" 20 > "$OUT/no-subscribe.jsonl"
