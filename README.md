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

Limits:

- A triangle has one kind of surface. With `--onto`, it takes the kind that
  covers most of it, so edges between kinds follow your triangles.
- There are at most 8 kinds. The least used ones join the most similar, and
  the report says so.
- The index of refraction and the colour that glass absorbs have no texture.
  Where they differ within one kind, the values that cover most are used.
- A clear coat follows the shape of the light model; its own normal map is not
  baked. Other material extensions, such as iridescence and anisotropy, are
  not baked either. The report names what is lost.
- Where the original has layers close above each other, the outer one is
  baked. What lies behind a pane is found for opaque surfaces, but of several
  panes above each other only one is.
- Models of hundreds of small loose parts fill about half of the texture; the
  rest is the space between the parts. Give those a larger `--size`.
- A mesh that is drawn several times shares its textures, so all copies show
  the first one's occlusion.
- Occlusion looks at the original alone and only at things within a tenth of
  its size.
- The two sides of thin plates are kept apart when simplified. With very few
  triangles that is not always possible; the report then counts the triangles
  that may flicker. Use more triangles, or `--onto`. Two sides that are
  separate meshes or have separate materials are not compared.
- An outline stays as coarse as the light model; no texture changes that.
- Textures are at most 8192 pixels. There is no mode for several textures.

`repair` joins open edges, drops doubled and empty triangles, turns triangles
that face the wrong way, and fills holes. Texture seams, hard edges, skeletons
and morph targets stay, and a clean model keeps its geometry. A triangle that
faces the same way as its normals is never turned. Only without normals do its
neighbours decide, and closed parts are then turned to face outwards. Where
three or more triangles share an edge and it is not clear which belong
together, they are left and counted.

Without an option it fills only holes that look like damage: narrower than 5 %
of the part they are in and within a surface that goes on around them. Doors,
windows, the mouth of a cup, the ends of a pipe and the edge of a sheet stay
open, whatever their number of edges. The report gives the number of holes
filled and the width of the widest, and for the largest hole left open its
edges, its width and the option that fills it, such as `--max-hole 230`. With
`--max-hole` only the number of edges counts; `--max-hole 0` fills none.

Larger holes get new points inside, and the surface follows the curve around
them. It is a smooth guess, not the lost detail. Very wide openings, such as
half a ball, are closed almost flat. A hole stays open, and is counted, when
its patch would cut through another part of the mesh. Texture coordinates,
colours and skin weights are blended from the border, so a hole across a
texture seam shows a smeared texture. A loose island inside a hole is covered
over.

Limits of `repair`:

- In a coarse model a single missing triangle can be wider than 5 % of its
  part. It stays open and is reported; `--max-hole 3` fills it.
- A small round cut-out in a curved sheet looks like damage and is filled.
  `--max-hole 0` keeps it.
- Meshes are looked at one by one. Without normals, the inner wall of a hollow
  that is a mesh of its own is turned outwards.
- A hole with 100,000 edges takes about 30 seconds and 1.2 GB of memory.

`unwrap` lays all parts into one picture without overlaps. Parts without
texture coordinates get set 0; when all have some, every part gets the first
set after it that no texture uses, for light maps. `--uv` chooses. The report
names the set and says when coordinates that textures use were replaced. The
front and back of a sheet get separate places. Meshes that no scene shows are
left out. The pieces are cut by the shape of the surface, not where an artist
would put a seam, so painting on them by hand is awkward. 100,000 triangles
take 2 to 10 seconds on a laptop with 32 threads. Pieces are kept 4 pixels
apart at 1024 pixels and further in larger textures. When most pieces are small
the gap shrinks, never below 2 pixels unless they do not fit otherwise; the
report gives the gap used. `--padding` sets it. The report also counts
triangles too small to show at this size; a larger `--size` helps.

Limits of `unwrap`:

- Very many loose parts are slow: 100,000 separate tetrahedra take minutes.
- Where more than 64 triangles share one edge, each becomes a piece of its own.

## Textures

`--textures ktx2` writes Basis Universal textures with mipmaps, which stay
compressed in graphics memory. Colour is stored as ETC1S, which is small;
normals, roughness and other data as UASTC, which is larger and more exact.
Files with KTX2 textures can also be read, and `--textures png` converts them
back.

## USD

Reading follows references, payloads, sublayers and variants, takes the units
and the up axis into account, and brings meshes with their materials,
skeletons, blend shapes, animations and instances. Every part that glTF cannot
hold, or that is not read, is named in a note. A file may only refer to files
in its own folder; `--resource-root DIR` allows a larger one.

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

- No 3ds Max files, and no output other than glTF and `.usdz`.
- USD, reading: subdivision surfaces come in as their cage. Curves and
  volumes are left out, and so are hidden parts and those for guide or proxy
  display. Of materials, `UsdPreviewSurface` is read in full, others only where
  their plain values are obvious. Meshes that move point by point keep their
  first shape. Copies made by an instancer do not move. Where a file has a pose
  of its own beside an animation, the still model shows that pose. A slant is
  worked into the points of meshes that do not bend, and left out on moving
  parts and joints. A texture that shows black outside its picture shows the
  edge of the picture instead. Colour and opacity from pictures with different
  texture coordinates cannot always be joined. Files whose references and
  layers unfold to more than a million parts are refused.
- USD, writing: only the first animation, only the first look of a model with
  material variants, no lights or cameras. Transmission, sheen, anisotropy and
  similar effects, and textures of a clear coat, are left out. Vertex colours
  are left out where a texture gives the colour. The report names each of
  these. Curved animation gets at most 64 steps between two keyframes. Models
  with more than 134 million numbers in their points, or 16 million poses, are
  refused.
- Blender files: modifiers are not applied to meshes with shape keys, except
  that an armature becomes a skeleton. The report names these meshes.
- The MCP server does not end a call that takes very long. A damaged or huge
  file can keep it busy until the agent's program is stopped.
- FBX and OBJ do not say which way their normal maps point. File names and the
  pictures themselves tell it for most: of 129 published maps, 88 were judged
  rightly by the picture alone, none wrongly, and 41 were unclear. The report
  lists unclear ones; `--normal-maps` settles it.
- HDR pictures in DDS files lose what is brighter than white.
- Pictures that need no change are copied without looking for damage in them.
- FBX files with accented or non-Latin text in some properties are refused.
- FBX: constraints and NURBS are skipped and listed. Points keep their four
  strongest joints, or eight with `--more-joints`.
- Height maps have no fixed depth in FBX and OBJ, so the strength of the normal
  maps made from them is a guess.
- Simplification looks at shape, not at pictures. Small round details with an
  area of their own in the texture, such as a lamp's lens, keep their form;
  other patterns can shift a little when few triangles are left.
- `--lods` keeps the vertices of the first level, so further levels save
  drawing time, not memory.

## Licence

MIT or Apache-2.0, at your option. Dependencies are listed in
[THIRD-PARTY.md](THIRD-PARTY.md).
