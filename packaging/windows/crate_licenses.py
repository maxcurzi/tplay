"""Prints the licenses of the Rust packages that end up in tplay.exe."""
import json
import pathlib
import subprocess
import sys

sys.stdout.reconfigure(encoding="utf-8")
metadata = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-gnu"]
    )
)
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
# Follow normal dependencies only: build tools and tests don't end up in the program.
used, todo = set(), [metadata["resolve"]["root"]]
while todo:
    package = todo.pop()
    if package not in used:
        used.add(package)
        todo += [d["pkg"] for d in nodes[package]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
used.remove(metadata["resolve"]["root"])

packages = sorted((p for p in metadata["packages"] if p["id"] in used), key=lambda p: p["name"])
texts = {}  # license text -> the packages that come with it
print("tplay.exe contains these Rust packages. Their license texts follow the list.\n")
for package in packages:
    name = f"{package['name']} {package['version']}"
    where = package["repository"] or f"https://crates.io/crates/{package['name']}"
    print(f"{name}: {package['license'] or 'see its license text'}\n    {where}")
    folder = pathlib.Path(package["manifest_path"]).parent
    for file in sorted(folder.iterdir()):
        if file.is_file() and file.name.upper().startswith(("LICEN", "COPYING", "NOTICE", "UNLICENSE")):
            text = file.read_text(encoding="utf-8", errors="replace").replace("\r", "").strip()
            texts.setdefault(text, []).append(name)
for text, names in texts.items():
    print(f"\n{'=' * 80}\n{', '.join(dict.fromkeys(names))}\n{'-' * 80}\n{text}")
