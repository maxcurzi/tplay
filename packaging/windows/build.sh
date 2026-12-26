#!/usr/bin/env bash
# Builds tplay-windows-x64.zip: a standalone pure-Rust tplay.exe (no FFmpeg
# DLLs needed). Run it in the MSYS2 UCRT64 shell with gcc, rust, and python
# installed. The zip ends up in target/windows/. For a release GitHub runs it,
# see .github/workflows/windows-zip.yml.
set -euo pipefail

cd "$(dirname "$0")/../.."
root=$PWD
work=$root/target/windows
out=$work/tplay
rm -rf "$out" "$work/tplay-windows-x64.zip"
mkdir -p "$out/licenses"

CARGO_TARGET_DIR=$(cygpath -m "$work/build")
export CARGO_TARGET_DIR
export RUSTFLAGS="-C target-feature=+crt-static -C strip=symbols"
cargo build --release --locked --bin tplay

cp "$work/build/release/tplay.exe" "$out/"

# Everything it loads has to be in the folder, or be part of Windows.
missing=$(for file in "$out"/*.exe; do
    objdump -p "$file" | awk '/DLL Name/ {print $3}'
done | sort -u | while read -r dll; do
    [[ -e $out/$dll || -e /c/Windows/System32/$dll || $dll == api-ms-* ]] || echo "$dll"
done)
[[ -z $missing ]] || { echo "missing: $missing" >&2; exit 1; }

version=$("$out/tplay.exe" --version | awk '{print $2}')
sed "s/@VERSION@/$version/" packaging/windows/README.txt | sed 's/$/\r/' > "$out/README.txt"
cp LICENSE "$out/licenses/tplay.txt"
python packaging/windows/crate_licenses.py > "$out/licenses/Rust-packages.txt"
{
    echo "Where to get the source code of what is in this folder"
    echo
    echo "tplay $version (MIT)"
    echo "  https://github.com/maxcurzi/tplay/tree/v$version"
    echo
    echo "Built with the pure-Rust default backend (no FFmpeg DLLs bundled)."
} | sed 's/$/\r/' > "$out/licenses/SOURCES.txt"

(cd "$work" && /c/Windows/System32/tar.exe -a -cf tplay-windows-x64.zip tplay)
echo "tplay $version: $(du -m "$work/tplay-windows-x64.zip" | cut -f1) MB, sha256 $(sha256sum "$work/tplay-windows-x64.zip" | cut -d' ' -f1)"
