#!/usr/bin/env bash
# Run a packaged macOS engine for real (#347): a test pattern through the compositor, an
# encoder and a recording, from the bundle's own GStreamer.
#
#   packaging/macos/smoke-test.sh DIR
#
# DIR is the unpacked bundle (castwright-engine, lib/, libexec/). Run it where GStreamer isn't
# installed, or with it moved aside, so a library missing from the bundle shows up here.
# Platforms are off and the keyring service is a test one: nothing goes on air.
set -euo pipefail

dir=$(cd "${1:?usage: smoke-test.sh DIR}" && pwd -P)
bin="$dir/castwright-engine"
work=$(mktemp -d)
pid=
cleanup() {
  if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then kill -KILL "$pid" 2>/dev/null || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

"$bin" --version
mkdir -p "$work/rec"
cat > "$work/castwright.toml" <<'TOML'
schema_version = 1

[canvas]
width = 640
height = 360
fps = 30

[[source]]
id = "bars"
name = "Bars"
kind = "test-pattern"
pattern = "smpte"
width = 640
height = 360
fps = 30

[[source]]
id = "tone"
name = "Tone"
kind = "test-pattern"
pattern = "ball"
width = 320
height = 180
fps = 30

[[scene]]
id = "main"
name = "Main"

  [[scene.items]]
  source = "bars"

  [[scene.items]]
  source = "tone"
  transform = { x = 300.0, y = 160.0, width = 320.0, height = 180.0 }

[[encoder]]
id = "record"
codec = "h264"
width = 640
height = 360
fps = 30
bitrate_kbps = 1500

[[output]]
id = "recording"
name = "Recording"
encoder = "record"
kind = "recording"
TOML
printf 'dir = "%s"\n' "$work/rec" >> "$work/castwright.toml"

port=${SMOKE_PORT:-4467}
api="http://127.0.0.1:$port"
token=smoke-test-token
(
  cd "$work"
  # Plugin loading errors land in the log, where the check below finds them.
  export GST_DEBUG=GST_PLUGIN_LOADING:2
  CASTWRIGHT_CONFIG="$work/castwright.toml" CASTWRIGHT_BIND="127.0.0.1:$port" \
    CASTWRIGHT_OBS_BIND=off CASTWRIGHT_PLATFORMS=off CASTWRIGHT_KEYRING_SERVICE=castwright-test \
    CASTWRIGHT_API_TOKEN="$token" CASTWRIGHT_API_TOKEN_FILE="$work/api-token" \
    CASTWRIGHT_OVERLAY_TOKEN_FILE="$work/overlay-token" CASTWRIGHT_TOKENS_FILE="$work/tokens.toml" \
    HOME="$work" exec "$bin"
) > "$work/engine.log" 2>&1 &
pid=$!

fail() {
  echo "smoke test failed: $*"
  # Which encoder each unit picked and what state it's in: the first thing to look at.
  echo "--- stats"
  curl -sf -H "Authorization: Bearer $token" "$api/stats" || true
  echo
  echo "--- engine log"
  tail -n 200 "$work/engine.log" || true
  exit 1
}
call() { curl -sf -H "Authorization: Bearer $token" "$@"; }

deadline=$((SECONDS + 60))
until curl -sf "$api/health" > /dev/null; do
  kill -0 "$pid" 2>/dev/null || fail "the engine exited"
  ((SECONDS < deadline)) || fail "no /health after 60 s"
  sleep 0.5
done
echo "health: $(curl -sf "$api/health")"

# The compositor has to be producing frames before a recording means anything.
deadline=$((SECONDS + 60))
until call "$api/stats" | grep -q '"frames_rendered":[1-9]'; do
  kill -0 "$pid" 2>/dev/null || fail "the engine exited"
  ((SECONDS < deadline)) || fail "the program renders no frames after 60 s: $(call "$api/stats" || true)"
  sleep 0.5
done

call -X POST -H 'content-type: application/json' -d '{"recording":true}' "$api/record" > /dev/null \
  || fail "couldn't start the recording"
deadline=$((SECONDS + 60))
size=0
while ((SECONDS < deadline)); do
  kill -0 "$pid" 2>/dev/null || fail "the engine exited while recording"
  # The recording itself, not clips/<stream>/clips.json (#729): find's order isn't fixed, and
  # a 28-byte clips.json read first failed 0.1.111's bundle.
  f=$(find "$work/rec" -maxdepth 1 -type f -name 'castwright-*.mkv' -size +0 | head -1)
  if [[ -n "$f" ]]; then
    size=$(stat -f %z "$f")
    ((size > 100000)) && break
  fi
  sleep 0.5
done
call -X POST -H 'content-type: application/json' -d '{"recording":false}' "$api/record" > /dev/null \
  || fail "couldn't stop the recording"
((size > 100000)) || fail "the recording didn't grow past 100 kB in 60 s (${size} bytes)"
echo "recording: $f, $size bytes"
echo "stats: $(call "$api/stats" | head -c 2000)"

kill -INT "$pid"
deadline=$((SECONDS + 20))
while kill -0 "$pid" 2>/dev/null; do
  ((SECONDS < deadline)) || fail "the engine didn't stop within 20 s of SIGINT"
  sleep 0.2
done
wait "$pid" || true
pid=

if grep -iE "failed to load plugin|error loading plugin|Library not loaded|image not found" "$work/engine.log"; then
  fail "a library or plugin didn't load from the bundle"
fi
# GStreamer read only the bundle's plugins, into the engine's own registry.
registry=$(find "$work/Library/Caches/castwright" -name 'gstreamer-registry-*.bin' | head -1)
[[ -n "$registry" ]] || fail "no plugin registry under the engine's cache"
if strings "$registry" | grep -E '^/(opt/homebrew|usr/local|Library/Frameworks)/' | head -3 | grep .; then
  fail "the registry lists plugins from outside the bundle"
fi
strings "$registry" | grep -c "^$dir/lib/gstreamer-1.0/" | sed 's/^/plugins registered from the bundle: /'
echo "smoke test passed"
