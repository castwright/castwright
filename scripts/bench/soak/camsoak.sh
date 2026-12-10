#!/bin/bash
# Run a test engine on the bench's real cameras for a while and watch the GPU
# (castwright/castwright#404). No stream goes out: every [[output]] and [relay] is stripped
# from a copy of bench.toml, platforms are off, the keyring is the test one, and the engine
# listens on a private port with obs-websocket off.
#
#   CW_BIN=~/cw-bins/engine-x ~/camsoak/camsoak.sh [minutes] [-- extra env, e.g. CASTWRIGHT_SRT_VA_DECODE=1]
#
# Stop Aaron's engine first (the cameras take one caller each). A kernel-log watchdog kills the
# test engine on the first amdgpu ring timeout, wedge or reset. Every 30 s it logs the engine's
# decode, gfx and encode ring time from fdinfo, its CPU and its process count.
set -euo pipefail
MIN=${1:-60}; shift || true
[ "${1:-}" = -- ] && shift
EXTRA=("$@")
CW_BIN=${CW_BIN:?set CW_BIN to the engine to test}
CONF_SRC=${CONF_SRC:-$HOME/castwright-import/bench.toml}
HELPER=${HELPER:-/usr/lib/castwright/castwright-browser}
OUT=${OUT:-$HOME/camsoak-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$OUT"
log() { echo "$(date +%T) $*" | tee -a "$OUT/run.log"; }

for port in 4466 4455 4496; do
  if ss -ltn | grep -q "127.0.0.1:$port "; then log "port $port is taken: stop the other engine first"; exit 1; fi
done

python3 -I - "$CONF_SRC" "$OUT/soak.toml" <<'EOF'
import re, sys
text = open(sys.argv[1]).read()
keep = []
for b in re.split(r"(?m)^(?=\[)", text):
    head = b.split("\n", 1)[0].strip()
    if head in ("[[output]]", "[relay]") or head.startswith(("[output.", "[relay.")):
        continue
    keep.append(b)
out = "".join(keep)
assert "[[output]]" not in out and "rtmp://" not in out.lower(), "an output survived the strip"
open(sys.argv[2], "w").write(out)
EOF
faults() { journalctl -k -b --no-pager | grep -ciE "amdgpu.*(timeout|reset|wedged|guilty)" || true; }
before=$(faults)
log "engine $CW_BIN, ${MIN} min, extra env: ${EXTRA[*]:-none}; amdgpu fault lines this boot: $before"

env -u CASTWRIGHT_VA_JPEG -u CASTWRIGHT_VA_DMABUF \
  CASTWRIGHT_CONFIG="$OUT/soak.toml" CASTWRIGHT_BROWSER_HELPER="$HELPER" \
  CASTWRIGHT_SOURCE_VA=off CASTWRIGHT_PLATFORMS=off CASTWRIGHT_KEYRING_SERVICE=castwright-test \
  CASTWRIGHT_BIND=127.0.0.1:4496 CASTWRIGHT_OBS_BIND=off \
  CASTWRIGHT_STREAM_EVENTS_DIR="$OUT/events" "${EXTRA[@]}" \
  setsid "$CW_BIN" > "$OUT/engine.log" 2>&1 < /dev/null &
ENG=$!
log "engine pid $ENG (session $ENG)"

stop_engine() {
  pkill -INT -s "$ENG" 2>/dev/null || true
  for _ in $(seq 20); do pgrep -s "$ENG" > /dev/null || return 0; sleep 1; done
  pkill -KILL -s "$ENG" 2>/dev/null || true
}
( journalctl -k -f -n 0 -o cat 2>/dev/null | while read -r line; do
    lc=${line,,}
    if [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset|guilty ]]; then
      echo "$(date +%T) WATCHDOG: $line" >> "$OUT/run.log"
      pkill -KILL -s "$ENG" 2>/dev/null; exit 0
    fi
  done ) &
WATCH=$!
trap 'pkill -P $WATCH 2>/dev/null || true; kill $WATCH 2>/dev/null || true; stop_engine' EXIT

python3 -I - "$ENG" "$((MIN * 60))" <<'EOF' | tee -a "$OUT/run.log"
import glob, os, re, sys, time
sid, dur = int(sys.argv[1]), int(sys.argv[2])
hz = os.sysconf("SC_CLK_TCK")
def procs():
    out = []
    for d in os.listdir("/proc"):
        if d.isdigit():
            try:
                f = open(f"/proc/{d}/stat").read().rsplit(")", 1)[1].split()
                if int(f[3]) == sid:
                    out.append((int(d), int(f[11]) + int(f[12])))
            except (OSError, IndexError, ValueError):
                pass
    return out
def snap():
    ps = procs(); c = {}
    for p, _ in ps:
        for fd in glob.glob(f"/proc/{p}/fdinfo/*"):
            try:
                kv = dict(re.findall(r"(?m)^(drm-[\w-]+):\s+(\d+)", open(fd).read()))
            except OSError:
                continue
            if "drm-client-id" in kv:
                c[kv["drm-client-id"]] = kv
    s = lambda k: sum(int(v.get(k, 0)) for v in c.values())
    return [s("drm-engine-dec"), s("drm-engine-gfx"), s("drm-engine-enc"), sum(t for _, t in ps), len(ps)]
t0 = time.time(); prev = (snap(), t0)
while time.time() - t0 < dur:
    time.sleep(30)
    if not os.path.exists(f"/proc/{sid}"):
        print("ENGINE GONE", flush=True); break
    cur, t = snap(), time.time(); dt = t - prev[1]; p = prev[0]
    ring = [max(0.0, (cur[i] - p[i]) / 1e9 / dt * 100) for i in range(3)]
    cpu = max(0.0, (cur[3] - p[3]) / hz / dt * 100)
    print(f"{time.strftime('%T')} {t - t0:6.0f}s  dec {ring[0]:5.1f}%  gfx {ring[1]:5.1f}%  enc {ring[2]:4.1f}%  cpu {cpu:5.0f}%  procs {cur[4]}", flush=True)
    prev = (cur, t)
EOF

stop_engine
after=$(faults)
log "amdgpu fault lines after: $after"
log "engine log lines mentioning stall/restart/error: $(grep -ciE 'stall|restart|error' "$OUT/engine.log" || true)"
if grep -qE "WATCHDOG|ENGINE GONE" "$OUT/run.log"; then log "RESULT: FAILED"; exit 1; fi
if [ "$after" = "$before" ]; then log "RESULT: clean"; else log "RESULT: new amdgpu fault lines, check journalctl -k"; fi
