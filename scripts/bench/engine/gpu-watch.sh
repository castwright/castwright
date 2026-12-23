#!/bin/bash
# Run the engine under a kernel-log watchdog: stop it when amdgpu reports a fault, and start it
# again when the kernel recovered the ring by itself (castwright/castwright#756).
#
#   gpu-watch.sh /path/to/castwright-engine [args...]
#
# The environment is passed to the engine as it is. Ctrl-C or TERM stops the engine and this script.
#
# It restarts only after a ring timeout that the kernel says it recovered, and at most
# CW_MAX_RESTARTS times in CW_RESTART_WINDOW seconds, so a hang loop can't keep going. Anything
# else ends the script and leaves the engine down: a full GPU reset, a reset that failed or never
# reported back, an engine that exited or crashed without a GPU fault, or one stopped by hand.
# This script never goes live.
set -u
[ $# -ge 1 ] || { echo "usage: $0 ENGINE [ARGS...]"; exit 2; }

MAX_RESTARTS=${CW_MAX_RESTARTS:-2}
WINDOW=${CW_RESTART_WINDOW:-21600}
DELAY=${CW_RESTART_DELAY:-15}        # let the driver and the cameras settle
RECOVER_WAIT=${CW_RECOVER_WAIT:-10}  # how long the kernel gets to report the ring recovered
PORT_WAIT=${CW_PORT_WAIT:-30}
PORTS=${CW_PORTS:-4466 4455}
LOGDIR=${CW_LOGDIR:-$HOME/castwright-stream/logs}
KLOG=${CW_KLOG_CMD:-journalctl -k -f -n 0 -o cat}

mkdir -p "$LOGDIR"
STATE=$(mktemp -d) || exit 1
FAULT=$STATE/fault          # the kernel line that stopped the engine
RECOVERED=$STATE/recovered  # the kernel's word that the ring came back
BAD=$STATE/bad              # a full reset, or one that failed
CHILDREN=$STATE/children    # the engine's processes when the fault hit
ENGINE='' WATCH='' FOLLOW='' STOP=''
RESTARTS=()

say() { echo "WATCHDOG $(date +%T): $*" | tee -a "$LOG"; }

# A desktop notification, since nobody reads the log of an engine they think is running.
tell() {
  say "$2"
  [ -n "${CW_NO_NOTIFY:-}" ] || timeout 3 notify-send -u critical -a Castwright "$1" "$2" 2>/dev/null
}

# A process's start time, so a PID that was reused is never killed.
started() { sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f20; }

# Every descendant of a PID, as "pid:starttime".
tree() {
  local c
  for c in $(pgrep -P "$1"); do
    echo "$c:$(started "$c")"
    tree "$c"
  done
}

# Kill a "pid:starttime" if that process still runs.
kill_entry() {
  local at
  at=$(started "${1%%:*}")
  [ -n "$at" ] && [ "$at" = "${1#*:}" ] && kill -9 "${1%%:*}" 2>/dev/null
}

# Reads the kernel log on fd 3. The first fault stops the engine; later lines say how it ended.
watch_kernel() {
  local line lc entry
  while read -r line <&3; do
    lc=${line,,}
    case $lc in
      *"gpu reset"*|*"reset failed"*|*"recovery failed"*) echo "$line" >> "$BAD" ;;
      *"recovered through reset"*) echo "$line" >> "$RECOVERED" ;;
    esac
    if [ ! -s "$FAULT" ] && [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset ]]; then
      entry=$ENGINE:$(started "$ENGINE")
      tree "$ENGINE" > "$CHILDREN"
      echo "$line" > "$FAULT"
      say "$line"
      say "stopping engine pid $ENGINE"
      kill "$ENGINE" 2>/dev/null
      ( sleep 5; kill_entry "$entry" ) 3<&- &
    fi
  done
  say "the kernel log ended; nothing is watching the GPU"
}

stop_watching() {
  kill "$WATCH" 2>/dev/null; wait "$WATCH" 2>/dev/null
  kill "$FOLLOW" 2>/dev/null
  exec 3<&-
}

# Source hosts that outlived a killed engine still hold the cameras.
clear_children() {
  local e
  while read -r e; do kill_entry "$e" && say "stopped leftover pid ${e%%:*}"; done < "$CHILDREN"
}

ports_busy() {
  local p
  for p in $PORTS; do ss -ltnH "sport = :$p" | grep -q . && { echo "$p"; return 0; }; done
  return 1
}

finish() {
  stop_watching
  rm -f "$FAULT" "$RECOVERED" "$BAD" "$CHILDREN"; rmdir "$STATE"
  echo "engine exited ($1). log: $LOG"
  exit "$1"
}
stay_down() { tell "Castwright engine is down" "$1 Not restarting."; finish 1; }

# A sleep that Ctrl-C or TERM cuts short.
pause() { sleep "$1" & wait $!; }

trap 'STOP=1; [ -n "$ENGINE" ] && kill "$ENGINE" 2>/dev/null' INT TERM

while :; do
  LOG=$LOGDIR/engine-$(date +%Y%m%d-%H%M%S).log
  echo "log:    $LOG"
  : > "$FAULT"; : > "$RECOVERED"; : > "$BAD"; : > "$CHILDREN"
  # shellcheck disable=SC2086 # the command's words
  exec 3< <(exec $KLOG 2>/dev/null)
  FOLLOW=$!
  "$@" > >(tee -a "$LOG") 2>&1 3<&- &
  ENGINE=$!
  watch_kernel &
  WATCH=$!
  # A TERM that landed before ENGINE was set.
  [ -n "$STOP" ] && kill "$ENGINE" 2>/dev/null

  wait "$ENGINE"; CODE=$?
  # The trap ends wait early; the engine may still be shutting down.
  [ -n "$STOP" ] && { wait "$ENGINE"; CODE=$?; }
  while kill -0 "$ENGINE" 2>/dev/null; do wait "$ENGINE"; CODE=$?; done
  ENGINE=''
  [ -n "$STOP" ] && finish "$CODE"

  # An engine that lost its GPU can die before the watchdog reads the kernel's line.
  [ -s "$FAULT" ] || pause 1
  [ -s "$FAULT" ] || finish "$CODE"

  for ((i = 0; i < RECOVER_WAIT; i++)); do
    if [ -s "$RECOVERED" ] || [ -s "$BAD" ] || [ -n "$STOP" ]; then break; fi
    pause 1
  done
  clear_children
  [ -n "$STOP" ] && finish "$CODE"
  [ -s "$BAD" ] && stay_down "GPU fault, and not a plain ring reset ($(head -1 "$BAD"))."
  [ -s "$RECOVERED" ] || stay_down "GPU fault, and the kernel didn't report a recovery in ${RECOVER_WAIT}s."

  now=$(date +%s); keep=()
  for t in "${RESTARTS[@]}"; do [ $((now - t)) -lt "$WINDOW" ] && keep+=("$t"); done
  RESTARTS=("${keep[@]}")
  [ "${#RESTARTS[@]}" -ge "$MAX_RESTARTS" ] &&
    stay_down "GPU fault again after ${#RESTARTS[@]} restarts in $((WINDOW / 60)) min."
  RESTARTS+=("$now")

  pause "$DELAY"
  for ((i = 0; i < PORT_WAIT; i++)); do
    [ -n "$STOP" ] && break
    ports_busy >/dev/null || break
    pause 1
  done
  [ -n "$STOP" ] && finish "$CODE"
  p=$(ports_busy) && stay_down "GPU fault, and port $p is still taken."
  # The driver can fault again while the engine is down.
  [ -s "$BAD" ] && stay_down "The GPU faulted again before the restart."
  tell "Castwright engine restarted" "The GPU hung and recovered. Restart ${#RESTARTS[@]} of $MAX_RESTARTS. If you were live, check your stream."
  stop_watching
done
