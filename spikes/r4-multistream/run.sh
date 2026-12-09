#!/usr/bin/env bash
# R4 failure injection. One encode, four RTMP destinations on loopback ffmpeg listeners:
#   a: listener killed at t=15, back at t=35
#   b: listener stalled (SIGSTOP) at t=40, resumed at t=55
#   c: network dropped (iptables DROP on its port, both directions) at t=60, restored at t=75
#   d: control, never touched
# Usage: run.sh <tee|appsink|inter> <out-dir> [secs=100]
# R4_FAULTS=0: no faults, just print the fan-out process CPU from t=5 to the end.
# Needs passwordless sudo for iptables. Ports 19351-19354.
set -u
MODE=$1 OUT=$2 SECS=${3:-100}
BIN=${R4_BIN:-$(dirname "$0")/target/release/r4-multistream}
mkdir -p "$OUT"; rm -f "$OUT"/*
declare -A PORT=([a]=19351 [b]=19352 [c]=19353 [d]=19354) PG=()
t0=$(date +%s.%N)
ts(){ echo "$(date +%s.%N) $*" >> "$OUT/events.log"; }

listen(){ # name: ffmpeg listener in a loop, in its own process group; logs received frame counts
  local n=$1 p=${PORT[$1]}
  setsid bash -c "while :; do ffmpeg -hide_banner -loglevel error -listen 1 -i rtmp://127.0.0.1:$p/live/r4 \
      -c copy -f null - -progress pipe:1 -stats_period 0.5 2>>'$OUT/rx-$n.err' \
    | while read -r l; do case \$l in frame=*) echo \"\$(date +%s.%N) \${l#frame=}\";; esac; done; \
    echo \"\$(date +%s.%N) reconnect\"; done" >> "$OUT/rx-$n.log" 2>&1 &
  PG[$n]=$!
}
unlisten(){ kill -9 -- -"${PG[$1]}" 2>/dev/null; }
drop(){ sudo -n iptables -I INPUT -i lo -p tcp --dport "${PORT[c]}" -j DROP; sudo -n iptables -I INPUT -i lo -p tcp --sport "${PORT[c]}" -j DROP; }
undrop(){ sudo -n iptables -D INPUT -i lo -p tcp --dport "${PORT[c]}" -j DROP 2>/dev/null; sudo -n iptables -D INPUT -i lo -p tcp --sport "${PORT[c]}" -j DROP 2>/dev/null; }
cleanup(){ undrop; for n in a b c d; do kill -CONT -- -"${PG[$n]}" 2>/dev/null; unlisten "$n"; done; [ -n "${F:-}" ] && kill "$F" 2>/dev/null; }
trap cleanup EXIT

for n in a b c d; do listen $n; done
sleep 1
"$BIN" "$MODE" "$SECS" a=rtmp://127.0.0.1:19351/live/r4 b=rtmp://127.0.0.1:19352/live/r4 \
  c=rtmp://127.0.0.1:19353/live/r4 d=rtmp://127.0.0.1:19354/live/r4 > "$OUT/fanout.jsonl" 2> "$OUT/fanout.err" &
F=$!
ts start
at(){ sleep "$(echo "$1 - ($(date +%s.%N) - $t0)" | bc)"; }
cpu(){ awk '{print $14+$15}' /proc/$F/stat; }
if [ "${R4_FAULTS:-1}" = 0 ]; then # steady state only: CPU of the fan-out process from t=5 to t=SECS-2
  at 5; c0=$(cpu); at $((SECS-2)); c1=$(cpu)
  awk -v a="$c0" -v b="$c1" -v hz="$(getconf CLK_TCK)" -v s=$((SECS-7)) 'BEGIN{printf "cpu_percent %.1f\n", (b-a)/hz/s*100}' | tee "$OUT/cpu.txt"
  wait $F; F=; exit 0
fi
at 15; unlisten a; ts kill a
at 35; listen a; ts relisten a
at 40; kill -STOP -- -"${PG[b]}"; ts stop b
at 55; kill -CONT -- -"${PG[b]}"; ts cont b
at 60; drop; ts drop c
at 75; undrop; ts undrop c
wait $F; F=
ts end
echo "$MODE done: $OUT"
