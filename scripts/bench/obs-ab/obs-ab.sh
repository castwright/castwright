#!/bin/bash
# OBS vs Castwright A/B on the bench (castwright/castwright#401). Run it ON the bench:
#
#   ~/obs-ab/obs-ab.sh                    # 2 rounds each, OBS first, 30 s warm-up, 30 s per scene
#   ROUNDS=1 DWELL=10 ~/obs-ab/obs-ab.sh  # a quick smoke run
#   ORDER="castwright obs" ~/obs-ab/obs-ab.sh
#   HOURS=2 FAULTS=1 ~/obs-ab/obs-ab.sh   # the long test: 2 h per app, two destinations, faults
#   HOURS=2 FAULTS=1 ~/obs-ab/obs-ab.sh --dry-run   # print that plan; start nothing
#   ~/obs-ab/obs-ab.sh --stop ~/obs-ab-runs/<stamp>  # stop a run from outside, by its recorded PIDs
#
# Each round runs one app alone with its real bench scenes. It streams to ffmpeg RTMP listeners
# on 127.0.0.1, and the same obs-websocket driver walks both apps through the same scenes. The
# encode is 1080p30 canvas → 720p30 H.264 on VA-API at 4500 kbps for both. Nothing goes on air:
#  - OBS runs from a scratch copy of its config (XDG_CONFIG_HOME). That copy has custom RTMP to
#    loopback and its websocket on $OBS_WS (not 4455). Aitum Multistream is removed, or with two
#    destinations kept with every output rewritten to the second loopback listener.
#  - Castwright runs a scratch copy of bench.toml with only loopback outputs and no relay, plus
#    CASTWRIGHT_PLATFORMS=off and CASTWRIGHT_KEYRING_SERVICE=castwright-test, on its own ports,
#    with an empty plugins folder: the bench's own plugins (Announcewright posts!) never start.
#  - If either config shows Spritewright, each round gets a fresh demo copy of it, on $SW_PORT.
# It refuses to start while OBS or an engine holds 4455/4466. It stops only the processes it
# started, by PID. A kernel-log watchdog stops the app under test on an amdgpu ring timeout or reset.

# A shell started in the background (nohup, setsid, `ssh '… &'`) inherits SIGINT ignored, and
# bash can't trap a signal that was ignored when it started. Re-exec once with INT and TERM at
# their defaults, so the cleanup trap below runs however the harness was started.
if [ -z "${OBS_AB_REEXEC:-}" ]; then
  export OBS_AB_REEXEC=1
  exec python3 -I -c 'import os, signal, sys
signal.signal(signal.SIGINT, signal.SIG_DFL)
signal.signal(signal.SIGTERM, signal.SIG_DFL)
os.execvp("bash", ["bash"] + sys.argv[1:])' "$0" "$@"
fi
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
TOOL="python3 -I $HERE/abtool.py"

die() { echo "obs-ab: $*" >&2; exit 1; }

# Every process the harness starts is recorded in $RUN/pids/<name> as "<pid> <start time>".
# Stopping it, from the trap or from `--stop <run dir>`, goes by those PIDs, never by name or
# pattern, and leaves alone a PID the kernel has since handed to something else.
PIDS=
start_time() {  # <pid>: field 22 of /proc/<pid>/stat; fails for a process that's gone (or a zombie)
  local st
  st=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  st=${st##*) }
  # shellcheck disable=SC2086
  set -- $st
  [ "$1" != Z ] || return 1
  echo "${20}"
}
reg() {  # <name> <pid>
  local t
  t=$(start_time "$2") || return 0
  echo "$2 $t" > "$PIDS/$1"
}
regpid() {  # <name>: the recorded PID, if that process is still the one recorded
  local f="$PIDS/$1" pid t
  [ -n "$PIDS" ] && [ -f "$f" ] || return 1
  read -r pid t < "$f" || return 1
  [ "$(start_time "$pid" 2>/dev/null)" = "$t" ] || return 1
  echo "$pid"
}
signal_reg() {  # <name> <signal>
  local p
  if p=$(regpid "$1"); then kill "-$2" "$p" 2>/dev/null || true; fi
}
wait_gone() {  # <name> <secs>
  for _ in $(seq $(( $2 * 2 ))); do regpid "$1" >/dev/null || return 0; sleep 0.5; done
  return 1
}
stop_tree() {  # stop one PID and everything under it (by parent links): TERM, then KILL after 10 s
  local root=$1 pids
  [ -n "$root" ] && kill -0 "$root" 2>/dev/null || return 0
  pids=$(python3 -I -c "import sys; sys.path.insert(0, '$HERE'); import abtool; print(' '.join(map(str, abtool.tree($root))))")
  # shellcheck disable=SC2086
  kill -TERM $pids 2>/dev/null || true
  for _ in $(seq 20); do kill -0 "$root" 2>/dev/null || break; sleep 0.5; done
  # shellcheck disable=SC2086
  kill -KILL $pids 2>/dev/null || true
}
stop_round() {  # everything the current round started, by recorded PID
  local p
  # The driver first: TERM unwinds it, which lifts a Mevo block and stops the stream.
  signal_reg driver TERM
  wait_gone driver 15 || signal_reg driver KILL
  # The Mevo block next, whatever the driver managed: the camera comes back first.
  if [ -f "$PIDS/mevo" ]; then
    $TOOL mevo-unblock || echo "obs-ab: COULDN'T REMOVE THE MEVO BLOCK: sudo nft delete table inet obs_ab_fault" >&2
  fi
  if p=$(regpid app); then stop_tree "$p"; fi
  signal_reg sampler TERM
  signal_reg chatload TERM  # it clears duplexchat's overlay on the way out
  signal_reg spritewright TERM
  for w in watch diskwatch; do if p=$(regpid $w); then stop_tree "$p"; fi; done
  # Each relisten loop, then its ffmpeg, given a moment to finish its files.
  for d in 1 2; do
    signal_reg "listen$d" TERM
    signal_reg "ffmpeg$d" INT
    wait_gone "ffmpeg$d" 5 || signal_reg "ffmpeg$d" KILL
  done
}

DRY_RUN=${DRY_RUN:-0}
[ "${1:-}" = --dry-run ] && DRY_RUN=1
if [ "${1:-}" = --stop ]; then
  RUN=${2:?usage: obs-ab.sh --stop <run dir>}
  PIDS=$RUN/pids
  [ -d "$PIDS" ] || die "no $PIDS: not a run folder, or the run started nothing"
  if h=$(regpid harness); then
    echo "obs-ab: stopping the harness ($h); it cleans up after itself"
    kill -TERM "$h"
    wait_gone harness 60 || echo "obs-ab: the harness is still running after 60 s; cleaning up around it" >&2
  fi
  stop_round  # whatever's left, by recorded PID
  rm -rf "$RUN/.scratch"
  echo "obs-ab: stopped $RUN"
  exit 0
fi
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
RTMP_PORT2=${RTMP_PORT2:-$((RTMP_PORT + 1))}
OBS_WS=${OBS_WS:-4475}
CW_API=${CW_API:-4496}
CHAT_LOAD=${CHAT_LOAD:-0}  # 1: chat + stream-event load through each round (chatload.py, #471)
NATIVE_OVERLAYS=${NATIVE_OVERLAYS:-0}  # 1: Castwright's alert + poll pages replace the alert browsers (#471)
CW_OBS=${CW_OBS:-4485}
# Spritewright's pages, the same show for both apps: its demo mode is seeded, reads no chat and
# leaves the viewer database alone.
SW_BIN=${SW_BIN:-$HOME/.config/castwright/plugins/spritewright/spritewright}
SW_PORT=${SW_PORT:-3242}
SW_DEMO=${SW_DEMO:-20}           # made-up chatters
# The long test: HOURS (or CYCLES of the scene list) per app, one run per app.
HOURS=${HOURS:-0}
CYCLES=${CYCLES:-0}
LONG=0
if [ "$HOURS" != 0 ] || [ "$CYCLES" != 0 ]; then LONG=1; fi
DESTS=${DESTS:-$([ "$LONG" = 1 ] && echo 2 || echo 1)}
REPEATS=${REPEATS:-1}            # long: decode as it arrives to find repeated frames
SEGMENT=${SEGMENT:-600}          # long + KEEP_VIDEO=1: one recording file per this many seconds
FAULTS=${FAULTS:-0}
FAULT_EVERY=${FAULT_EVERY:-1800}
FAULT_PLAN=${FAULT_PLAN:-}       # e.g. "1800:mevo,3600:browser" (seconds, or "30m")
FAULT_BLOCK=${FAULT_BLOCK:-30}
# The Mevo fault is off unless asked for: a 30 s silent drop of its SRT session locked the real
# camera up on the bench (2026-12-10) and it needed a reset.
MEVO_FAULT=${MEVO_FAULT:-0}
MEVO_SCENE=${MEVO_SCENE:-overhead-camera}
BROWSER_SCENE=${BROWSER_SCENE:-overhead-camera}
AITUM_DELAY=${AITUM_DELAY:-3}
STAMP=$(date +%Y%m%d-%H%M%S)
RUN=${RUN:-$HOME/obs-ab-runs/$STAMP}
SCRATCH=$RUN/.scratch
PW=$(head -c 18 /dev/urandom | base64 | tr -dc A-Za-z0-9)
CW_TOKEN=$(head -c 18 /dev/urandom | base64 | tr -dc A-Za-z0-9)

case "$DESTS" in 1|2) ;; *) die "DESTS is 1 or 2" ;; esac
[ "$FAULTS" = 1 ] && [ "$LONG" != 1 ] && die "FAULTS=1 needs the long test (HOURS or CYCLES)"
PORTS=$RTMP_PORT
[ "$DESTS" = 2 ] && PORTS="$RTMP_PORT,$RTMP_PORT2"
if [ "$LONG" = 1 ]; then
  ROUNDS=1
  NSCENES=$(echo "${SCENES:-x,x,x,x,x,x,x,x,x,x}" | tr ',' '\n' | grep -c .)
  if [ "$HOURS" != 0 ]; then
    DURATION=$(python3 -c "print(int(float('$HOURS') * 3600))")
  else
    DURATION=$((CYCLES * NSCENES * ${DWELL%.*}))
  fi
fi

# Castwright builds side by side: an ORDER entry "castwright-<label>" runs the engine in
# $CW_BIN_<label> (e.g. ORDER="castwright-old castwright-new" CW_BIN_old=… CW_BIN_new=…).
cw_bin_for() {
  case "$1" in
    castwright) echo "$CW_BIN" ;;
    castwright-*) local v="CW_BIN_${1#castwright-}"; echo "${!v:-}" ;;
  esac
}
has_obs() { case " $ORDER " in *" obs "*) return 0 ;; esac; return 1; }
has_cw() { case " $ORDER " in *" castwright"*) return 0 ;; esac; return 1; }

prep_obs() {  # <dst obs-studio dir>
  $TOOL prep-obs "$OBS_CONF" "$1" "rtmp://127.0.0.1:$RTMP_PORT/ab" "$OBS_WS" "$PW" --mevo-from "$CW_CONF" \
    --spritewright "$SW_PORT" ${DEST2_OBS:+--aitum-server "rtmp://127.0.0.1:$RTMP_PORT2/ab" --aitum-key ab2}
}
prep_cw() {  # <dst toml>
  local ov=()
  [ "$NATIVE_OVERLAYS" = 1 ] && ov=(--overlays "$CW_API")
  CW_AB_API_TOKEN="$CW_TOKEN" $TOOL prep-cw "$CW_CONF" "$1" "rtmp://127.0.0.1:$RTMP_PORT/ab" \
    --spritewright "$SW_PORT" ${DEST2_OBS:+--url2 "rtmp://127.0.0.1:$RTMP_PORT2/ab"} ${ov[@]+"${ov[@]}"}
}
DEST2_OBS=
[ "$DESTS" = 2 ] && DEST2_OBS=1

MEVO_ARG=
[ "$FAULTS" = 1 ] && [ "$MEVO_FAULT" = 1 ] && MEVO_ARG=1
schedule() {  # <out.json>
  $TOOL schedule "$DURATION" --every "$FAULT_EVERY" --plan "$FAULT_PLAN" --block "$FAULT_BLOCK" \
    --mevo-scene "$MEVO_SCENE" --browser-scene "$BROWSER_SCENE" ${MEVO_ARG:+--allow-mevo} > "$1"
}

# ---- dry run: the plan, from scratch copies of the configs. No apps, no listeners, no network.
if [ "$DRY_RUN" = 1 ]; then
  for app in $ORDER; do
    case "$app" in obs|castwright*) ;; *) die "unknown app in ORDER: $app" ;; esac
  done
  [ -f "$CW_CONF" ] || die "no Castwright config at $CW_CONF"
  DRY=$(mktemp -d "${TMPDIR:-/tmp}/obs-ab-dry.XXXXXX")
  trap 'rm -rf "$DRY"' EXIT
  args=(--ports "$PORTS" --order "$ORDER" --dests "$DESTS" --port1 "$RTMP_PORT" --port2 "$RTMP_PORT2"
        --rounds "$ROUNDS" --warmup "$WARMUP" --dwell "$DWELL" --keep-video "${KEEP_VIDEO:-0}"
        --repeats "$REPEATS" --segment "$SEGMENT")
  [ -n "$SCENES" ] && args+=(--scenes "$SCENES")
  [ "$HOURS" != 0 ] && args+=(--hours "$HOURS")
  [ "$CYCLES" != 0 ] && args+=(--cycles "$CYCLES")
  if has_obs; then
    [ -d "$OBS_CONF" ] || die "no OBS config at $OBS_CONF"
    prep_obs "$DRY/xdg/obs-studio" >/dev/null
    args+=(--obs "$DRY/xdg/obs-studio")
  fi
  if has_cw; then prep_cw "$DRY/cw.toml"; args+=(--cw "$DRY/cw.toml"); fi
  if [ "$FAULTS" = 1 ]; then
    schedule "$DRY/faults.json"
    args+=(--faults "$DRY/faults.json")
    [ -n "$MEVO_ARG" ] && args+=(--mevo "$($TOOL mevo-addr --no-resolve "$CW_CONF" | tr ' ' ':')")
  fi
  $TOOL plan "${args[@]}"
  for app in $ORDER; do
    case "$app" in castwright*) echo "  $app engine: $(cw_bin_for "$app")" ;; esac
  done
  echo "  results would land in $RUN"
  exit 0
fi

# ---- preflight
for port in 4455 4466 $(echo "$PORTS" | tr ',' ' ') "$OBS_WS" "$CW_API" "$CW_OBS" "$SW_PORT"; do
  if ss -ltn | grep -q "[:.]$port "; then
    die "port $port is taken (OBS or an engine still running?): $(ss -ltnp | grep "[:.]$port " | head -1)"
  fi
done
pgrep -x obs >/dev/null && die "OBS is running; close it first"
command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null || die "needs ffmpeg and ffprobe"
python3 -c 'import websockets' 2>/dev/null || die "needs python3-websockets"
for app in $ORDER; do
  case "$app" in
    obs) ;;
    castwright*) b=$(cw_bin_for "$app"); [ -n "$b" ] && [ -x "$b" ] || die "no engine for $app (${b:-unset})" ;;
    *) die "unknown app in ORDER: $app" ;;
  esac
done
[ -f "$CW_CONF" ] || die "no Castwright config at $CW_CONF"
[ -d "$OBS_CONF" ] || die "no OBS config at $OBS_CONF"
SW_PAGES=$($TOOL spritewright "$OBS_CONF" "$CW_CONF") || die "couldn't read the configs' browser pages"
[ -z "$SW_PAGES" ] || [ -x "$SW_BIN" ] || die "the configs show Spritewright, but there's none at $SW_BIN (set SW_BIN)"
need=$((5 * 1024 * 1024))  # KiB
if [ "$LONG" = 1 ] && [ "${KEEP_VIDEO:-0}" = 1 ]; then  # ~2.2 GB per destination-hour, every app
  need=$((need + DURATION * DESTS * 600 * $(echo "$ORDER" | wc -w)))
fi
avail=$(df --output=avail -k "$HOME" | tail -1)
[ "$avail" -gt "$need" ] || die "under $((need / 1024 / 1024)) GiB free in $HOME"
MEVO=
if [ -n "$MEVO_ARG" ]; then
  command -v nft >/dev/null || [ -x /usr/sbin/nft ] || die "MEVO_FAULT=1 needs nftables (nft)"
  sudo -n true 2>/dev/null || die "MEVO_FAULT=1 needs passwordless sudo (for nft)"
  $TOOL mevo-check || die "a Mevo block from an earlier run is still in place"
  MEVO=$($TOOL mevo-addr "$CW_CONF" | tr ' ' ':') || die "can't find the Mevo's address in $CW_CONF"
fi

# Run under the bench's graphical session: OBS needs the display, both need PipeWire and the portal.
while IFS='=' read -r k v; do
  case "$k" in DISPLAY|WAYLAND_DISPLAY|XDG_RUNTIME_DIR|DBUS_SESSION_BUS_ADDRESS|XAUTHORITY|XDG_SESSION_TYPE|XDG_CURRENT_DESKTOP) export "$k=$v" ;; esac
done < <(systemctl --user show-environment 2>/dev/null)
[ -n "${DISPLAY:-}" ] || die "no DISPLAY in the user session (is the desktop logged in?)"

mkdir -p "$SCRATCH" "$RUN/pids"
chmod 700 "$RUN"
PIDS=$RUN/pids
reg harness $$
[ -n "$MEVO_ARG" ] && touch "$PIDS/mevo"  # --stop lifts the block too
{
  echo "started: $(date -Is)"
  echo "host: $(hostname)  kernel: $(uname -r)"
  echo "obs: $(obs --version 2>/dev/null | head -1)"
  echo "castwright (package): $(dpkg-query -W -f '${Version}' castwright-engine 2>/dev/null || echo none)"
  for app in $ORDER; do case "$app" in castwright*) echo "$app: $(cw_bin_for "$app")" ;; esac; done
  echo "rounds=$ROUNDS warmup=${WARMUP}s dwell=${DWELL}s order=$ORDER"
  if [ "$LONG" = 1 ]; then
    echo "long: ${DURATION}s per app, dests=$DESTS faults=$FAULTS mevo_fault=$MEVO_FAULT repeats=$REPEATS keep_video=${KEEP_VIDEO:-0}"
  fi
  echo "load before: $(cut -d' ' -f1-3 /proc/loadavg)  gpu busy: $(cat /sys/class/drm/card*/device/gpu_busy_percent 2>/dev/null | head -1)%"
  # Each browser page is its own renderer: different pages, different memory (12-18).
  $TOOL pages "$OBS_CONF" "$CW_CONF" || echo "pages: couldn't read the configs"
  [ -n "$SW_PAGES" ] && echo "pages: Spritewright's ($(echo "$SW_PAGES" | paste -sd, | sed 's/,/, /g')) show $("$SW_BIN" -version), demo of $SW_DEMO chatters, fresh each round"
  [ "$NATIVE_OVERLAYS" = 1 ] && echo "pages: castwright's alert browsers become its native alert + poll pages (NATIVE_OVERLAYS=1)"
  echo "other heavy processes:"; ps -eo pcpu,rss,comm --sort=-pcpu | head -8
} > "$RUN/env.txt"
cat "$RUN/env.txt"
if [ "$FAULTS" = 1 ]; then
  schedule "$RUN/faults.json"
  echo "faults: $(cat "$RUN/faults.json")"
fi

APP=
cleanup() {
  stop_round
  rm -rf "$SCRATCH"
  echo "obs-ab: stopped"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
nap() { sleep "$1" & wait $! || true; }  # a sleep the traps can interrupt

wait_port() {  # wait for 127.0.0.1:<port> to listen, up to <secs>
  for _ in $(seq $(( $2 * 2 ))); do
    ss -ltn | grep -qE "[:.]$1 " && return 0
    kill -0 "$APP" 2>/dev/null || return 1
    sleep 0.5
  done
  return 1
}

# ffmpeg's listener takes one connection. Castwright's preflight opens a plain TCP connection
# to check the destination, which uses it up, so listen again after each one. The loop is
# recorded as listen<d>, and each ffmpeg it starts as ffmpeg<d>.
listen() {  # <destination 1|2> <dir> <port> <path>
  local d=$1 dir=$2 url="rtmp://127.0.0.1:$3/$4" out=()
  mkdir -p "$dir"
  local rep=() keep=()
  if [ "$LONG" = 1 ]; then
    # The long test keeps no video unless asked: every packet's timestamp goes to
    # pkts-<n>.txt, and (REPEATS=1) a decode at low priority writes the frames mpdecimate kept
    # to kept-<n>.txt, both as they arrive. conns.log has when each connection's output opened.
    [ "$REPEATS" = 1 ] && rep=(-map 0:v -threads 1 -vf mpdecimate=hi=1:lo=1:frac=0 -fps_mode passthrough
                                -enc_time_base:v demux -c:v wrapped_avframe -flush_packets 1 -f framecrc)
    [ "${KEEP_VIDEO:-0}" = 1 ] && keep=(-map 0 -c copy -f segment -segment_time "$SEGMENT"
                                        -segment_format flv -strftime 1)
  fi
  ( n=0; while :; do
      n=$((n + 1))
      if [ "$LONG" != 1 ]; then
        # Short rounds: record; the largest recording is the stream, analysed after the round.
        out=(-c copy -f flv "$dir/received-$n.flv")
      else
        out=(-map 0:v -c copy -flush_packets 1 -f framecrc "$dir/pkts-$n.txt"
             ${rep[@]+"${rep[@]}" "$dir/kept-$n.txt"}
             ${keep[@]+"${keep[@]}" "$dir/video-$n-%Y%m%d-%H%M%S.flv"})
      fi
      nice -n "$([ "$LONG" = 1 ] && echo 10 || echo 0)" \
        ffmpeg -hide_banner -loglevel warning -listen 1 -i "$url" "${out[@]}" >> "$dir/listener.log" 2>&1 &
      f=$!
      reg "ffmpeg$d" "$f"
      if [ "$LONG" = 1 ]; then
        while kill -0 "$f" 2>/dev/null; do
          if [ -e "$dir/pkts-$n.txt" ]; then echo "$n $(date +%s.%N)" >> "$dir/conns.log"; break; fi
          sleep 0.1
        done
      fi
      wait "$f" || true
      sleep 0.2
    done ) &
  reg "listen$d" $!
}

one_round() {
  local app=$1 r=$2 rd
  if [ "$LONG" = 1 ]; then rd="$RUN/$app-long"; else rd="$RUN/$app-r$r"; fi
  mkdir -p "$rd"
  echo "== $app, $([ "$LONG" = 1 ] && echo "long run, ${DURATION}s" || echo "round $r") ($(date +%T))"

  listen 1 "$rd" "$RTMP_PORT" ab/ab
  [ "$DESTS" = 2 ] && listen 2 "$rd/dest2" "$RTMP_PORT2" ab/ab2
  sleep 1

  if [ -n "$SW_PAGES" ]; then  # before the app, so its pages load first time
    "$SW_BIN" -demo "$SW_DEMO" -addr "127.0.0.1:$SW_PORT" -config "$SCRATCH/spritewright.json" \
      > "$rd/spritewright.log" 2>&1 < /dev/null &
    APP=$!  # wait_port watches it
    reg spritewright "$APP"
    wait_port "$SW_PORT" 10 || { tail -5 "$rd/spritewright.log"; die "Spritewright never opened $SW_PORT"; }
  fi

  local wsport extra=()
  if [ "$app" = obs ]; then
    rm -rf "$SCRATCH/xdg"; mkdir -p "$SCRATCH/xdg"
    prep_obs "$SCRATCH/xdg/obs-studio"
    $TOOL check --obs "$SCRATCH/xdg/obs-studio" --ports "$PORTS"
    [ "$DESTS" = 2 ] && extra+=(--aitum-config "$SCRATCH/xdg/obs-studio/plugin_config/aitum-multistream/config.json")
    XDG_CONFIG_HOME="$SCRATCH/xdg" QT_QPA_PLATFORM=xcb \
      setsid obs --disable-shutdown-check --disable-missing-files-check \
      > "$rd/app.log" 2>&1 < /dev/null &
    APP=$!; wsport=$OBS_WS
  else
    prep_cw "$SCRATCH/cw.toml"
    $TOOL check --cw "$SCRATCH/cw.toml" --ports "$PORTS"
    extra+=(--cw-config "$SCRATCH/cw.toml" --cw-api "$CW_API")
    mkdir -p "$SCRATCH/events" "$SCRATCH/plugins"
    env -u CASTWRIGHT_VA_JPEG -u CASTWRIGHT_VA_DMABUF \
      CASTWRIGHT_CONFIG="$SCRATCH/cw.toml" CASTWRIGHT_BROWSER_HELPER="$CW_HELPER" \
      CASTWRIGHT_SOURCE_VA=off CASTWRIGHT_SRT_VA_DECODE="${CW_SRT_VA_DECODE:-0}" \
      CASTWRIGHT_PLATFORMS=off CASTWRIGHT_KEYRING_SERVICE=castwright-test \
      CASTWRIGHT_BIND="127.0.0.1:$CW_API" CASTWRIGHT_OBS_BIND="127.0.0.1:$CW_OBS" \
      CASTWRIGHT_OBS_PASSWORD_REF=env:CW_AB_OBS_PW CW_AB_OBS_PW="$PW" CW_AB_KEY=ab CW_AB_KEY2=ab2 \
      CASTWRIGHT_API_TOKEN="$CW_TOKEN" \
      CASTWRIGHT_STREAM_EVENTS_DIR="$SCRATCH/events" CASTWRIGHT_PLUGINS_DIR="$SCRATCH/plugins" \
      setsid "$(cw_bin_for "$app")" > "$rd/app.log" 2>&1 < /dev/null &
    APP=$!; wsport=$CW_OBS
  fi
  echo "$APP" > "$rd/app.pid"
  reg app "$APP"

  ( journalctl -k -f -n 0 -o cat 2>/dev/null | while read -r line; do
      lc=${line,,}
      if [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset ]]; then
        echo "WATCHDOG $(date +%T): $line" | tee -a "$rd/watchdog.log"
        kill -TERM "$APP" 2>/dev/null; sleep 5; kill -KILL "$APP" 2>/dev/null; exit 0
      fi
    done ) &
  reg watch $!
  if [ "$LONG" = 1 ]; then  # hours of run: stop before the disk fills, not after
    ( while sleep 60; do
        if [ "$(df --output=avail -k "$RUN" | tail -1)" -lt $((2 * 1024 * 1024)) ]; then
          echo "DISK WATCHDOG $(date +%T): under 2 GiB free" | tee -a "$rd/watchdog.log"
          kill -TERM "$APP" 2>/dev/null; exit 0
        fi
      done ) &
    reg diskwatch $!
  fi

  wait_port "$wsport" 90 || { tail -20 "$rd/app.log"; die "$app never opened its websocket on $wsport"; }
  nap 10  # let sources come up before the clock starts
  $TOOL sample "$APP" "$rd/samples.jsonl" &
  reg sampler $!
  if [ "$CHAT_LOAD" = 1 ]; then
    if [ "$wsport" = "$CW_OBS" ]; then load_api=(--cw-api "$CW_API"); else load_api=(); fi
    CW_AB_API_TOKEN="$CW_TOKEN" python3 -I "$HERE/chatload.py" "$rd" "$APP" ${load_api[@]+"${load_api[@]}"} \
      > "$rd/chatload.log" 2>&1 &
    reg chatload $!
  fi
  if [ "$LONG" = 1 ]; then
    if [ "$HOURS" != 0 ]; then extra+=(--duration "$DURATION"); else extra+=(--cycles "$CYCLES"); fi
    [ "$FAULTS" = 1 ] && extra+=(--faults "$RUN/faults.json" --app-pid "$APP" --app-log "$rd/app.log")
    [ -n "$MEVO_ARG" ] && extra+=(--allow-mevo --mevo "$MEVO")
  fi
  # In the background and waited for, so INT and TERM reach the trap now, not hours from now.
  CW_AB_API_TOKEN="$CW_TOKEN" $TOOL drive "$wsport" "$PW" "$rd/drive.jsonl" --warmup "$WARMUP" --dwell "$DWELL" \
    --dests "$DESTS" --ports "$PORTS" --aitum-delay "$AITUM_DELAY" ${SCENES:+--scenes "$SCENES"} \
    ${extra[@]+"${extra[@]}"} &
  reg driver $!
  wait $! || echo "obs-ab: $app driver failed, see $rd/drive.jsonl" >&2

  nap 2
  stop_round
  nap 1
  if [ "$LONG" != 1 ]; then
    $TOOL received "$rd" || true
    [ -s "$rd/received.json" ] || echo "obs-ab: nothing reached the listener for $app round $r" >&2
    if [ "$DESTS" = 2 ]; then
      $TOOL received "$rd" --sub dest2 || true
      [ -s "$rd/dest2/received.json" ] || echo "obs-ab: nothing reached destination 2 for $app round $r" >&2
    fi
    # The results are in received.json; KEEP_VIDEO=1 keeps the recordings for a second look.
    [ "${KEEP_VIDEO:-0}" = 1 ] || rm -f "$rd"/received-*.flv "$rd"/dest2/received-*.flv
  else
    [ -s "$rd/pkts-1.txt" ] || ls "$rd"/pkts-*.txt >/dev/null 2>&1 || echo "obs-ab: nothing reached the listener for $app" >&2
  fi
  if [ -s "$rd/watchdog.log" ]; then die "watchdog fired during $app ($(head -1 "$rd/watchdog.log")); stopping the A/B"; fi
  nap 15  # let the GPU and CPU settle between apps
}

for r in $(seq "$ROUNDS"); do
  for app in $ORDER; do one_round "$app" "$r"; done
done

$TOOL report "$RUN"
echo "results: $RUN/report.md"
