#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Put GStreamer beside a macOS engine binary, relocated, so the folder runs on any Mac (#347).

    bundle-gstreamer.py DIR [FRAMEWORK]

DIR holds `castwright-engine` (universal). FRAMEWORK is GStreamer.framework's version folder,
/Library/Frameworks/GStreamer.framework/Versions/1.0 by default (the official universal
package from gstreamer.freedesktop.org, so every library already has both slices).

Afterwards DIR has:

    castwright-engine                         rpath @executable_path/lib
    lib/*.dylib                               GStreamer and everything it links, rpath @loader_path
    lib/gstreamer-1.0/libgst*.dylib           the plugins the engine uses, rpath @loader_path/..
    libexec/gstreamer-1.0/gst-plugin-scanner  rpath @loader_path/../../lib

Every reference outside /usr/lib and /System becomes @rpath/<name>, and every old rpath is
dropped, so nothing points back at the framework. That's the layout GStreamer's own
relocation expects (plugins in <libdir>/gstreamer-1.0, the scanner in
<libdir>/../libexec/gstreamer-1.0), and the engine sets GST_PLUGIN_SYSTEM_PATH to it too.
Signing is build-tarball.sh's job: install_name_tool invalidates signatures.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

# The plugins the engine's pipelines name (castwright_media::elements and the pipeline
# builders). A missing one fails the build: it'd fail on a user's Mac instead.
PLUGINS = [
    "coreelements",  # queue, tee, identity, fakesink, filesrc, concat
    "app",  # appsrc, appsink: the compositor and source hosts
    "applemedia",  # avfvideosrc (cameras, screens), vtenc_h264_hw / vtenc_h265_hw
    "osxaudio",  # osxaudiosrc
    "videotestsrc",
    "audiotestsrc",
    "videoconvertscale",  # videoconvert, videoscale
    "videorate",
    "audioconvert",
    "audioresample",
    "audiomixer",
    "volume",
    "level",
    "inter",  # intervideo/interaudio between pipelines
    "imagefreeze",
    "compositor",
    "x264",  # the software H.264 fallback
    "libav",  # avenc_aac, avdec_h264 / avdec_h265, media files
    "audioparsers",  # aacparse
    "videoparsersbad",  # h264parse, h265parse
    "rtmp2",  # rtmp2sink
    "srt",  # srtsrc, srtsink
    "udp",
    "flv",
    "matroska",
    "multifile",  # splitmuxsink, multifilesink
    "mpegtsmux",
    "mpegtsdemux",  # tsdemux
    "isomp4",
    "typefindfunctions",
    "playback",  # decodebin3, uridecodebin3
    "jpeg",
    "jpegformat",  # jpegparse
    "png",  # pngenc: screenshots
]
# Bundled when the framework has them; the engine works without them.
# lame, opus, vorbis and ogg: the radio outputs' encoders (#857).
OPTIONAL_PLUGINS = ["x265", "opus", "audiorate", "autodetect", "lame", "vorbis", "ogg"]

SYSTEM = ("/usr/lib/", "/System/")


def run(*args: str) -> str:
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def is_macho(p: Path) -> bool:
    if p.is_symlink() or not p.is_file():
        return False
    with p.open("rb") as f:
        magic = f.read(4)
    return magic in (
        b"\xca\xfe\xba\xbe",  # universal
        b"\xcf\xfa\xed\xfe",  # 64-bit, little-endian
        b"\xfe\xed\xfa\xcf",
    )


def install_id(p: Path) -> str | None:
    lines = run("otool", "-D", str(p)).splitlines()[1:]
    ids = [line.strip() for line in lines if line.strip() and not line.startswith("(")]
    return ids[0] if ids else None


def deps(p: Path) -> list[str]:
    """Every library a Mach-O loads, over all its slices, without its own id."""
    own = install_id(p)
    out: list[str] = []
    for line in run("otool", "-L", str(p)).splitlines():
        if not line.startswith("\t"):
            continue
        name = re.sub(r" \(compatibility version .*\)$", "", line.strip())
        if name != own and name not in out:
            out.append(name)
    return out


def rpaths(p: Path) -> list[str]:
    out: list[str] = []
    lines = run("otool", "-l", str(p)).splitlines()
    for i, line in enumerate(lines):
        if line.strip() == "cmd LC_RPATH":
            for follow in lines[i + 1 : i + 4]:
                m = re.match(r"\s*path (.*) \(offset \d+\)", follow)
                if m and m.group(1) not in out:
                    out.append(m.group(1))
    return out


def expand(path: str, origin: Path, exe: Path) -> Path:
    return Path(
        path.replace("@loader_path", str(origin.parent)).replace(
            "@executable_path", str(exe.parent)
        )
    )


def resolve(ref: str, origin: Path, exe: Path, fw: Path) -> Path:
    """The file `ref` names, as seen from the original (unbundled) Mach-O at `origin`."""
    if ref.startswith("@rpath/"):
        rest = ref[len("@rpath/") :]
        for rp in rpaths(origin) + [str(fw), str(fw / "lib")]:
            cand = expand(rp, origin, exe) / rest
            if cand.exists():
                return cand.resolve()
        # The framework's own layout, whatever the reference's prefix.
        cand = fw / "lib" / Path(rest).name
        if cand.exists():
            return cand.resolve()
        raise SystemExit(f"{origin}: can't find {ref}")
    if ref.startswith(("@loader_path/", "@executable_path/")):
        cand = expand(ref, origin, exe)
        if cand.exists():
            return cand.resolve()
        raise SystemExit(f"{origin}: can't find {ref}")
    cand = Path(ref)
    if cand.exists():
        return cand.resolve()
    raise SystemExit(f"{origin}: can't find {ref}")


def main() -> None:
    if len(sys.argv) not in (2, 3):
        raise SystemExit(__doc__)
    out = Path(sys.argv[1]).resolve()
    fw = Path(
        sys.argv[2] if len(sys.argv) == 3 else "/Library/Frameworks/GStreamer.framework/Versions/1.0"
    ).resolve()
    engine = out / "castwright-engine"
    lib = out / "lib"
    plugdir = lib / "gstreamer-1.0"
    libexec = out / "libexec" / "gstreamer-1.0"
    for d in (plugdir, libexec):
        d.mkdir(parents=True, exist_ok=True)

    # (bundled file, the original it came from: references resolve against the original).
    todo: list[tuple[Path, Path]] = [(engine, engine)]
    for name in PLUGINS + OPTIONAL_PLUGINS:
        src = fw / "lib" / "gstreamer-1.0" / f"libgst{name}.dylib"
        if not src.exists():
            if name in OPTIONAL_PLUGINS:
                print(f"optional plugin {name} isn't in the framework; skipped")
                continue
            raise SystemExit(f"plugin {name} isn't in {fw}")
        dst = plugdir / src.name
        shutil.copy2(src, dst)
        todo.append((dst, src))
    scanner_src = fw / "libexec" / "gstreamer-1.0" / "gst-plugin-scanner"
    scanner = libexec / "gst-plugin-scanner"
    shutil.copy2(scanner_src, scanner)
    todo.append((scanner, scanner_src))

    by_real: dict[Path, str] = {}  # an original library -> its name in lib/
    rewrites: dict[Path, dict[str, str]] = {}
    seen: set[Path] = set()
    while todo:
        dst, src = todo.pop()
        if dst in seen:
            continue
        seen.add(dst)
        changes: dict[str, str] = {}
        for ref in deps(dst):
            if ref.startswith(SYSTEM):
                continue
            real = resolve(ref, src, engine if dst == engine else src, fw)
            name = by_real.get(real)
            if name is None:
                name = Path(ref).name
                if (lib / name).exists() and real not in by_real:
                    raise SystemExit(f"two different libraries are called {name}")
                by_real[real] = name
                shutil.copy2(real, lib / name)
                os.chmod(lib / name, 0o755)
                todo.append((lib / name, real))
            changes[ref] = f"@rpath/{name}"
        rewrites[dst] = changes

    for p, changes in rewrites.items():
        args: list[str] = []
        for old, new in changes.items():
            if old != new:
                args += ["-change", old, new]
        if p.parent == lib or p.parent == plugdir:
            args += ["-id", f"@rpath/{p.name}"]
        if args:
            run("install_name_tool", *args, str(p))
        for rp in rpaths(p):
            # A path can appear once per slice; drop it until it's gone.
            while rp in rpaths(p):
                run("install_name_tool", "-delete_rpath", rp, str(p))
        if p == engine:
            rp = "@executable_path/lib"
        elif p.parent == lib:
            rp = "@loader_path"
        elif p.parent == plugdir:
            rp = "@loader_path/.."
        else:
            rp = "@loader_path/../../lib"
        run("install_name_tool", "-add_rpath", rp, str(p))

    # Check: everything loads from the bundle or the OS, and has both slices.
    bad: list[str] = []
    for p in sorted(rewrites):
        for ref in deps(p):
            if ref.startswith(SYSTEM):
                continue
            if not ref.startswith("@rpath/") or not (lib / ref[len("@rpath/") :]).exists():
                bad.append(f"{p.relative_to(out)} -> {ref}")
        archs = run("lipo", "-archs", str(p)).split()
        if not {"arm64", "x86_64"} <= set(archs):
            bad.append(f"{p.relative_to(out)} has only {' '.join(archs)}")
    if bad:
        raise SystemExit("bundle check failed:\n  " + "\n  ".join(bad))
    libs = len([p for p in lib.iterdir() if is_macho(p)])
    plugins = len([p for p in plugdir.iterdir() if is_macho(p)])
    print(f"bundled {plugins} plugins and {libs} libraries from {fw}")


if __name__ == "__main__":
    main()
