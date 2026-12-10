#!/bin/bash
# OBS vs Castwright A/B on the bench (castwright/castwright#401). Run it ON the bench:
#
#   ~/obs-ab/obs-ab.sh                    # 2 rounds each, OBS first, 30 s warm-up, 30 s per scene
#   ROUNDS=1 DWELL=10 ~/obs-ab/obs-ab.sh  # a quick smoke run
#   ORDER="castwright obs" ~/obs-ab/obs-ab.sh
#
# Each round runs one app alone with its real bench scenes. It streams to an ffmpeg RTMP listener
# on 127.0.0.1, and the same obs-websocket driver walks both apps through the same scenes. The
# encode is 1080p30 canvas → 720p30 H.264 on VA-API at 4500 kbps for both. Nothing goes on air:
#  - OBS runs from a scratch copy of its config (XDG_CONFIG_HOME). That copy has custom RTMP to
#    loopback, its websocket on $OBS_WS (not 4455), and no Aitum Multistream outputs.
#  - Castwright runs a scratch copy of bench.toml with only a loopback output and no relay, plus
#    CASTWRIGHT_PLATFORMS=off and CASTWRIGHT_KEYRING_SERVICE=castwright-test, on its own ports.
# It refuses to start while OBS or an engine holds 4455/4466. It stops only the processes it
# started, by PID. A kernel-log watchdog stops the app under test on an amdgpu ring timeout or reset.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
TOOL="python3 -I $HERE/abtool.py"
ROUNDS=${ROUNDS:-2}
WARMUP=${WARMUP:-30}
DWELL=${DWELL:-30}
ORDER=${ORDER:-"obs castwright"}
SCENES=${SCENES:-}
OBS_CONF=${OBS_CONF:-$HOME/.config/obs-studio}
CW_CONF=${CW_CONF:-$HOME/castwright-import/bench.toml}
CW_BIN=${CW_BIN:-/usr/bin/castwright-engine}
CW_HELPER=${CW_HELPER:-/usr/lib/castwright/castwright-browser}
RTMP_PORT=${RTMP_PORT:-19350}
OBS_WS=${OBS_WS:-4475}
CW_API=${CW_API:-4496}
CW_OBS=${CW_OBS:-4485}
STAMP=$(date +%Y%m%d-%H%M%S)
RUN=${RUN:-$HOME/obs-ab-runs/$STAMP}
SCRATCH=$RUN/.scratch
PW=$(head -c 18 /dev/urandom | base64 | tr -dc A-Za-z0-9)

die() { echo "obs-ab: $*" >&2; exit 1; }

# ---- preflight
for port in 4455 4466 "$RTMP_PORT" "$OBS_WS" "$CW_API" "$CW_OBS"; do
  if ss -ltn | grep -q "[:.]$port "; then
    die "port $port is taken (OBS or an engine still running?): $(ss -ltnp | grep "[:.]$port " | head -1)"
  fi
done
pgrep -x obs >/dev/null && die "OBS is running; close it first"
command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null || die "needs ffmpeg and ffprobe"
python3 -c 'import websockets' 2>/dev/null || die "needs python3-websockets"
# Castwright builds side by side: an ORDER entry "castwright-<label>" runs the engine in
# $CW_BIN_<label> (e.g. ORDER="castwright-old castwright-new" CW_BIN_old=… CW_BIN_new=…).
cw_bin_for() {
  case "$1" in
    castwright) echo "$CW_BIN" ;;
    castwright-*) local v="CW_BIN_${1#castwright-}"; echo "${!v:-}" ;;
  esac
}
for app in $ORDER; do
  case "$app" in
    obs) ;;
    castwright*) b=$(cw_bin_for "$app"); [ -n "$b" ] && [ -x "$b" ] || die "no engine for $app (${b:-unset})" ;;
    *) die "unknown app in ORDER: $app" ;;
  esac
done
[ -f "$CW_CONF" ] || die "no Castwright config at $CW_CONF"
[ -d "$OBS_CONF" ] || die "no OBS config at $OBS_CONF"
avail=$(df --output=avail -k "$HOME" | tail -1)
[ "$avail" -gt $((5 * 1024 * 1024)) ] || die "under 5 GiB free in $HOME"

# Run under the bench's graphical session: OBS needs the display, both need PipeWire and the portal.
while IFS='=' read -r k v; do
  case "$k" in DISPLAY|WAYLAND_DISPLAY|XDG_RUNTIME_DIR|DBUS_SESSION_BUS_ADDRESS|XAUTHORITY|XDG_SESSION_TYPE|XDG_CURRENT_DESKTOP) export "$k=$v" ;; esac
done < <(systemctl --user show-environment 2>/dev/null)
[ -n "${DISPLAY:-}" ] || die "no DISPLAY in the user session (is the desktop logged in?)"

mkdir -p "$SCRATCH"
chmod 700 "$RUN"
{
  echo "started: $(date -Is)"
  echo "host: $(hostname)  kernel: $(uname -r)"
  echo "obs: $(obs --version 2>/dev/null | head -1)"
  echo "castwright (package): $(dpkg-query -W -f '${Version}' castwright-engine 2>/dev/null || echo none)"
  for app in $ORDER; do case "$app" in castwright*) echo "$app: $(cw_bin_for "$app")" ;; esac; done
  echo "rounds=$ROUNDS warmup=${WARMUP}s dwell=${DWELL}s order=$ORDER"
  echo "load before: $(cut -d' ' -f1-3 /proc/loadavg)  gpu busy: $(cat /sys/class/drm/card*/device/gpu_busy_percent 2>/dev/null | head -1)%"
  echo "other heavy processes:"; ps -eo pcpu,rss,comm --sort=-pcpu | head -8
} > "$RUN/env.txt"
cat "$RUN/env.txt"

APP=; LISTEN=; SAMPLER=; WATCH=
stop_tree() {  # stop one PID and everything under it: TERM, then KILL after 10 s
  local root=$1 pids
  [ -n "$root" ] && kill -0 "$root" 2>/dev/null || return 0
  pids=$(python3 -I -c "import sys; sys.path.insert(0, '$HERE'); import abtool; print(' '.join(map(str, abtool.tree($root))))")
  kill -TERM $pids 2>/dev/null || true
  for _ in $(seq 20); do kill -0 "$root" 2>/dev/null || break; sleep 0.5; done
  kill -KILL $pids 2>/dev/null || true
}
cleanup() {
  stop_tree "$APP"; APP=
  [ -n "$SAMPLER" ] && { kill "$SAMPLER" 2>/dev/null || true; }; SAMPLER=
  if [ -n "$LISTEN" ]; then  # stop the relisten loop, then let its ffmpeg finish the file
    kill "$LISTEN" 2>/dev/null || true
    pkill -INT -f "listen 1 -i rtmp://127.0.0.1:$RTMP_PORT/ab/ab" 2>/dev/null || true
    for _ in $(seq 10); do pgrep -f "listen 1 -i rtmp://127.0.0.1:$RTMP_PORT/ab/ab" >/dev/null || break; sleep 0.5; done
    pkill -KILL -f "listen 1 -i rtmp://127.0.0.1:$RTMP_PORT/ab/ab" 2>/dev/null || true
  fi; LISTEN=
  if [ -n "$WATCH" ]; then pkill -P "$WATCH" 2>/dev/null || true; kill "$WATCH" 2>/dev/null || true; fi; WATCH=
}
trap 'cleanup; rm -rf "$SCRATCH"; echo "obs-ab: stopped"' EXIT
trap 'exit 130' INT TERM

wait_port() {  # wait for 127.0.0.1:<port> to listen, up to <secs>
  for _ in $(seq $(( $2 * 2 ))); do
    ss -ltn | grep -qE "[:.]$1 " && return 0
    kill -0 "$APP" 2>/dev/null || return 1
    sleep 0.5
  done
  return 1
}

one_round() {
  local app=$1 r=$2 rd="$RUN/$1-r$2"
  mkdir -p "$rd"
  echo "== $app, round $r ($(date +%T))"

  # ffmpeg's listener takes one connection. Castwright's preflight opens a plain TCP connection
  # to check the destination, which uses it up, so listen again after each one. The largest
  # recording is the stream.
  ( n=0; while :; do
      n=$((n + 1))
      ffmpeg -hide_banner -loglevel warning -listen 1 -i "rtmp://127.0.0.1:$RTMP_PORT/ab/ab" \
        -c copy -f flv "$rd/received-$n.flv" >> "$rd/listener.log" 2>&1 || true
      sleep 0.2
    done ) &
  LISTEN=$!
  sleep 1

  local wsport
  if [ "$app" = obs ]; then
    rm -rf "$SCRATCH/xdg"; mkdir -p "$SCRATCH/xdg"
    $TOOL prep-obs "$OBS_CONF" "$SCRATCH/xdg/obs-studio" "rtmp://127.0.0.1:$RTMP_PORT/ab" "$OBS_WS" "$PW" --mevo-from "$CW_CONF"
    XDG_CONFIG_HOME="$SCRATCH/xdg" QT_QPA_PLATFORM=xcb \
      setsid obs --disable-shutdown-check --disable-missing-files-check \
      > "$rd/app.log" 2>&1 < /dev/null &
    APP=$!; wsport=$OBS_WS
  else
    $TOOL prep-cw "$CW_CONF" "$SCRATCH/cw.toml" "rtmp://127.0.0.1:$RTMP_PORT/ab"
    mkdir -p "$SCRATCH/events"
    env -u CASTWRIGHT_VA_JPEG -u CASTWRIGHT_VA_DMABUF \
      CASTWRIGHT_CONFIG="$SCRATCH/cw.toml" CASTWRIGHT_BROWSER_HELPER="$CW_HELPER" \
      CASTWRIGHT_SOURCE_VA=off CASTWRIGHT_SRT_VA_DECODE="${CW_SRT_VA_DECODE:-1}" \
      CASTWRIGHT_PLATFORMS=off CASTWRIGHT_KEYRING_SERVICE=castwright-test \
      CASTWRIGHT_BIND="127.0.0.1:$CW_API" CASTWRIGHT_OBS_BIND="127.0.0.1:$CW_OBS" \
      CASTWRIGHT_OBS_PASSWORD_REF=env:CW_AB_OBS_PW CW_AB_OBS_PW="$PW" CW_AB_KEY=ab \
      CASTWRIGHT_STREAM_EVENTS_DIR="$SCRATCH/events" \
      setsid "$(cw_bin_for "$app")" > "$rd/app.log" 2>&1 < /dev/null &
    APP=$!; wsport=$CW_OBS
  fi
  echo "$APP" > "$rd/app.pid"

  ( journalctl -k -f -n 0 -o cat 2>/dev/null | while read -r line; do
      lc=${line,,}
      if [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset ]]; then
        echo "WATCHDOG $(date +%T): $line" | tee -a "$rd/watchdog.log"
        kill -TERM "$APP" 2>/dev/null; sleep 5; kill -KILL "$APP" 2>/dev/null; exit 0
      fi
    done ) &
  WATCH=$!

  wait_port "$wsport" 90 || { tail -20 "$rd/app.log"; die "$app never opened its websocket on $wsport"; }
  sleep 10  # let sources come up before the clock starts
  $TOOL sample "$APP" "$rd/samples.jsonl" &
  SAMPLER=$!
  $TOOL drive "$wsport" "$PW" "$rd/drive.jsonl" --warmup "$WARMUP" --dwell "$DWELL" \
    ${SCENES:+--scenes "$SCENES"} || echo "obs-ab: $app driver failed, see $rd/drive.jsonl" >&2

  sleep 2
  cleanup
  sleep 1
  $TOOL received "$rd" || true
  [ -s "$rd/received.json" ] || echo "obs-ab: nothing reached the listener for $app round $r" >&2
  # The results are in received.json; KEEP_VIDEO=1 keeps the recordings for a second look.
  [ "${KEEP_VIDEO:-0}" = 1 ] || rm -f "$rd"/received-*.flv
  if [ -s "$rd/watchdog.log" ]; then die "GPU watchdog fired during $app round $r; stopping the A/B"; fi
  sleep 15  # let the GPU and CPU settle between apps
}

for r in $(seq "$ROUNDS"); do
  for app in $ORDER; do one_round "$app" "$r"; done
done

$TOOL report "$RUN"
echo "results: $RUN/report.md"
