# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project uses [Semantic Versioning](https://semver.org/).

## [0.3.0] - 2026-12-30

### Added

- `mcp --timeout SECONDS`: calls that take longer are stopped, after ten minutes
  by default. A call that breaks down no longer ends the server.
- The MCP server answers `ping` while a call runs, and stops calls that the
  agent cancels.
- Every command reports damaged pictures, and `check` fails on them.
- `--subdivide LEVELS` rounds the subdivision surfaces of USD files, with
  creases, corners, holes and borders.
- USD curves become tubes, or ribbons when they have normals. `--curves
  TRIANGLES` limits them, to 200,000 triangles by default; 0 leaves them out.
- USD meshes that move point by point become morph targets with animation.
- Copies of a USD instancer move when their places, turns or scales do, and
  appear and vanish with `invisibleIds`.

### Changed

- `.blend` files: modifiers are also applied to meshes with shape keys.
- A `.glb` or `.usdz` file that is already there is replaced only when the new
  one is complete.

### Fixed

- USD instancers use `orientationsf` where a file has both kinds of turns.
- USD text files may hold numbers without a leading zero, such as `.5`.

## [0.2.0] - 2026-12-30

### Added

- `bake`: turns a scan or sculpt into a light model with normal, colour,
  roughness, emissive and occlusion textures in a single material. Blended
  parts, glass, clear coat, sheen and specular keep materials of their own and
  share the textures.
- `repair`: joins open edges, fills small holes with a surface that follows the
  curve around them, removes doubled triangles and turns those that face
  against their normals or neighbours. Doors, windows and other openings stay
  open, and the report names the option that fills them.
- `unwrap`: texture coordinates without overlaps, for textures or light maps.
  Coordinates that textures use are kept unless `--uv` names them.
- All three are also tools for coding agents.
- Every command reads `.usd`, `.usda`, `.usdc` and `.usdz` files. The cargo
  feature `usd`, on by default, holds this part.
- Every command that writes a model can write `.usdz`.
- Every command reads `.blend` files with the help of an installed Blender;
  `--blender` names the program, `mcp --allow-blender` allows it to agents.
- `--collider parts` makes several convex hulls that follow the shape: a room
  can be entered, and a ring keeps its hole.
- `--normal-maps opengl` or `directx` says which way the normal maps of the
  input point, instead of leaving it to a guess.
- `--more-joints` keeps up to eight joints for a point instead of four.
- All common kinds of DDS pictures are read, and AVIF; both are also converted
  when a glTF file holds them.
- FBX: the layers of a layered texture are painted together.
- FBX and OBJ: height maps become normal maps.

### Changed

- Simplified models keep small round details, and the two sides of thin parts
  no longer fall onto each other as often: at 30 % of the triangles, half as
  many lie on others. This takes 1.5 to 6 times as long, 0.2 to 3 seconds for
  the sample models, and moves the rest of the surface 1 to 6 % further from
  the original on average.
- The guess about normal maps also uses file names, is right more often, and
  the report lists the maps it could not judge.

### Fixed

- `optimize`: the two sides of thin plates no longer fall onto each other and
  flicker. When too few triangles are left
  to keep the sides apart, the report says so.

## [0.1.0] - 2026-12-29

### Added

- `inspect`, `convert`, `optimize`, `collider`, `check`, `diff` and `merge`
  for glTF, FBX, OBJ, STL and PLY models.
- `optimize` can join meshes, draw repeated meshes as instances, write KTX2
  textures, drop unused vertex data and thin animations.
- `mcp`: the same commands for coding agents.
- Programs for Linux, macOS and Windows, and an npm package.
