#!/bin/bash
# VA H.264 encode cost on the bench, encoder against encoder (castwright/castwright#405).
#
#   ~/encbench/encbench.sh <video file> [start s] [seconds]
#
# Decodes the clip once to raw 720p30 NV12 (on the CPU), then encodes that same input with
# each variant below, as fast as the encoder goes. Per variant it reports:
#  - VCN encode time per frame (amdgpu fdinfo drm-engine-enc of the encoding process),
#  - wall time and speed,
#  - SSIM of the result against the raw input, so a faster setting that looks worse shows.
# VA encode only, the same work the engine does on every stream, under a kernel-log watchdog
# that kills the encoder on an amdgpu ring timeout or reset.
set -euo pipefail
SRC=${1:?usage: encbench.sh <video> [start s] [seconds]}
START=${2:-60}
SECS=${3:-60}
KBPS=${KBPS:-4500}
OUT=${OUT:-$HOME/encbench-$(date +%Y%m%d-%H%M%S)}
DEV=${DEV:-/dev/dri/renderD128}
mkdir -p "$OUT"
RAW=$OUT/in.nv12
W=1280 H=720 FPS=30

echo "decoding ${SECS}s from ${START}s of $SRC to raw NV12 (CPU)"
ffmpeg -hide_banner -loglevel error -ss "$START" -t "$SECS" -i "$SRC" -an \
  -vf "scale=$W:$H,fps=$FPS,format=nv12" -f rawvideo "$RAW"
FRAMES=$(( $(stat -c %s "$RAW") / (W * H * 3 / 2) ))
echo "frames: $FRAMES"

GST_RAW="filesrc location=$RAW ! rawvideoparse width=$W height=$H format=nv12 framerate=$FPS/1"
GOP=$((FPS * 2))
# name | command. Each writes an H.264 elementary stream to $OUT/<name>.h264.
VARIANTS=(
  "gst-castwright|gst-launch-1.0 -q $GST_RAW ! vah264enc bitrate=$KBPS rate-control=cbr key-int-max=$GOP b-frames=0 ! h264parse ! filesink location=@OUT@"
  "gst-ref1|gst-launch-1.0 -q $GST_RAW ! vah264enc bitrate=$KBPS rate-control=cbr key-int-max=$GOP b-frames=0 ref-frames=1 ! h264parse ! filesink location=@OUT@"
  "gst-ref1-tu7|gst-launch-1.0 -q $GST_RAW ! vah264enc bitrate=$KBPS rate-control=cbr key-int-max=$GOP b-frames=0 ref-frames=1 target-usage=7 ! h264parse ! filesink location=@OUT@"
  "gst-ref1-tu1|gst-launch-1.0 -q $GST_RAW ! vah264enc bitrate=$KBPS rate-control=cbr key-int-max=$GOP b-frames=0 ref-frames=1 target-usage=1 ! h264parse ! filesink location=@OUT@"
  "gst-tu7|gst-launch-1.0 -q $GST_RAW ! vah264enc bitrate=$KBPS rate-control=cbr key-int-max=$GOP b-frames=0 target-usage=7 ! h264parse ! filesink location=@OUT@"
  "ffmpeg-obs|ffmpeg -hide_banner -loglevel error -vaapi_device $DEV -f rawvideo -pix_fmt nv12 -s ${W}x${H} -r $FPS -i $RAW -vf hwupload -c:v h264_vaapi -profile:v high -rc_mode CBR -b:v ${KBPS}k -maxrate ${KBPS}k -g $GOP -bf 0 -y -f h264 @OUT@"
)

# Kernel-log watchdog: kill whatever encoder is running on a ring timeout or GPU reset.
CUR=
( journalctl -k -f -n 0 -o cat 2>/dev/null | while read -r line; do
    lc=${line,,}
    if [[ $lc =~ ring\ .*timeout|wedged|gpu\ reset ]]; then
      echo "WATCHDOG $(date +%T): $line" | tee -a "$OUT/watchdog.log"
      pkill -KILL -f "location=$OUT/|$OUT/.*\.h264" 2>/dev/null; exit 0
    fi
  done ) &
WATCH=$!
trap 'pkill -P $WATCH 2>/dev/null || true; kill $WATCH 2>/dev/null || true' EXIT

# Poll a pid's DRM clients' encode time (ns) until it exits; print the last total.
enc_ns() {
  python3 -I - "$1" <<'EOF'
import glob, os, re, sys, time
pid, last = sys.argv[1], {}
while os.path.exists(f"/proc/{pid}"):
    for fd in glob.glob(f"/proc/{pid}/fdinfo/*"):
        try:
            t = open(fd).read()
        except OSError:
            continue
        kv = dict(re.findall(r"(?m)^(drm-[\w-]+):\s+(\d+)", t))
        if "drm-client-id" in kv:
            last[kv["drm-client-id"]] = (int(kv.get("drm-engine-enc", 0)) + int(kv.get("drm-engine-enc_1", 0)),
                                         int(kv.get("drm-engine-gfx", 0)))
    time.sleep(0.05)
print(sum(v[0] for v in last.values()), sum(v[1] for v in last.values()))
EOF
}

printf "%-14s %8s %9s %9s %8s %7s %8s\n" variant frames "enc ms/f" "gfx ms/f" "wall s" "x real" ssim | tee "$OUT/results.txt"
for v in "${VARIANTS[@]}"; do
  name=${v%%|*}; cmd=${v#*|}; out=$OUT/$name.h264
  cmd=${cmd//@OUT@/$out}
  [ -s "$OUT/watchdog.log" ] && { echo "watchdog fired; stopping"; exit 1; }
  sleep 3
  t0=$(date +%s.%N)
  bash -c "$cmd" > "$OUT/$name.log" 2>&1 &
  CUR=$!
  read -r ens gns < <(enc_ns "$CUR")
  wait "$CUR" || echo "$name exited with an error, see $OUT/$name.log"
  t1=$(date +%s.%N)
  n=$(ffprobe -v error -count_packets -select_streams v:0 -show_entries stream=nb_read_packets -of csv=p=0 "$out" 2>/dev/null || echo 0)
  ssim=$(ffmpeg -hide_banner -nostats -i "$out" -f rawvideo -pix_fmt nv12 -s ${W}x${H} -r $FPS -i "$RAW" \
           -lavfi "[0:v][1:v]ssim" -f null - 2>&1 | grep -oE "All:[0-9.]+" | cut -d: -f2 || echo "?")
  python3 -I -c "
n=$n or 1; w=$t1-$t0
print(f'{\"$name\":14} {n:8d} {$ens/1e6/n:9.2f} {$gns/1e6/n:9.2f} {w:8.1f} {n/$FPS/w:7.1f} {\"$ssim\":>8}')" | tee -a "$OUT/results.txt"
done
rm -f "$RAW"
echo "results: $OUT/results.txt (the .h264 files are kept for a look)"
