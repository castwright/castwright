#!/usr/bin/env bash
# Run soak.py under a GPU watchdog: on the first amdgpu ring timeout, wedge or GPU reset in the
# kernel log, kill soak.py by its PID and stop. Usage: run.sh <out-dir> [soak.py args...]
set -u
OUT=$1; shift
mkdir -p "$OUT"
if journalctl -k --since "-10min" | grep -qiE 'amdgpu.*(ring .* timeout|wedged|gpu reset)'; then
  echo "amdgpu errors in the last 10 min; not starting"; exit 1
fi
python3 -I "$(dirname "$0")/soak.py" "$@" > "$OUT/soak.jsonl" 2> "$OUT/soak.err" &
S=$!
echo "$S" > "$OUT/soak.pid"
# The watchdog runs in its own process group so it can be stopped as a whole when the soak ends.
setsid bash -c "journalctl -kf -n 0 -o short-precise | grep -m1 -iE 'ring .* timeout|wedged|gpu reset' > '$OUT/watchdog.txt' \
  && { echo 'WATCHDOG: killing soak pid $S' >> '$OUT/watchdog.txt'; kill -9 $S; }" < /dev/null > /dev/null 2>&1 &
W=$!
echo "$W" > "$OUT/watchdog.pgid"
wait "$S"; echo "soak exit $?" >> "$OUT/soak.err"
kill -- -"$W" 2>/dev/null
