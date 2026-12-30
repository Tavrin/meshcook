# meshcook

Turns 3D models into game-ready glTF from the command line. Give it a model
and a budget; it simplifies the mesh, makes levels of detail and a collision
shape, shrinks the textures, and tells you what the result costs and how far
its shape deviates. It also closes holes, makes texture coordinates, and bakes
a scan or sculpt onto a light model. Coding agents can use the same commands
over MCP.

Reads glTF, FBX, OBJ, STL, PLY and USD (`.usd`, `.usda`, `.usdc`, `.usdz`), and
`.blend` files when Blender is installed. Writes glTF (`.glb` or `.gltf`) and
`.usdz`.

```console
$ meshcook optimize knight.fbx knight.glb --triangles 12000 --lods 0.4,0.1 \
      --max-texture 1024 --collider hull
$ meshcook optimize chair.glb chair.usdz --triangles 20000 --max-texture 2048
$ meshcook bake scan.ply rock.glb --triangles 5000 --size 2048
$ meshcook check *.glb --budget props.json
$ meshcook diff knight-original.glb knight.glb --max-distance 0.01
```

It is a single program that needs no Python or GPU, and Blender only for
`.blend` files. It does not model, sculpt or render.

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
| `convert` | Any input format to glTF or `.usdz`, content unchanged |
| `optimize` | Simplify, levels of detail, fewer draw calls, textures, collider, compression |
| `collider` | A box, a convex hull, a hull for each separate piece, or several that follow a shape with holes |
| `check` | Compare models with limits; exit code 1 when one is broken |
| `diff` | What changed between two models, and the distance between their surfaces |
| `merge` | Several models into one file |
| `repair` | Close holes, join open edges, turn triangles the right way round |
| `unwrap` | Texture coordinates without overlaps, for textures or light maps |
| `bake` | A light model with textures that show the detail of a heavy one |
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
- Small separate pieces, such as lamps and screws, go last, when the budget
  cannot be met otherwise; the report shows how many are left.
- No mesh gets further from its original than 5 % of its own size, so a box
  stays a box and a chair in a large room stays a chair; `--max-error` changes
  that. Further levels of `--lods` may be off by more, as they are seen smaller;
  the report has the number for each.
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

## From a scan or sculpt to a game model

```console
$ meshcook repair scan.ply clean.glb
$ meshcook bake clean.glb rock.glb --triangles 5000 --size 2048
$ meshcook bake sculpt.glb knight.glb --onto knight-low.glb
```

`bake` simplifies the model, or takes your own light model with `--onto`,
lays its surface flat and transfers what the original looks like: normals,
base colour, roughness and metalness, emitted light and ambient occlusion.
The result has one set of textures and one material however many the original
had. Only surfaces that need a different kind of material get their own:
blended ones, glass, clear coat, sheen and specular. They share the textures.
Vertex colours and material factors go into the textures. Maps that would hold
the same value everywhere are left out; `--maps` picks some of them.

Skeletons and morph targets of the light model stay. Both models are baked in
the pose the file shows when no animation plays.

The report says which part of the texture found the original within reach.
When that is clearly below 99 %, the light model is too far from the original:
use more triangles or raise `--reach`.

A scan of 518,400 triangles with vertex colours, baked onto 5,000 triangles
at 2048 pixels, takes 12 seconds on a laptop with 32 threads. The result is the
same file on any number of threads.

`repair` joins open edges, drops doubled and empty triangles, turns triangles
that face the wrong way, and fills holes. Texture seams, hard edges, skeletons
and morph targets stay, and a clean model keeps its geometry.

Only holes that look like damage are filled. Doors, windows, the mouth of a cup
and the ends of a pipe stay open, and the report names the option that fills
the largest one, such as `--max-hole 230`.

`unwrap` lays all parts into one picture without overlaps, for textures or
light maps. It fills the first free set of texture coordinates and never
replaces one that a texture uses, unless `--uv` says so. 100,000 triangles take
2 to 10 seconds on a laptop with 32 threads.

## Textures

`--textures ktx2` writes Basis Universal textures with mipmaps, which stay
compressed in graphics memory. Colour is stored as ETC1S, which is small;
normals, roughness and other data as UASTC, which is larger and more exact.
Files with KTX2 textures can also be read, and `--textures png` converts them
back.

## USD

Reading follows references, payloads, sublayers and variants, takes the units
and the up axis into account, and brings meshes with their materials,
skeletons, blend shapes, animations and instances. Curves become tubes or
ribbons, with at most 200,000 triangles for all of them unless `--curves` says
another number; `--curves 0` leaves them out. Meshes that move point by point
become morph targets, and moving copies of an instancer move. `--subdivide 2`
rounds subdivision surfaces; without it their cage is read. Every part that
glTF cannot hold, or that is not read, is named in a note. A file may only
refer to files in its own folder; `--resource-root DIR` allows a larger one.

`.usdz` is written for AR viewers: PNG and JPEG textures only, a plain
`UsdPreviewSurface` for each material, and one animation. These options make
sense only for glTF and are refused for `.usdz`: `--compress`, `--quantize`,
`--instance`, `--sparse-morphs`, `--embed-collider`, `--textures dds` and
`ktx2`, and `--lods` without `--lod-files`.

## Blender files

```console
$ meshcook convert chair.blend chair.glb
$ meshcook convert chair.blend chair.glb --blender /opt/blender/blender
```

A `.blend` file is opened by your own Blender in the background, which is
looked for in `--blender`, then in `MESHCOOK_BLENDER`, then in `PATH`. Scripts
inside the file do not run. The MCP server starts Blender only with
`meshcook mcp --allow-blender`. Blender may then read files outside the root
that a `.blend` file refers to.

## Compared with gltfpack and glTF-Transform

Four of the Khronos sample models, reduced to 30 % of their triangles, with
meshopt compression, joining and instancing:

| Model | Tool | Triangles | Draw calls | Size | Largest distance | Mean distance | Time |
|---|---|---:|---:|---:|---:|---:|---:|
| ABeautifulGame | original | 1,499,072 | 49 | 42.98 MB |  |  |  |
| ABeautifulGame | meshcook | 451,224 | 15 | 19.97 MB | 0.021% | 0.0006% | 2.95 s |
| ABeautifulGame | gltfpack | 449,680 | 15 | 19.68 MB | 0.045% | 0.0014% | 0.39 s |
| ABeautifulGame | glTF-Transform | 455,300 | 15 | 21.08 MB | 0.260% | 0.0012% | 1.81 s |
| BrainStem | original | 61,666 | 59 | 3.19 MB |  |  |  |
| BrainStem | meshcook | 18,500 | 59 | 0.31 MB | 0.441% | 0.0308% | 0.20 s |
| BrainStem | gltfpack | 18,459 | 49 | 0.23 MB | 0.926% | 0.0319% | 0.03 s |
| BrainStem | glTF-Transform | 18,473 | 59 | 0.36 MB | 0.939% | 0.0274% | 0.43 s |
| Sponza | original | 262,267 | 103 | 52.62 MB |  |  |  |
| Sponza | meshcook | 80,246 | 25 | 40.35 MB | 0.190% | 0.0037% | 1.40 s |
| Sponza | gltfpack | 77,169 | 23 | 43.87 MB | 1.988% | 0.0105% | 0.22 s |
| Sponza | glTF-Transform | 83,204 | 25 | 40.30 MB | 1.579% | 0.0062% | 0.90 s |
| ToyCar | original | 108,936 | 3 | 5.42 MB |  |  |  |
| ToyCar | meshcook | 33,056 | 3 | 2.09 MB | 0.086% | 0.0051% | 2.59 s |
| ToyCar | gltfpack | 32,680 | 3 | 2.05 MB | 0.169% | 0.0094% | 0.09 s |
| ToyCar | glTF-Transform | 32,680 | 3 | 2.07 MB | 0.135% | 0.0075% | 0.48 s |

Distances are between the surfaces, as a share of the model's size.

- meshcook stays closest to the original at the worst place, which is where a
  loss is seen first. In Sponza the other two leave parts that are off by eight
  times as much or more.
- gltfpack is six to thirty times faster and makes the smallest files for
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
It stops a call after ten minutes; `--timeout SECONDS` changes that.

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
collision shapes. Without it the shape goes into `name.collision.glb`, or
`.gltf` or `.usdz` like the output.

## How it is tested

- The 339 glTF files of the Khronos sample models and 11 FBX files are
  converted, optimized in four ways, repaired and unwrapped. Two are refused
  because of an extension, two fall into too many pieces to unwrap, and one
  has no triangles. The Khronos validator finds no error in the results that
  the original did not have.
- A character with a skeleton and 75 animations, converted from FBX, takes the
  same poses as the glTF file from its author: the median difference is
  0.0001 % of its size, the largest is below 0.5 %.
- KTX2 files pass the validator of the Khronos KTX tools.
- 150 of the Khronos sample models are written as `.usdz` and read back.
  Triangles and size are the same in all but one, which also has lines and
  points; those are not written. The validators of OpenUSD 26.11 find no error
  in the files.
- 102 USD files from the asset collection of the USD working group are
  compared with OpenUSD: the number of meshes and triangles is the same, and
  so is the size, with skeletons in the same pose.
- A fuzzer feeds it damaged models and pictures. `convert`, `optimize`, `repair`,
  `unwrap`, `bake` and `inspect` were also run 17,000 times on damaged glTF, FBX
  and USDZ files: none crashed or hung.

## Limits

- NURBS surfaces and constraints in FBX files are skipped, and FBX files with
  accented text in an old encoding can be refused.
- `.usdz` files are written with one animation and one look of the model.
- 3ds Max files have to be exported first, for example as FBX.

The report of every command names what it left out or had to guess.
[Details](docs/details.md) lists special cases.

## Licence

MIT or Apache-2.0, at your option. Dependencies are listed in
[THIRD-PARTY.md](THIRD-PARTY.md).
