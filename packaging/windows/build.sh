#!/usr/bin/env bash
# Builds tplay-windows-x64.zip: tplay with its own FFmpeg and mpv, for people who
# just want to run it. Run it in the MSYS2 UCRT64 shell, with the packages the
# README lists for building on Windows (section "Prerequisites installation on
# Windows"). The zip ends up in target/windows/. For a release GitHub runs it,
# see .github/workflows/windows-zip.yml.
#
# FFmpeg and mpv are LGPL builds, so that tplay's own MIT license isn't affected.
# Both sites delete old builds (mpv's after 30 days): to update, change the two
# URLs and checksums, and the versions and commits next to them.
set -euo pipefail

FFMPEG_URL=https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-12-23-12-40/ffmpeg-n9.1-56-ge31618adba-win64-lgpl-shared-9.1.zip
FFMPEG_SHA256=34a0ddaa6fb0332271b75da9f5f8cc75a08155990e5be2786678d6719e08a926
FFMPEG_COMMIT=e31618adba
MPV_URL=https://github.com/zhongfly/mpv-winbuild/releases/download/2026-12-23-af4a2cd749/mpv-dev-lgpl-x86_64-20261223-git-af4a2cd749.7z
MPV_SHA256=832335f33d41f659cd246e0497b931c7ce3c315dd6cb76718ba999bedf9c7774
MPV_COMMIT=af4a2cd749

cd "$(dirname "$0")/../.."
root=$PWD
work=$root/target/windows
deps=$work/deps
out=$work/tplay
rm -rf "$out" "$deps" "$work/tplay-windows-x64.zip"
mkdir -p "$out/licenses" "$deps/ffmpeg" "$deps/mpv"

fetch() { # url sha256 file
    curl -sSfL --retry 5 --retry-all-errors -o "$3" "$1"
    echo "$2  $3" | sha256sum -c -
}
fetch "$FFMPEG_URL" "$FFMPEG_SHA256" "$deps/ffmpeg.zip"
fetch "$MPV_URL" "$MPV_SHA256" "$deps/mpv.7z"
bsdtar -xf "$deps/ffmpeg.zip" -C "$deps/ffmpeg" --strip-components=1
bsdtar -xf "$deps/mpv.7z" -C "$deps/mpv"

LIBCLANG_PATH=$(cygpath -m /ucrt64/bin)
FFMPEG_DIR=$(cygpath -m "$deps/ffmpeg")
CARGO_TARGET_DIR=$(cygpath -m "$work/build")
export LIBCLANG_PATH FFMPEG_DIR CARGO_TARGET_DIR
export BINDGEN_EXTRA_CLANG_ARGS="-D__IMMINTRIN_H -D__X86INTRIN_H"
export RUSTFLAGS="-L $(cygpath -m "$deps/mpv") -C target-feature=+crt-static -C strip=symbols"
cargo build --release --locked --bin tplay

cp "$work/build/release/tplay.exe" "$deps/ffmpeg/bin/"*.dll \
    "$deps/ffmpeg/bin/ffmpeg.exe" "$deps/ffmpeg/bin/ffprobe.exe" \
    "$deps/mpv/libmpv-2.dll" "$out/"

# Everything it loads has to be in the folder, or be part of Windows.
missing=$(for file in "$out"/*.exe "$out"/*.dll; do
    objdump -p "$file" | awk '/DLL Name/ {print $3}'
done | sort -u | while read -r dll; do
    [[ -e $out/$dll || -e /c/Windows/System32/$dll || $dll == api-ms-* ]] || echo "$dll"
done)
[[ -z $missing ]] || { echo "missing: $missing" >&2; exit 1; }

version=$("$out/tplay.exe" --version | awk '{print $2}')
sed "s/@VERSION@/$version/" packaging/windows/README.txt | sed 's/$/\r/' > "$out/README.txt"
cp LICENSE "$out/licenses/tplay.txt"
cp "$deps/ffmpeg/LICENSE.txt" "$out/licenses/FFmpeg.txt"
for file in LICENSE.LGPL Copyright; do
    curl -sSfL --retry 5 --retry-all-errors "https://raw.githubusercontent.com/mpv-player/mpv/$MPV_COMMIT/$file" -o "$out/licenses/mpv-$file.txt"
done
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
    echo "mpv (LGPL 2.1 or later, with FFmpeg under LGPL 3.0 inside): libmpv-2.dll"
    echo "  source:       https://github.com/mpv-player/mpv/tree/$MPV_COMMIT"
    echo "  built by:     https://github.com/zhongfly/mpv-winbuild (what goes into it, and how)"
    echo "  downloaded:   $MPV_URL"
    echo
    echo "You may replace the FFmpeg and mpv files with your own builds of the same versions."
    echo "tplay.exe also contains the libmpv2 Rust package (LGPL 2.1); to change that, build"
    echo "tplay from its source with packaging/windows/build.sh."
} | sed 's/$/\r/' > "$out/licenses/SOURCES.txt"

(cd "$work" && /c/Windows/System32/tar.exe -a -cf tplay-windows-x64.zip tplay)
echo "tplay $version: $(du -m "$work/tplay-windows-x64.zip" | cut -f1) MB, sha256 $(sha256sum "$work/tplay-windows-x64.zip" | cut -d' ' -f1)"
