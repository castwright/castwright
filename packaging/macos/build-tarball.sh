#!/usr/bin/env bash
# Join the arm64 and x86_64 engine builds into one universal binary, put GStreamer beside it,
# sign everything, notarize it, and pack it.
#
#   packaging/macos/build-tarball.sh <arm64 castwright-engine> <x86_64 castwright-engine> [dist]
#
# The binaries are `cargo build --release --features media` builds against the official
# GStreamer.framework (install-gstreamer.sh). GST_FRAMEWORK is that framework's version folder
# (default /Library/Frameworks/GStreamer.framework/Versions/1.0); bundle-gstreamer.py copies
# the plugins the engine uses and everything they link into the tarball, relocated (#347).
# The booth's macOS build puts castwright-engine-<ver>-macos-universal.tar.gz inside the app
# (castwright/booth#87).
#
# IDENTITY: a Developer ID Application identity in the keychain, or unset for an ad-hoc
# signature. Browser sources (castwright-browser and CEF) aren't in the macOS bundle yet (#367).
set -euo pipefail

arm=${1:?usage: build-tarball.sh ARM64_BIN X86_64_BIN [dist]}
intel=${2:?usage: build-tarball.sh ARM64_BIN X86_64_BIN [dist]}
dist=${3:-dist}
repo=$(cd "$(dirname "$0")/../.." && pwd)
# The source tree the binaries were built from; a release built by hand checks out the tag
# there and runs these scripts from a newer commit.
src=${CASTWRIGHT_SRC:-$repo}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -1)
name="castwright-engine-$version-macos-universal"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dir="$stage/$name"
mkdir -p "$dir" "$dist"

lipo -create "$arm" "$intel" -output "$dir/castwright-engine"
# Artifacts passed between CI jobs lose the exec bit.
chmod 0755 "$dir/castwright-engine"
lipo -archs "$dir/castwright-engine"
lipo "$dir/castwright-engine" -verify_arch arm64 x86_64
strip -x "$dir/castwright-engine" 2>/dev/null || true
python3 -I "$repo/packaging/macos/bundle-gstreamer.py" "$dir" \
  "${GST_FRAMEWORK:-/Library/Frameworks/GStreamer.framework/Versions/1.0}"

# Inside out: the libraries and plugins, the plugin scanner, then the engine. With a
# Developer ID everything gets the hardened runtime and a timestamp; the engine and the
# scanner get the entitlements (camera, microphone, JIT for ORC).
entitlements="$repo/packaging/macos/engine.entitlements"
sign() {
  if [[ -n "${IDENTITY:-}" ]]; then
    codesign --force --timestamp --options runtime --sign "$IDENTITY" "$@"
  else
    codesign --force --sign - "$@"
  fi
}
libs=()
while IFS= read -r -d '' f; do libs+=("$f"); done < <(find "$dir/lib" -type f -name '*.dylib' -print0)
sign "${libs[@]}"
sign --entitlements "$entitlements" "$dir/libexec/gstreamer-1.0/gst-plugin-scanner"
sign --entitlements "$entitlements" "$dir/castwright-engine"
find "$dir" -type f \( -name '*.dylib' -o -name gst-plugin-scanner -o -name castwright-engine \) -print0 \
  | xargs -0 -n 1 codesign --verify --strict
codesign --verify --strict --verbose=2 "$dir/castwright-engine"
codesign -d --entitlements - "$dir/castwright-engine" 2>/dev/null | grep -q device.camera

# Notarize when there's an App Store Connect API key (APPLE_API_KEY, APPLE_API_ISSUER and
# APPLE_API_KEY_P8, the .p8's text or base64 of it). Loose Mach-O files can't carry a stapled
# ticket, so Gatekeeper looks the ticket up online on first run.
if [[ -n "${IDENTITY:-}" && -n "${APPLE_API_KEY:-}" && -n "${APPLE_API_ISSUER:-}" && -n "${APPLE_API_KEY_P8:-}" ]]; then
  key="$stage/AuthKey.p8"
  (
    umask 077
    case "$APPLE_API_KEY_P8" in
      *"BEGIN PRIVATE KEY"*) printf '%s\n' "$APPLE_API_KEY_P8" > "$key" ;;
      *) printf '%s' "$APPLE_API_KEY_P8" | tr -d ' \r\n' | base64 --decode > "$key" ;;
    esac
  )
  grep -q "BEGIN PRIVATE KEY" "$key" || { echo "APPLE_API_KEY_P8 isn't a .p8 key"; exit 1; }
  auth=(--key "$key" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER")
  ditto -c -k --keepParent "$dir" "$stage/notarize.zip"
  xcrun notarytool submit "$stage/notarize.zip" "${auth[@]}" --wait --timeout 1h \
    --output-format json > "$stage/submit.json" || true
  id=$(plutil -extract id raw "$stage/submit.json" 2>/dev/null || true)
  status=$(plutil -extract status raw "$stage/submit.json" 2>/dev/null || true)
  echo "Notarization ${id:-?}: ${status:-no status}"
  if [[ "$status" != Accepted ]]; then
    cat "$stage/submit.json" || true
    [[ -n "$id" ]] && xcrun notarytool log "$id" "${auth[@]}" || true
    exit 1
  fi
  rm -f "$key" "$stage/notarize.zip"
else
  echo "Not notarized: no Developer ID identity or API key"
fi
cp "$src/LICENSE" "$src/LICENSE-NDI-EXCEPTION.md" "$dir/"
cat > "$dir/README.txt" <<TXT
Castwright engine $version for macOS (universal: Apple silicon and Intel, macOS 15 or later)

The full engine: test patterns, screens, cameras and capture cards, CoreAudio inputs, the
Metal compositor, VideoToolbox H.264/HEVC, RTMP, SRT and recordings. GStreamer is inside
this folder (lib/, libexec/); nothing else needs installing. Keep the folder together.
Browser sources aren't on macOS yet (https://github.com/castwright/castwright/issues/367).

The first camera or microphone source asks for permission, in the name of the app that
started the engine (Terminal, or Castwright Booth). Screen sources need Screen Recording in
System Settings > Privacy & Security.

  sudo mkdir -p /usr/local/lib/castwright
  sudo ditto . /usr/local/lib/castwright
  sudo ln -sf /usr/local/lib/castwright/castwright-engine /usr/local/bin/castwright-engine
  castwright-engine --version
  CASTWRIGHT_CONFIG=~/.config/castwright/castwright.toml castwright-engine

https://github.com/castwright/castwright#install
TXT
tar -czf "$dist/$name.tar.gz" -C "$stage" "$name"
echo "$dist/$name.tar.gz"
