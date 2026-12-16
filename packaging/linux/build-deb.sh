#!/usr/bin/env bash
# Build the castwright-engine .deb from a release build (Ubuntu 26.04, amd64).
#
#   cargo build --release --locked -p castwright-engine -p castwright-browser
#   packaging/linux/build-deb.sh [target/release] [dist]
#
# GST_RS_PLUGINS names a directory of gst-plugins-rs plugins Ubuntu doesn't package (RNNoise's
# libgstrsaudiofx.so); they go in /usr/lib/castwright/gstreamer-1.0, where the engine adds
# them to GStreamer's search path. Without it the package builds without them, and noise
# suppression says it isn't installed.
#
# Everything goes in /usr/lib/castwright: the engine, the CEF browser helper and CEF's runtime
# files. The engine looks for castwright-browser next to its own (resolved) path and re-runs
# itself for each source host, and the helper finds libcef.so through its $ORIGIN rpath, so
# /usr/bin/castwright-engine is only a symlink. Library dependencies come from dpkg-shlibdeps;
# GStreamer plugins and the tools the engine runs are listed by hand below.
#
# The package name stays castwright-engine: castwright/booth's .deb depends on it.
set -euo pipefail

release=${1:-target/release}
dist=${2:-dist}
repo=$(cd "$(dirname "$0")/../.." && pwd)
# The source tree the binaries were built from; a release built by hand checks out the tag
# there and runs these scripts from a newer commit.
src=${CASTWRIGHT_SRC:-$repo}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -1)
arch=$(dpkg --print-architecture)
pkg=castwright-engine
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
root="$stage/root"
lib="$root/usr/lib/castwright"

install -d "$lib/locales" "$root/usr/bin" "$root/usr/lib/systemd/user" "$root/usr/share/doc/$pkg" "$root/DEBIAN"
install -m 0755 "$release/castwright-engine" "$release/castwright-browser" "$lib/"
strip --strip-unneeded "$lib/castwright-engine" "$lib/castwright-browser"

# CEF's runtime files, as cef-dll-sys copied them next to the binaries. chrome-sandbox is
# left out: the helper runs CEF with no_sandbox, so it would only be an unused setuid
# candidate.
# cef-dll-sys copies them to OUT_DIR/../../.., which is target/release only with cargo's old
# build layout, so look for CEF's own directory (libcef.so beside locales/) instead.
# CEF_DIR overrides.
cefdir=${CEF_DIR:-}
if [[ -z "$cefdir" ]]; then
  if [[ -f "$release/libcef.so" && -d "$release/locales" ]]; then
    cefdir=$release
  else
    targetdir=$(cd "$release/.." && pwd)
    while IFS= read -r f; do
      d=$(dirname "$f")
      if [[ -d "$d/locales" && -f "$d/icudtl.dat" ]]; then cefdir=$d; break; fi
    done < <(find "$targetdir" -name libcef.so -type f 2>/dev/null)
  fi
fi
[[ -n "$cefdir" ]] || { echo "no CEF runtime (libcef.so beside locales/) under $release/..: build castwright-browser first"; exit 1; }
echo "CEF runtime from $cefdir"
shopt -s nullglob
cef=0
# Whatever this CEF build ships (158 has no libEGL/libGLESv2; others do), minus
# archive.json, which describes the download.
for f in "$cefdir"/*.so "$cefdir"/*.so.* "$cefdir"/*.pak "$cefdir"/*.dat "$cefdir"/*.bin \
  "$cefdir"/vk_swiftshader_icd.json "$cefdir"/chrome_crashpad_handler; do
  [[ -f "$f" ]] || continue
  case $(basename "$f") in libcastwright*) continue ;; esac
  mode=0644
  [[ $(basename "$f") == chrome_crashpad_handler ]] && mode=0755
  install -m "$mode" "$f" "$lib/"
  cef=$((cef + 1))
done
for f in "$cefdir"/locales/*.pak; do install -m 0644 "$f" "$lib/locales/"; done
[[ -f "$lib/libcef.so" ]] || { echo "no libcef.so in $release: build castwright-browser first"; exit 1; }
for need in libcef.so icudtl.dat resources.pak; do
  [[ -f "$lib/$need" ]] || { echo "no $need in $cefdir"; exit 1; }
done
ls -l "$lib"
chmod 0755 "$lib"/*.so*
strip --strip-unneeded "$lib/libcef.so"
echo "CEF runtime: $cef files, $(ls "$lib/locales" | wc -l) locales"

gst_rs=0
if [[ -n "${GST_RS_PLUGINS:-}" ]]; then
  install -d "$lib/gstreamer-1.0"
  for f in "$GST_RS_PLUGINS"/libgst*.so; do
    install -m 0644 "$f" "$lib/gstreamer-1.0/"
    strip --strip-unneeded "$lib/gstreamer-1.0/$(basename "$f")"
    gst_rs=$((gst_rs + 1))
  done
  [[ $gst_rs -gt 0 ]] || { echo "no libgst*.so in GST_RS_PLUGINS=$GST_RS_PLUGINS"; exit 1; }
  echo "gst-plugins-rs: $gst_rs plugins"
else
  echo "GST_RS_PLUGINS isn't set: no RNNoise in this package"
fi

ln -s ../lib/castwright/castwright-engine "$root/usr/bin/castwright-engine"
install -m 0644 "$repo/packaging/linux/castwright-engine.service" "$root/usr/lib/systemd/user/"
# The KWin script that reports window focus to [auto_switch] (#415). Off until turned on in
# System Settings → Window Management → KWin Scripts.
kwin="$root/usr/share/kwin/scripts/castwright-focus"
install -d "$kwin/contents/code"
install -m 0644 "$repo/packaging/linux/kwin/castwright-focus/metadata.json" "$kwin/"
install -m 0644 "$repo/packaging/linux/kwin/castwright-focus/contents/code/main.js" "$kwin/contents/code/"

doc="$root/usr/share/doc/$pkg"
{
  echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
  echo "Upstream-Name: castwright"
  echo "Source: https://github.com/castwright/castwright"
  echo
  echo "Files: *"
  echo "License: AGPL-3.0-or-later, with the NDI additional permission (LICENSE-NDI-EXCEPTION.md)"
  echo
  echo "Files: usr/lib/castwright/libcef.so usr/lib/castwright/*.pak usr/lib/castwright/locales/*"
  echo "License: BSD-3-Clause (Chromium Embedded Framework) and Chromium's third-party licences"
  if [[ $gst_rs -gt 0 ]]; then
    echo
    echo "Files: usr/lib/castwright/gstreamer-1.0/*"
    echo "Source: https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs"
    echo "License: MPL-2.0 (gst-plugins-rs), with RNNoise's model via nnnoiseless (BSD-3-Clause)"
  fi
} > "$doc/copyright"
install -m 0644 "$src/LICENSE" "$doc/LICENSE"
[[ -f "$src/LICENSE-NDI-EXCEPTION.md" ]] && install -m 0644 "$src/LICENSE-NDI-EXCEPTION.md" "$doc/"
for f in "$cefdir"/LICENSE.txt "$cefdir"/CREDITS.html; do
  [[ -f "$f" ]] || continue
  install -m 0644 "$f" "$doc/CEF-$(basename "$f")"
done
[[ -f "$doc/CEF-CREDITS.html" ]] && gzip -9n "$doc/CEF-CREDITS.html"

# Shared-library dependencies of everything ELF in the package. CEF's private libraries
# (libEGL, libGLESv2, swiftshader) ship in the package, so they have no package to name.
work="$stage/shlibs"
mkdir -p "$work/debian"
printf 'Source: castwright\n\nPackage: %s\nArchitecture: any\n' "$pkg" > "$work/debian/control"
elves=()
while IFS= read -r f; do elves+=("$f"); done < <(find "$lib" -type f \( -name '*.so*' -o -perm -u+x \) -exec sh -c 'head -c4 "$1" | grep -q ELF && echo "$1"' _ {} \;)
shlibs=$(cd "$work" && dpkg-shlibdeps -O --ignore-missing-info -l"$lib" "${elves[@]}" 2>"$work/warn" \
  | sed -n 's/^shlibs:Depends=//p')
grep -v "no dependency information found\|binaries to analyze should already be installed\|unused" "$work/warn" >&2 || true
[[ -n "$shlibs" ]] || { echo "dpkg-shlibdeps found no dependencies"; cat "$work/warn"; exit 1; }

# GStreamer plugins the engine builds pipelines from (base/good/bad/ugly/libav; VA is in
# plugins-extra on 26.04), PipeWire capture, Vulkan for the compositor, and the tools it runs:
# pw-dump (audio devices), ping (SRT reachability).
depends="$shlibs, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, gstreamer1.0-plugins-ugly, gstreamer1.0-plugins-extra, gstreamer1.0-libav, gstreamer1.0-pipewire, gstreamer1.0-alsa, libvulkan1, mesa-vulkan-drivers | vulkan-icd, pipewire-bin, iputils-ping"
recommends="v4l-utils, xdg-utils, xdg-desktop-portal"
size=$(du -sk "$root" | cut -f1)
cat > "$root/DEBIAN/control" <<CONTROL
Package: $pkg
Version: $version
Architecture: $arch
Maintainer: Aaron Cupp <mrcupp@mrcupp.com>
Installed-Size: $size
Depends: $depends
Recommends: $recommends
Section: video
Priority: optional
Homepage: https://github.com/castwright/castwright
Description: Castwright streaming engine
 The headless engine behind Castwright, a crash-resilient live streaming and
 production app: sources, scenes, the compositor, encoders and outputs, with an
 HTTP/WebSocket control API and an obs-websocket subset. The booth and other
 clients drive it over the API.
 .
 Includes the CEF browser-source helper. A systemd user unit,
 castwright-engine.service, runs it with ~/.config/castwright/castwright.toml;
 it isn't enabled on install.
CONTROL

mkdir -p "$dist"
out="$dist/${pkg}_${version}_${arch}.deb"
dpkg-deb --root-owner-group -Zxz --build "$root" "$out"
dpkg-deb --info "$out"
echo "$out"
