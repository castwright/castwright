#!/bin/bash
# `obs-ab.sh --stop <run dir>` against stand-in processes, Linux only (it reads /proc):
#
#   bash scripts/bench/obs-ab/tests/test-stop.sh
#
# A fake harness, driver, app tree, sampler, watchdog, relisten loop and listener ffmpeg are
# recorded in <run>/pids the way obs-ab.sh records them. --stop must stop every one of them by
# its recorded PID (TERM to the harness and the driver, INT to the listener), and must leave
# alone a live process whose start time doesn't match its record (a reused PID).
set -euo pipefail
[ -r /proc/self/stat ] || { echo "test-stop: needs /proc (Linux); skipped"; exit 0; }

HERE=$(cd "$(dirname "$0")" && pwd)
RUN=$(mktemp -d)
mkdir -p "$RUN/pids" "$RUN/.scratch"
started=()
trap 'kill -KILL "${started[@]}" 2>/dev/null || true; rm -rf "$RUN"' EXIT

start_time() { local st; st=$(cat "/proc/$1/stat"); st=${st##*) }; set -- $st; echo "${20}"; }
reg() { echo "$2 $(start_time "$2")" > "$RUN/pids/$1"; started+=("$2"); }
on_signal() {  # <signal> <marker>: a process that notes the signal it got, then exits
  python3 -c "import signal, sys, time
signal.signal(signal.SIG$1, lambda *a: (open('$2', 'w').write('$1'), sys.exit(0)))
time.sleep(300)" &
}

# the harness: a shell whose TERM trap cleans up after itself
bash -c "trap 'echo cleaned > $RUN/harness.out; exit 143' TERM; sleep 300 & wait \$!" &
reg harness $!
on_signal TERM "$RUN/driver.out"; reg driver $!
setsid bash -c 'sleep 300 & sleep 300 & wait' & reg app $!
sleep 300 & reg sampler $!
on_signal TERM "$RUN/spritewright.out"; reg spritewright $!
bash -c 'sleep 300 | cat' & reg watch $!
bash -c 'while :; do sleep 1; done' & reg listen1 $!
on_signal INT "$RUN/ffmpeg.out"; reg ffmpeg1 $!
# a live process whose record has the wrong start time: --stop must not touch it
sleep 300 & bystander=$!; started+=("$bystander")
echo "$bystander 1" > "$RUN/pids/diskwatch"
sleep 1
app_kids=$(python3 -I -c "import sys; sys.path.insert(0, '$HERE/..'); import abtool; print(' '.join(map(str, abtool.tree($(cut -d' ' -f1 "$RUN/pids/app")))))")

"$HERE/../obs-ab.sh" --stop "$RUN"

fail=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; fail=1; fi; }
gone() { ! kill -0 "$1" 2>/dev/null || [ "$(awk '{print $3}' "/proc/$1/stat" 2>/dev/null)" = Z ]; }
for name in harness driver app sampler spritewright watch listen1 ffmpeg1; do
  check "$name stopped" "gone $(cut -d' ' -f1 "$RUN/pids/$name")"
done
for p in $app_kids; do check "app tree pid $p stopped" "gone $p"; done
check "the harness got TERM and cleaned up" '[ "$(cat "$RUN/harness.out" 2>/dev/null)" = cleaned ]'
check "the driver got TERM" '[ "$(cat "$RUN/driver.out" 2>/dev/null)" = TERM ]'
check "Spritewright got TERM" '[ "$(cat "$RUN/spritewright.out" 2>/dev/null)" = TERM ]'
check "the listener got INT" '[ "$(cat "$RUN/ffmpeg.out" 2>/dev/null)" = INT ]'
check "a reused PID was left alone" "kill -0 $bystander"
check "the scratch folder is gone" '[ ! -d "$RUN/.scratch" ]'
exit $fail
