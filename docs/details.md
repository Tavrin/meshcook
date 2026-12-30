# Details

What the commands do in special cases. The [README](../README.md) covers
everyday use. Whatever a command leaves out or has to guess, its report says.

## Simplifying and levels of detail

- Simplification looks at shape, not at pictures. Small round details with an
  area of their own in the texture, such as a lamp's lens, keep their form;
  other patterns can shift a little when few triangles are left.
- `--lods` keeps the vertices of the first level, so further levels save
  drawing time, not memory. With `--lod-files` each level is a file of its own
  with only the vertices it needs.

## Textures

- FBX and OBJ do not say which way their normal maps point. File names and the
  pictures themselves tell it for most: of 129 published maps, 88 were judged
  rightly by the picture alone, none wrongly, and 41 were unclear. The report
  lists unclear ones; `--normal-maps` settles it.
- Height maps have no fixed depth in FBX and OBJ, so the strength of the normal
  maps made from them is a guess.
- HDR pictures in DDS files lose what is brighter than white.
- Every command tells when a PNG, JPEG or WebP picture ends too early, and when
  the checksums of a PNG do not match. The picture stays in the output as it
  was. `check` decodes all pictures and fails when one cannot be read or a JPEG
  or WebP picture is not complete.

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

- USD, reading: volumes are left out, and so are hidden parts and those for
  guide or proxy display. Of materials, `UsdPreviewSurface` is read in full,
  others only where their plain values are obvious. Where a file has a pose of
  its own beside an animation, the still model shows that pose. A slant is
  worked into the points of meshes that do not bend, and left out on moving
  parts and joints. A texture that shows black outside its picture shows the
  edge of the picture instead. Colour and opacity from pictures with different
  texture coordinates cannot always be joined. Files whose references and layers
  unfold to more than a million parts are refused.
- USD, subdivision: `--subdivide LEVELS` (0 to 4) rounds Catmull-Clark, Loop
  and bilinear surfaces, with their creases, corners, holes and borders. Each
  level gives four times as many triangles; more than 20 million are refused.
  Texture coordinates, colours, joint weights, blend shapes and parts with
  materials of their own follow. The points are those of the last level, not
  of the limit surface. Texture coordinates with the modes `cornersPlus1` and
  `cornersPlus2` can differ a little from OpenSubdiv beside rare seams, and
  so can coordinates of which two separate fans of faces around one point
  share a value. Meshes with joints are rounded first and bent afterwards,
  while USD bends the cage and rounds that, so strong bends look different.
  Where rounding gives a point more than four joints, the weakest are dropped,
  which the report says; `--more-joints` keeps eight. The option is refused
  for other formats.
- USD, moving points: samples become morph targets that blend in a straight
  line. Samples the others give to within 0.05 % of the size of the mesh are
  left out. A mesh gets at most 64 shapes; when that is not enough, the
  report says how far off the points are. A mesh whose faces or number of
  points change keeps its first shape.
- USD, moving copies: positions, turns and scales of instancer copies become
  animation. Copies in `invisibleIds` appear and vanish by their size. Where
  the number of copies changes, they stay at the first moment, or at the
  first that has any, which the report says. Where the copied part itself
  moves, only one copy of it does.
- USD, curves: `BasisCurves` and `NurbsCurves` become tubes, or flat ribbons
  when they have normals. The more curves there are, the fewer sides and steps
  each gets, down to three sides without ends. All together get at most 200,000
  triangles; `--curves TRIANGLES` sets another limit, up to two million, and 0
  leaves curves out. When even the fewest do not fit, all are left out. Every
  copy counts, also where copies share a mesh. Curves without widths are guides
  or rigs in most files, and are left out. The report names what was left out
  or made coarser. Curves that move keep their first shape, and curves do not
  follow joints. `HermiteCurves` are left out.
- USD, writing: only the first animation, only the first look of a model with
  material variants, no lights or cameras. Transmission, sheen, anisotropy and
  similar effects, and textures of a clear coat, are left out. Vertex colours
  are left out where a texture gives the colour. The report names each of
  these. Curved animation gets at most 64 steps between two keyframes. Models
  with more than 134 million numbers in their points, or 16 million poses, are
  refused.

## Blender files

- Modifiers are applied, to meshes with shape keys as well: each key gets the
  shape that Blender shows for it. Some modifiers, such as Decimate, can make
  another mesh for each key. These meshes keep their shape keys and stay without
  modifiers, and the report names them.
- Modifiers are applied as they stand at the frame the file was saved with. One
  that moves, such as a hook, stands still in the output.
- An armature becomes a skeleton.

## MCP server

- Each call runs in a program of its own. One that takes longer than
  `--timeout SECONDS`, 600 by default, is stopped, and so is one that the agent
  cancels. The server goes on with the next.
- An output file is replaced only when the new one is complete. A call that is
  stopped leaves the old one. Only a `.gltf`, which has files beside it, can be
  left with parts of both.
