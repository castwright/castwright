#!/bin/bash
# gpu-watch.sh against a stand-in engine and a file playing the kernel log. Linux only, about
# 15 s: the cases run side by side. Leaves its scratch in $TMPDIR.
#
#   bash scripts/bench/engine/tests/test-gpu-watch.sh
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
W=$HERE/../gpu-watch.sh
T=$(mktemp -d) || exit 1
FAILED=0

# The kernel's lines from the bench, 2026-12-20.
TIMEOUT='amdgpu 0000:05:00.0: ring gfx timeout, signaled seq=374201407, emitted seq=374201409'
OK1='amdgpu 0000:05:00.0: Ring gfx reset succeeded'
OK2='amdgpu 0000:05:00.0: [drm] device wedged, but recovered through reset'
FULL='amdgpu 0000:05:00.0: GPU reset begin!'
NOISE='amdgpu 0000:05:00.0: Fence fallback timer expired on ring sdma0'

cat > "$T/engine" <<'E'
#!/bin/bash
# Logs each start, keeps a child like a source host, and exits 0 on TERM unless told to ignore it.
sleep 300 & c=$!
echo "$c" >> "$D/children"
if [ -n "${DEAF:-}" ]; then trap '' TERM; else trap 'kill $c; exit 0' TERM; fi
echo "$$" >> "$D/starts"
[ -n "${CRASH:-}" ] && { kill $c; exit 7; }
while :; do sleep 0.1; done
E
chmod +x "$T/engine"

begin() { # name [VAR=value...]
  NAME=$1; shift; D=$T/$NAME; mkdir -p "$D"; : > "$D/klog"; : > "$D/starts"
  env D="$D" CW_LOGDIR="$D/logs" CW_KLOG_CMD="tail -n 0 -F $D/klog" CW_PORTS="${PORT:-1}" CW_NO_NOTIFY=1 \
    CW_RESTART_DELAY=1 CW_RECOVER_WAIT=2 CW_PORT_WAIT=1 "$@" setsid "$W" "$T/engine" > "$D/out" 2>&1 &
  PID=$!
}
kernel() { printf '%s\n' "$@" >> "$D/klog"; }
starts() { wc -l < "$D/starts"; }
until_starts() {
  for _ in $(seq 100); do [ "$(starts)" -ge "$1" ] && { sleep 0.5; return; }; sleep 0.1; done
  bad "never reached $1 starts"
}
ended() { # wait up to 15 s for the script; its exit code in CODE
  for _ in $(seq 150); do kill -0 "$PID" 2>/dev/null || { wait "$PID"; CODE=$?; return; }; sleep 0.1; done
  bad "still running"; kill -9 "$PID"; CODE=none
}
bad() { echo "FAIL $NAME: $*"; sed 's/^/     /' "$D/out"; FAILED=1; }
is() { [ "$2" = "$3" ] || bad "$1: got $2, want $3"; }
no_leftovers() {
  local p
  while read -r p; do kill -0 "$p" 2>/dev/null && { bad "child $p left running"; kill -9 "$p"; }; done < "$D/children"
}

t_recovers() {
  begin recovers
  until_starts 1; kernel "$NOISE"; sleep 0.5; is "starts after noise" "$(starts)" 1
  kernel "$TIMEOUT" "$OK1" "$OK2"; until_starts 2
  kernel "$TIMEOUT" "$OK1" "$OK2"; until_starts 3
  kernel "$TIMEOUT" "$OK1" "$OK2"; ended
  is starts "$(starts)" 3; is code "$CODE" 1; no_leftovers
  grep -q "after 2 restarts" "$D/out" || bad "no give-up line"
}

t_window() {
  begin window CW_RESTART_WINDOW=1
  for n in 1 2 3; do until_starts $n; kernel "$TIMEOUT" "$OK2"; done
  until_starts 4; kill -TERM "$PID"; ended; is starts "$(starts)" 4; no_leftovers
}

t_no_recovery() {
  begin no-recovery; until_starts 1; kernel "$TIMEOUT"; ended
  is starts "$(starts)" 1; is code "$CODE" 1; no_leftovers
}

t_full_reset() {
  begin full-reset; until_starts 1; kernel "$TIMEOUT" "$FULL" "$OK2"; ended
  is starts "$(starts)" 1; is code "$CODE" 1; no_leftovers
}

t_crash() {
  begin crash CRASH=1; ended; is starts "$(starts)" 1; is code "$CODE" 7
}

t_stopped_by_hand() {
  begin stopped-by-hand; until_starts 1; kill "$(head -1 "$D/starts")"; ended
  is starts "$(starts)" 1; is code "$CODE" 0; no_leftovers
}

t_term() {
  begin term; until_starts 1; kill -TERM "$PID"; ended
  is starts "$(starts)" 1; is code "$CODE" 0; no_leftovers
}

t_term_in_delay() {
  begin term-in-delay CW_RESTART_DELAY=8
  until_starts 1; kernel "$TIMEOUT" "$OK2"; sleep 1.5; kill -TERM "$PID"; ended
  is starts "$(starts)" 1; no_leftovers
}

t_deaf() {
  begin deaf DEAF=1; until_starts 1; kernel "$TIMEOUT" "$OK2"; until_starts 2
  is starts "$(starts)" 2
  kill -0 "$(head -1 "$D/children")" 2>/dev/null && bad "the killed engine's child still runs"
  kill -9 "$(tail -1 "$D/starts")"; ended; kill "$(tail -1 "$D/children")" 2>/dev/null
}

t_port_taken() {
  python3 -c 'import socket,time; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(); print(s.getsockname()[1],flush=True); time.sleep(30)' > "$T/port" &
  HOLD=$!
  for _ in $(seq 50); do [ -s "$T/port" ] && break; sleep 0.1; done
  PORT=$(cat "$T/port"); begin port-taken; until_starts 1; kernel "$TIMEOUT" "$OK2"; ended
  is starts "$(starts)" 1; is code "$CODE" 1; no_leftovers
  grep -q "still taken" "$D/out" || bad "no port line"
  kill $HOLD
}

PIDS=()
CASES=(recovers window no_recovery full_reset crash stopped_by_hand term term_in_delay deaf port_taken)
for c in "${CASES[@]}"; do ( "t_$c"; exit $FAILED ) & PIDS+=($!); done
for i in "${!CASES[@]}"; do
  if wait "${PIDS[$i]}"; then echo "ok   ${CASES[$i]}"; else echo "FAIL ${CASES[$i]}"; FAILED=1; fi
done
exit $FAILED
