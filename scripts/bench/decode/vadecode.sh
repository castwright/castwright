#!/bin/bash
# The Mevo's HEVC decoded the way OBS does it (castwright/castwright#404, test plan step 1):
# VA decode on the video-decode ring, the frame copied back to system memory by the decoder,
# and no vapostproc (the gfx-ring pass that hung on 2026-12-09). No engine.
#
#   ~/vadecode/vadecode.sh <clip.ts> [seconds]       # loops the clip for that long (default 30)
#
# A kernel-log watchdog kills the decoder on an amdgpu ring timeout, wedge or reset, and the run
# stops. Every 5 s it logs the decoder's decode-ring and gfx-ring time from fdinfo: decode should
# be busy and gfx near zero.
set -euo pipefail
CLIP=${1:?usage: vadecode.sh <clip.ts> [seconds]}
SECS=${2:-30}
OUT=${OUT:-$HOME/vadecode-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$OUT"
dmesg_before=$(journalctl -k -b --no-pager | grep -ciE "amdgpu.*(timeout|reset|wedged|guilty)" || true)
echo "amdgpu fault lines this boot before the run: $dmesg_before" | tee "$OUT/run.log"

# The decode, as the source host would run it with hw_decode: vah265dec hands over system memory
# itself (bare video/x-raw), videoconvert passes NV12 through. sync=true paces it at the clip's
# real rate, like a live camera. multifilesrc loops the file.
PIPE="multifilesrc location=$CLIP loop=true ! tsdemux ! h265parse ! vah265dec ! video/x-raw ! videoconvert ! video/x-raw,format=NV12 ! fpsdisplaysink video-sink=fakesink text-overlay=false sync=true signal-fps-measurements=false"
GST_DEBUG=vah265dec:3,vapostproc:5 timeout --signal=INT "$SECS" gst-launch-1.0 -q $PIPE > "$OUT/gst.log" 2>&1 &
DEC=$!
echo "decoder pid $DEC, ${SECS}s" | tee -a "$OUT/run.log"

( journalctl -k -f -n 0 -o cat 2>/dev/null | while read -r line; do
    lc=${line,,}
    if [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset|guilty ]]; then
      echo "WATCHDOG $(date +%T): $line" | tee -a "$OUT/run.log"
      pkill -KILL -P "$DEC" 2>/dev/null; kill -KILL "$DEC" 2>/dev/null; exit 0
    fi
  done ) &
WATCH=$!
trap 'pkill -P $WATCH 2>/dev/null || true; kill $WATCH 2>/dev/null || true' EXIT

python3 -I - "$DEC" <<'EOF' | tee -a "$OUT/run.log"
import glob, os, re, sys, time
root = int(sys.argv[1])
def pids():
    out, todo = [], [root]
    while todo:
        p = todo.pop(); out.append(p)
        for d in os.listdir("/proc"):
            if d.isdigit():
                try:
                    if int(open(f"/proc/{d}/stat").read().rsplit(")", 1)[1].split()[1]) == p:
                        todo.append(int(d))
                except OSError:
                    pass
    return out
def eng():
    c = {}
    for p in pids():
        for fd in glob.glob(f"/proc/{p}/fdinfo/*"):
            try:
                kv = dict(re.findall(r"(?m)^(drm-[\w-]+):\s+(\d+)", open(fd).read()))
            except OSError:
                continue
            if "drm-client-id" in kv:
                c[kv["drm-client-id"]] = kv
    s = lambda k: sum(int(v.get(k, 0)) for v in c.values())
    return s("drm-engine-dec"), s("drm-engine-gfx"), s("drm-engine-compute")
prev, t0 = None, time.time()
while os.path.exists(f"/proc/{root}"):
    time.sleep(5)
    cur = eng(); t = time.time()
    if prev:
        dt = t - prev[1]
        d, g, c = ((cur[i] - prev[0][i]) / 1e9 / dt * 100 for i in range(3))
        if not os.path.exists(f"/proc/{root}"):
            break
        print(f"{t - t0:7.0f}s  decode {d:5.1f}%  gfx {g:5.2f}%  compute {c:5.2f}%", flush=True)
    prev = (cur, t)
EOF
wait "$DEC" || true
dmesg_after=$(journalctl -k -b --no-pager | grep -ciE "amdgpu.*(timeout|reset|wedged|guilty)" || true)
grep -m3 -iE "fps|error|warn" "$OUT/gst.log" | tee -a "$OUT/run.log" || true
echo "vapostproc log lines (expect 0): $(grep -c vapostproc "$OUT/gst.log" || true)" | tee -a "$OUT/run.log"
echo "amdgpu fault lines this boot after the run: $dmesg_after" | tee -a "$OUT/run.log"
if [ -s "$OUT/run.log" ] && grep -q WATCHDOG "$OUT/run.log"; then echo "RESULT: GPU FAULT"; exit 1; fi
[ "$dmesg_after" = "$dmesg_before" ] && echo "RESULT: clean" || echo "RESULT: new amdgpu fault lines, check journalctl -k"
