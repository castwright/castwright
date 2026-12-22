#!/usr/bin/env bash
# Install the official GStreamer.framework (universal) on a macOS CI runner (#347).
#
#   packaging/macos/install-gstreamer.sh [runtime|devel] ...
#
# Downloads the pinned packages into GST_PKG_CACHE (default ~/gst-pkgs; CI caches it), checks
# them against the pinned SHA-256s, and installs them to /Library/Frameworks. "runtime" is the
# libraries, plugins and tools; "devel" adds the headers and pkg-config files a build needs.
set -euo pipefail

version=1.28.9
cache=${GST_PKG_CACHE:-$HOME/gst-pkgs}
mkdir -p "$cache"
for part in "${@:-runtime}"; do
  case "$part" in
    runtime)
      pkg="gstreamer-1.0-$version-universal.pkg"
      sum=05d27c8e9b4374bbcf1788cf1604bb4b1a4bdcbdc13bc37b67d3a225c8aa86a6 ;;
    devel)
      pkg="gstreamer-1.0-devel-$version-universal.pkg"
      sum=54e27ccc9af096f7f12cff32b6111b7f1b867d968cb8888e80719ad46a97c777 ;;
    *) echo "unknown part $part (runtime or devel)"; exit 2 ;;
  esac
  if ! echo "$sum  $cache/$pkg" | shasum -a 256 --check --status 2>/dev/null; then
    # HTTP/1.1 and --retry-all-errors: freedesktop.org's HTTP/2 drops streams mid-download
    # (curl exit 92, PROTOCOL_ERROR), which plain --retry doesn't count as transient. It cost
    # the 0.1.106, 0.1.108 and 0.1.110 macOS packages.
    curl -fsSL --http1.1 --retry 5 --retry-all-errors --retry-delay 10 \
      -o "$cache/$pkg" "https://gstreamer.freedesktop.org/data/pkg/osx/$version/$pkg"
    echo "$sum  $cache/$pkg" | shasum -a 256 --check
  fi
  sudo installer -pkg "$cache/$pkg" -target /
done
fw=/Library/Frameworks/GStreamer.framework/Versions/1.0
"$fw/bin/gst-inspect-1.0" --version
