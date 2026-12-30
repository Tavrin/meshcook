# Details

What the commands do in special cases. The [README](../README.md) covers
everyday use. Whatever a command leaves out or has to guess, its report says.

## Simplifying and levels of detail

- Simplification looks at shape, not at pictures. Small round details with an
  area of their own in the texture, such as a lamp's lens, keep their form;
  other patterns can shift a little when few triangles are left.
- `--lods` keeps the vertices of the first level, so further levels save
  drawing time, not memory.

## Textures

- FBX and OBJ do not say which way their normal maps point. File names and the
  pictures themselves tell it for most: of 129 published maps, 88 were judged
  rightly by the picture alone, none wrongly, and 41 were unclear. The report
  lists unclear ones; `--normal-maps` settles it.
- Height maps have no fixed depth in FBX and OBJ, so the strength of the normal
  maps made from them is a guess.
- HDR pictures in DDS files lose what is brighter than white.
- Pictures that need no change are copied without looking for damage in them.

## `bake`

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

## `repair`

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

- In a coarse model a single missing triangle can be wider than 5 % of its
  part. It stays open and is reported; `--max-hole 3` fills it.
- A small round cut-out in a curved sheet looks like damage and is filled.
  `--max-hole 0` keeps it.
- Meshes are looked at one by one. Without normals, the inner wall of a hollow
  that is a mesh of its own is turned outwards.
- A hole with 100,000 edges takes about 30 seconds and 1.2 GB of memory.

## `unwrap`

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

- Very many loose parts are slow: 100,000 separate tetrahedra take minutes.
- Where more than 64 triangles share one edge, each becomes a piece of its own.

## FBX

- FBX: constraints and NURBS are skipped and listed. Points keep their four
  strongest joints, or eight with `--more-joints`.
- FBX files with accented or non-Latin text in some properties are refused.

## USD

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

## Blender files

- Blender files: modifiers are not applied to meshes with shape keys, except
  that an armature becomes a skeleton. The report names these meshes.

## MCP server

- The MCP server does not end a call that takes very long. A damaged or huge
  file can keep it busy until the agent's program is stopped.
