# meshcook

Turns 3D models into game-ready glTF from the command line. Give it a model
and a budget; it simplifies the mesh, makes levels of detail and a collision
shape, shrinks the textures, and tells you what the result costs and how far
its shape deviates. Coding agents can use the same commands over MCP.

Reads glTF, FBX, OBJ, STL and PLY. Writes glTF (`.glb` or `.gltf`).

```console
$ meshcook optimize knight.fbx knight.glb --triangles 12000 --lods 0.4,0.1 \
      --max-texture 1024 --collider hull
$ meshcook check *.glb --budget props.json
$ meshcook diff knight-original.glb knight.glb --max-distance 0.01
```

It is a single program without Blender, Python or a GPU. It does not model,
sculpt or render.

## Install

```console
$ npx meshcook --help          # without installing
$ npm install -g meshcook
$ cargo install meshcook       # Rust 1.98 or later
```

Programs for Linux, macOS and Windows on x64 and ARM64 are attached to each
[release](https://github.com/Tavrin/meshcook/releases).

## Commands

| Command | What it does |
|---|---|
| `inspect` | Triangles, vertices, draw calls, size in metres, textures, skeletons, animations, holes, format errors |
| `convert` | Any input format to glTF, content unchanged |
| `optimize` | Simplify, levels of detail, fewer draw calls, textures, collider, compression |
| `collider` | A box, a convex hull, or a hull for each separate piece |
| `check` | Compare models with limits; exit code 1 when one is broken |
| `diff` | What changed between two models, and the distance between their surfaces |
| `merge` | Several models into one file |
| `mcp` | Serve all of the above to coding agents |

`meshcook help optimize` lists every option. `--json` prints any report as
JSON. Exit codes: 0 done or passed, 1 a check failed, 2 an error.

## How it simplifies

- The triangle budget is for the whole file. It is spent where the shape needs
  it, instead of taking the same share from each mesh.
- Vertices are dropped, never moved or invented. Skeletons, morph targets,
  animations and custom attributes stay valid.
- Places where two materials or body parts meet are kept, so no gaps open.
  This sets a floor for models with many small parts; the report says when a
  budget could not be reached.
- Small separate pieces, such as lamps and screws, are removed only when the
  budget cannot be met otherwise; the report then shows how many are left.
- No mesh gets further from its original than 5 % of its own size, so a box
  stays a box and a chair in a large room stays a chair; `--max-error` changes
  that.
- `deviation` in the report is measured, not estimated. The limit holds for
  it, so thin parts such as antennas do not quietly disappear.

## Draw calls

`--join` puts still meshes with the same material into one mesh, and
`--instance` draws a mesh that appears several times with one call. Anything
that is animated, skinned, transparent or named by an extension stays on its
own. Repeated meshes above 1,000 vertices are not joined, because that would
store them again; use both options for those. Joined meshes are split into
neighbouring groups of up to 65,535 vertices, so a renderer can still skip
those out of view. Joined parts cannot be moved or hidden one by one any more;
leave `--join` out for models whose parts a program moves.

## Textures

`--textures ktx2` writes Basis Universal textures with mipmaps, which stay
compressed in graphics memory. Colour is stored as ETC1S, which is small;
normals, roughness and other data as UASTC, which is larger and more exact.
Files with KTX2 textures can also be read, and `--textures png` converts them
back.

## Compared with gltfpack and glTF-Transform

Four of the Khronos sample models, reduced to 30 % of their triangles, with
meshopt compression, joining and instancing:

| Model | Tool | Triangles | Draw calls | Size | Largest distance | Mean distance | Time |
|---|---|---:|---:|---:|---:|---:|---:|
| ABeautifulGame | original | 1,499,072 | 49 | 42.98 MB |  |  |  |
| ABeautifulGame | meshcook | 449,696 | 15 | 19.96 MB | 0.021% | 0.0006% | 2.27 s |
| ABeautifulGame | gltfpack | 449,680 | 15 | 19.68 MB | 0.045% | 0.0014% | 0.36 s |
| ABeautifulGame | glTF-Transform | 455,300 | 15 | 21.08 MB | 0.260% | 0.0012% | 1.74 s |
| BrainStem | original | 61,666 | 59 | 3.19 MB |  |  |  |
| BrainStem | meshcook | 18,503 | 59 | 0.31 MB | 0.441% | 0.0306% | 0.14 s |
| BrainStem | gltfpack | 18,459 | 49 | 0.23 MB | 0.926% | 0.0319% | 0.03 s |
| BrainStem | glTF-Transform | 18,473 | 59 | 0.36 MB | 0.939% | 0.0274% | 0.43 s |
| Sponza | original | 262,267 | 103 | 52.62 MB |  |  |  |
| Sponza | meshcook | 80,101 | 25 | 40.35 MB | 0.190% | 0.0037% | 0.83 s |
| Sponza | gltfpack | 77,169 | 23 | 43.87 MB | 1.988% | 0.0105% | 0.20 s |
| Sponza | glTF-Transform | 83,204 | 25 | 40.30 MB | 1.579% | 0.0062% | 0.92 s |
| ToyCar | original | 108,936 | 3 | 5.42 MB |  |  |  |
| ToyCar | meshcook | 32,677 | 3 | 2.08 MB | 0.075% | 0.0049% | 1.04 s |
| ToyCar | gltfpack | 32,680 | 3 | 2.05 MB | 0.169% | 0.0094% | 0.09 s |
| ToyCar | glTF-Transform | 32,680 | 3 | 2.07 MB | 0.135% | 0.0075% | 0.48 s |

Distances are between the surfaces, as a share of the model's size.

- meshcook stays closest to the original at the worst place, which is where a
  loss is seen first. In Sponza the other two leave parts that are off by eight
  times as much or more.
- gltfpack is four to twelve times faster and makes the smallest files for
  animated models, because it resamples animations to 30 frames per second.
  Take it when you have thousands of models to process.
- glTF-Transform is a JavaScript library with many more operations, for
  scripts that edit glTF files.
- Neither of the two reads FBX or makes colliders. gltfpack reads OBJ.

Measured with gltfpack 1.3 and glTF-Transform 4.5.1 on a laptop with 32
threads. `tools/compare.py` repeats it with your models.

## Checking in CI

`props.json`:

```json
{ "max_triangles": 5000, "max_texture": 1024, "max_draw_calls": 2, "min_size": 0.05, "max_size": 3 }
```

```yaml
- run: meshcook check assets/props/*.glb --budget props.json
```

A misspelt limit is an error, and so are missing textures and violations of
the glTF format.

## Using it from a coding agent

```json
{ "mcpServers": { "meshcook": { "command": "npx", "args": ["-y", "meshcook", "mcp", "--root", "assets"] } } }
```

The server reads and writes only below `--root` and never overwrites an input.

## What the output needs from an engine

By default the result is plain glTF that opens everywhere. These options use
extensions:

| Option | Extension | If the program does not know it |
|---|---|---|
| `--quantize` | `KHR_mesh_quantization` | It cannot open the file; all major engines know it |
| `--compress` | `EXT_meshopt_compression` | It cannot open the file |
| `--textures dds` | `MSFT_texture_dds` | It uses the PNG or JPEG that stays in the file |
| `--textures ktx2` | `KHR_texture_basisu` | It shows no textures or refuses the file |
| `--instance` | `EXT_mesh_gpu_instancing` | It cannot open the file |
| `--lods` | `MSFT_lod` | It shows the first level; use `--lod-files` for separate files |

`--embed-collider` names its nodes `...-convcolonly`, which Godot turns into
collision shapes. Without it the shape goes into `name.collision.glb`.

## How it is tested

- The 339 glTF files of the Khronos sample models and 11 FBX files are
  converted, and optimized in four ways. Two are refused because of an
  extension. The Khronos validator finds no error in the results that the
  original did not have.
- A character with a skeleton and 75 animations, converted from FBX, takes the
  same poses as the glTF file from its author: the median difference is
  0.0001 % of its size, the largest is below 0.5 %.
- KTX2 files pass the validator of the Khronos KTX tools.
- A fuzzer feeds it damaged models and pictures.

## Limits

- No USD, Blender or 3ds Max files, and no output other than glTF.
- It does not repair meshes, unwrap texture coordinates or bake textures from
  a detailed model to a simple one.
- Textures: existing AVIF and DDS pictures are left as they are.
- FBX and OBJ do not say which way their normal maps point. Maps that look
  made for DirectX are turned, and the report says so. This is a guess: of 127
  published OpenGL maps it turned 19, and of their DirectX counterparts it
  missed 45.
- DDS pictures with BC6H, BC7 or signed compression are not read.
- FBX files with accented or non-Latin text in some properties are refused.
- FBX: layered textures, constraints, NURBS and height maps are skipped and
  listed; points keep their four strongest joints.
- Simplification looks at shape, not at pictures: a small disc with its own
  colour, such as a lamp's lens, can shrink to a triangle within the limit.
- Hulls are convex. A room or a ring needs separate pieces, or a collider made
  by hand; `gap` in the report shows how much space a shape fills.
- `--lods` keeps the vertices of the first level, so further levels save
  drawing time, not memory.

## Licence

MIT or Apache-2.0, at your option. Dependencies are listed in
[THIRD-PARTY.md](THIRD-PARTY.md).
