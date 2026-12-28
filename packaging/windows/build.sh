#!/usr/bin/env bash
# Builds tplay-windows-x64.zip: tplay with its own FFmpeg, for people who just
# want to run it. Run it in the MSYS2 UCRT64 shell, with the packages
# the README lists for building on Windows (section "Prerequisites installation
# on Windows"). The zip ends up in target/windows/. For a release GitHub runs
# it, see .github/workflows/windows-zip.yml.
#
# FFmpeg is an LGPL build, so that tplay's own MIT license isn't affected.
# The site deletes old builds: to update, change the URL and the checksum, and
# the commit next to them.
set -euo pipefail

FFMPEG_URL=https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-12-23-12-40/ffmpeg-n9.1-56-ge31618adba-win64-lgpl-shared-9.1.zip
FFMPEG_SHA256=34a0ddaa6fb0332271b75da9f5f8cc75a08155990e5be2786678d6719e08a926
FFMPEG_COMMIT=e31618adba

cd "$(dirname "$0")/../.."
root=$PWD
work=$root/target/windows
deps=$work/deps
out=$work/tplay
rm -rf "$out" "$deps" "$work/tplay-windows-x64.zip"
mkdir -p "$out/licenses" "$deps/ffmpeg"

fetch() { # url sha256 file
    curl -sSfL --retry 5 --retry-all-errors -o "$3" "$1"
    echo "$2  $3" | sha256sum -c -
}
fetch "$FFMPEG_URL" "$FFMPEG_SHA256" "$deps/ffmpeg.zip"
bsdtar -xf "$deps/ffmpeg.zip" -C "$deps/ffmpeg" --strip-components=1

LIBCLANG_PATH=$(cygpath -m /ucrt64/bin)
FFMPEG_DIR=$(cygpath -m "$deps/ffmpeg")
CARGO_TARGET_DIR=$(cygpath -m "$work/build")
export LIBCLANG_PATH FFMPEG_DIR CARGO_TARGET_DIR
export BINDGEN_EXTRA_CLANG_ARGS="-D__IMMINTRIN_H -D__X86INTRIN_H"
export RUSTFLAGS="-C target-feature=+crt-static -C strip=symbols"
cargo build --release --locked --bin tplay

# (yt-dlp uses the two programs if it has to put picture and sound together.)
cp "$work/build/release/tplay.exe" "$deps/ffmpeg/bin/"*.dll \
    "$deps/ffmpeg/bin/ffmpeg.exe" "$deps/ffmpeg/bin/ffprobe.exe" "$out/"

# Everything it loads has to be in the folder, or be part of Windows.
missing=$(for file in "$out"/*.exe "$out"/*.dll; do
    objdump -p "$file" | awk '/DLL Name/ {print $3}'
done | sort -u | while read -r dll; do
    [[ -e $out/$dll || -e /c/Windows/System32/$dll || $dll == api-ms-* ]] || echo "$dll"
done)
[[ -z $missing ]] || { echo "missing: $missing" >&2; exit 1; }

version=$("$out/tplay.exe" --version | awk '{print $2}')
sed "s/@VERSION@/$version/" packaging/windows/README.txt | sed 's/$/\r/' > "$out/README.txt"
sed 's/$/\r/' packaging/windows/get-youtube.cmd > "$out/get-youtube.cmd"
cp LICENSE "$out/licenses/tplay.txt"
cp "$deps/ffmpeg/LICENSE.txt" "$out/licenses/FFmpeg.txt"
# The LGPL 3.0 is a set of additions to the GPL 3.0, so it needs that text too.
curl -sSfL --retry 5 --retry-all-errors "https://raw.githubusercontent.com/FFmpeg/FFmpeg/$FFMPEG_COMMIT/COPYING.GPLv3" -o "$out/licenses/GPL-3.0-text-for-the-LGPL.txt"
python packaging/windows/crate_licenses.py > "$out/licenses/Rust-packages.txt"
{
    echo "Where to get the source code of what is in this folder"
    echo
    echo "tplay $version (MIT)"
    echo "  https://github.com/maxcurzi/tplay/tree/v$version"
    echo
    echo "FFmpeg (LGPL 3.0 or later): av*.dll, sw*.dll, ffmpeg.exe, ffprobe.exe"
    echo "  source:       https://github.com/FFmpeg/FFmpeg/tree/$FFMPEG_COMMIT"
    echo "  built by:     https://github.com/BtbN/FFmpeg-Builds (what goes into it, and how)"
    echo "  downloaded:   $FFMPEG_URL"
    echo "  configured:   $("$out/ffmpeg.exe" -hide_banner -buildconf | tr -s ' \r\n' ' ')"
    echo
    echo "You may replace the FFmpeg files with your own builds of the same versions."
} | sed 's/$/\r/' > "$out/licenses/SOURCES.txt"

(cd "$work" && /c/Windows/System32/tar.exe -a -cf tplay-windows-x64.zip tplay)
echo "tplay $version: $(du -m "$work/tplay-windows-x64.zip" | cut -f1) MB, sha256 $(sha256sum "$work/tplay-windows-x64.zip" | cut -d' ' -f1)"
