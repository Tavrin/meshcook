#!/usr/bin/env python3
"""Writes the licence texts of every crate in the program.

    tools/licenses.py [TARGET] > LICENSES.txt

Packages that leave out their own licence have it in tools/licences. Other
crates without a licence file are listed with their licence and address, and
named on the error output.
"""

import json
import pathlib
import subprocess
import sys

NAMES = ("license", "licence", "copying", "notice", "unlicense")

target = sys.argv[1:2]
command = ["cargo", "metadata", "--locked", "--format-version", "1"]
if target:
    command += ["--filter-platform", target[0]]
data = json.loads(subprocess.run(command, check=True, capture_output=True).stdout)
packages = {package["id"]: package for package in data["packages"]}
nodes = {node["id"]: node for node in data["resolve"]["nodes"]}

# What the program is built from, without tests and build scripts.
root = data["resolve"]["root"]
used, pending = set(), [root]
while pending:
    index = pending.pop()
    if index in used:
        continue
    used.add(index)
    for dependency in nodes[index]["deps"]:
        if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
            pending.append(dependency["pkg"])

texts, missing = {}, []
for package in sorted((packages[index] for index in used), key=lambda p: p["name"]):
    name = f"{package['name']} {package['version']}"
    folder = pathlib.Path(package["manifest_path"]).parent
    files = [f for f in folder.iterdir() if f.is_file() and f.name.lower().startswith(NAMES)]
    folders = [f for f in folder.iterdir() if f.is_dir() and f.name.lower().startswith(NAMES)]
    files += [f for inner in folders for f in inner.iterdir() if f.is_file()]
    # The licences of C sources that a crate brings along.
    files += [f for f in folder.glob("*/*") if f.is_file() and f.name.lower().startswith(NAMES)]
    own = pathlib.Path(__file__).parent / "licences" / f"{package['name']}.txt"
    if own.is_file():
        files.append(own)
    files = list(dict.fromkeys(files))
    if not files:
        missing.append(name)
        print(f"{name}: {package['license']}, {package['repository']}\n")
    for file in sorted(files):
        text = file.read_text("utf-8", "replace").replace("\r\n", "\n").strip()
        texts.setdefault(text, []).append(f"{name} ({package['license']})")

for text, names in texts.items():
    print("=" * 78)
    print("\n".join(dict.fromkeys(names)))
    print("=" * 78 + f"\n\n{text}\n")
if missing:
    print("without a licence file: " + ", ".join(missing), file=sys.stderr)
