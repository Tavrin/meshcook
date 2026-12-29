#!/usr/bin/env python3
"""Compares meshcook with gltfpack and glTF-Transform on the same models.

    tools/compare.py --meshcook PROGRAM --gltfpack PROGRAM [--gltf-transform PROGRAM]
                     [--ratio 0.3] [--error 0.05] [--out FOLDER] MODEL.glb...

Every tool is asked for the same share of the triangles, with the same limit
for the error of a mesh, for meshopt compression, and for joined and instanced
meshes. All other settings are the defaults. The fastest of three runs counts.
Distances are measured from the output files, at points spread over both
surfaces, and do not come from the reports of the tools. Prints a Markdown
table. Needs Python 3.9 and nothing else.
"""

import argparse
import json
import pathlib
import subprocess
import sys
import tempfile
import time


def run(command, repeat=1):
    best = float("inf")
    for _ in range(repeat):
        start = time.perf_counter()
        done = subprocess.run(command, capture_output=True, text=True)
        best = min(best, time.perf_counter() - start)
        if done.returncode:
            return None, (done.stderr or done.stdout).strip().splitlines()[-1:]
    return best, done.stdout


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("models", nargs="+", type=pathlib.Path)
    parser.add_argument("--meshcook", required=True)
    parser.add_argument("--gltfpack")
    parser.add_argument("--gltf-transform")
    parser.add_argument("--ratio", type=float, default=0.3)
    parser.add_argument("--error", type=float, default=0.05)
    parser.add_argument("--out", type=pathlib.Path)
    options = parser.parse_args()
    ratio, error = str(options.ratio), str(options.error)
    kept = options.out or pathlib.Path(tempfile.mkdtemp(prefix="compare-"))
    kept.mkdir(parents=True, exist_ok=True)

    def tools(source, target):
        cook = [options.meshcook, "optimize", source, target, "--ratio", ratio]
        cook += ["--max-error", error, "--drop-unused", "--compress", "--join", "--instance"]
        yield "meshcook", cook
        if options.gltfpack:
            yield "gltfpack", [options.gltfpack, "-i", source, "-o", target, "-si", ratio, "-se", error, "-c", "-mi"]
        if options.gltf_transform:
            yield "glTF-Transform", [
                *(options.gltf_transform, "optimize", source, target),
                *("--compress", "meshopt", "--texture-compress", "false"),
                *("--simplify-ratio", ratio, "--simplify-error", error),
            ]

    print("| Model | Tool | Triangles | Draw calls | Size | Largest distance | Mean distance | Time |")
    print("|---|---|---:|---:|---:|---:|---:|---:|")

    def row(model, tool, path, took=None, source=None):
        facts = json.loads(run([options.meshcook, "inspect", "--json", str(path)])[1])
        cells = [model, tool, f"{facts['triangles']:,}", f"{facts['draw_calls']:,}"]
        cells.append(f"{facts['bytes'] / 1e6:.2f} MB")
        if source:
            _, text = run([options.meshcook, "diff", "--json", str(source), str(path)])
            found = json.loads(text)
            size = found["distance"] / found["distance_share"] if found["distance_share"] else 1
            cells += [f"{found['distance_share']:.3%}", f"{found['mean_distance'] / size:.4%}"]
            cells.append(f"{took:.2f} s")
        else:
            cells += ["", "", ""]
        print("| " + " | ".join(cells) + " |", flush=True)

    for model in options.models:
        row(model.stem, "original", model)
        for tool, command in tools(str(model), str(kept / f"{model.stem}.glb")):
            target = kept / f"{model.stem}.glb"
            target.unlink(missing_ok=True)
            took, problem = run(command, 3)
            if took is None or not target.exists():
                print(f"| {model.stem} | {tool} | failed: {problem} |", flush=True)
                continue
            row(model.stem, tool, target, took, model)
            target.unlink()


if __name__ == "__main__":
    sys.exit(main())
