#!/usr/bin/env bash
# Join the arm64 and x86_64 engine builds into one universal binary, sign it, and pack it.
#
#   packaging/macos/build-tarball.sh <arm64 castwright-engine> <x86_64 castwright-engine> [dist]
#
# IDENTITY: a Developer ID Application identity in the keychain, or unset for an ad-hoc
# signature. The macOS engine has no media plane yet: no GStreamer, no browser-source helper,
# no capture, mixing, encoding or output. It runs the control API, platforms, plugins and the
# overlay pages, so the tarball's name says "control-only" (castwright/castwright#347).
# When the media plane lands, drop "-control-only" from the name: the booth's macOS build
# bundles castwright-engine-<ver>-macos-universal.tar.gz into the app (castwright/booth#87).
set -euo pipefail

arm=${1:?usage: build-tarball.sh ARM64_BIN X86_64_BIN [dist]}
intel=${2:?usage: build-tarball.sh ARM64_BIN X86_64_BIN [dist]}
dist=${3:-dist}
repo=$(cd "$(dirname "$0")/../.." && pwd)
# The source tree the binaries were built from; a release built by hand checks out the tag
# there and runs these scripts from a newer commit.
src=${CASTWRIGHT_SRC:-$repo}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -1)
name="castwright-engine-$version-macos-universal-control-only"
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
if [[ -n "${IDENTITY:-}" ]]; then
  codesign --force --timestamp --options runtime --sign "$IDENTITY" "$dir/castwright-engine"
else
  codesign --force --sign - "$dir/castwright-engine"
fi
codesign --verify --strict --verbose=2 "$dir/castwright-engine"

# Notarize when there's an App Store Connect API key (APPLE_API_KEY, APPLE_API_ISSUER and
# APPLE_API_KEY_P8, the .p8's text or base64 of it). A bare binary can't carry a stapled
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
  ditto -c -k "$dir/castwright-engine" "$stage/notarize.zip"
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
Castwright engine $version for macOS (universal: Apple silicon and Intel)

CONTROL API ONLY. This build can't capture cameras, screens or audio, mix, encode, stream,
record or render browser sources: the media plane (GStreamer, CEF) is Linux-only so far.
It runs the control API, the platform connections (Twitch, YouTube), plugins and the
overlay pages, so a desk or Stream Deck can talk to it. A working macOS engine is
tracked in https://github.com/castwright/castwright/issues/347.

  sudo install -m 0755 castwright-engine /usr/local/bin/
  castwright-engine --version
  CASTWRIGHT_CONFIG=~/.config/castwright/castwright.toml castwright-engine

https://github.com/castwright/castwright#install
TXT
tar -czf "$dist/$name.tar.gz" -C "$stage" "$name"
echo "$dist/$name.tar.gz"
