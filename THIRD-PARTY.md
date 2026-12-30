# Third-party notices

No code of another project is copied into this program. It depends on:

| Crate | Use | Licence |
|---|---|---|
| `gltf-kit` | Reading, editing, writing and validating glTF | MIT OR Apache-2.0 |
| `fbx-rs` | Reading FBX | MIT OR Apache-2.0 |
| `meshoptimizer-rs` | Simplification and compression, a port of [meshoptimizer](https://github.com/zeux/meshoptimizer) | MIT |
| `openusd` | Reading USD; its tables of USD types are generated from [OpenUSD](https://github.com/PixarAnimationStudios/OpenUSD) | MIT; the tables under the Tomorrow Open Source Technology License 1.0, which is Apache-2.0 with another clause on trademarks |
| `texture-compressor` | BC1 to BC7 textures | MIT OR Apache-2.0 |
| `heifer` | Reading AVIF pictures | MIT OR Apache-2.0 |
| `baryx-vhacd`, `baryx-foundation` | Cutting a shape into convex parts | MIT OR Apache-2.0 |
| `imgio` | KTX2 textures; parts are ports of [Basis Universal](https://github.com/BinomialLLC/basis_universal) and [KTX-Software](https://github.com/KhronosGroup/KTX-Software) | Apache-2.0 AND MIT |
| `uvunwrap` | Texture coordinates | MIT |
| `spade` | Triangles over holes | MIT OR Apache-2.0 |
| `image` | Reading and writing pictures | MIT OR Apache-2.0 |
| `glam` | Vectors and matrices | MIT OR Apache-2.0 |
| `clap` | Command line | MIT OR Apache-2.0 |
| `mimalloc` | Memory allocation in the static Linux programs, with [mimalloc](https://github.com/microsoft/mimalloc) in it | MIT |
| `serde`, `serde_json`, `schemars` | JSON and its schemas | MIT OR Apache-2.0, `schemars` MIT |

Their own dependencies are under MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause,
0BSD, Zlib, Unlicense or Unicode-3.0, or offer one of these as a choice.

The archives and packages of a release hold the full licence texts in
`LICENSES.txt`, made by `tools/licenses.py`.

Notice of Basis Universal: "Basis Universal" is a trademark of Binomial LLC.
