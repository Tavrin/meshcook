//! What `optimize` promises.

mod common;

use std::path::Path;

use common::{add_mesh, ball, creature, folder, gap, paint, picture, plate, show, sphere};
use gltf_kit::{image_size, Asset, Index};
use meshcook::collider::{Collider, Options, Shape};
use meshcook::commands::{Access, Diff, Optimize};
use meshcook::import::load;
use meshcook::scene::world_triangles;
use meshcook::stats::Stats;
use serde_json::{json, Value};

fn optimize(folder: &Path, options: Value) -> meshcook::error::Result<Value> {
    let mut all = json!({ "input": "in.glb", "output": "out.glb" });
    for (name, value) in options.as_object().unwrap() {
        all[name] = value.clone();
    }
    let options: Optimize = serde_json::from_value(all).unwrap();
    let report = options.run(&Access::below(folder)?)?;
    Ok(serde_json::to_value(report).unwrap())
}

fn open(folder: &Path, name: &str) -> Asset {
    let asset = Asset::open(folder.join(name)).unwrap();
    let report = asset.validate();
    assert!(report.is_valid(), "{name}: {:?}", report.issues);
    asset
}

#[test]
fn a_budget_is_met_without_cracks() {
    let folder = folder("budget");
    // Two spheres of different size, each of two materials.
    let mut asset = ball(96, 64);
    let small = add_mesh(&mut asset, &sphere(48, 32), 2);
    let big = Index::new(0);
    asset.document.scenes.clear();
    asset.document.nodes.clear();
    show(&mut asset, &[(big, [0.0; 3]), (small, [3.0, 0.0, 0.0])]);
    asset.save(folder.join("in.glb")).unwrap();
    assert_eq!(Stats::new(&asset).unwrap().open_edges, 0);

    let report = optimize(&folder, json!({ "triangles": 1500 })).unwrap();
    let after = Stats::new(&open(&folder, "out.glb")).unwrap();
    assert!(
        (1400..=1500).contains(&after.triangles),
        "{}",
        after.triangles
    );
    // Materials meet without a gap, and the seam of the texture is closed.
    assert_eq!((after.open_edges, after.pieces), (0, 2));
    assert_eq!(report["after"]["triangles"], after.triangles);

    // An independent measurement confirms the shape.
    let diff = Diff {
        a: "in.glb".into(),
        b: "out.glb".into(),
        max_distance: Some(0.01),
        subdivide: None,
    };
    let diff = diff.run(&Access::below(&folder).unwrap()).unwrap();
    assert!(diff.passed, "{diff}");
}

#[test]
fn an_error_limit_stops_early_and_says_so() {
    let folder = folder("limit");
    ball(64, 48).save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "triangles": 20, "max_error": 0.002 })).unwrap();
    assert!(report["after"]["triangles"].as_u64().unwrap() > 100);
    assert!(report["deviation_share"].as_f64().unwrap() <= 0.002);
    assert!(report["notes"][0].as_str().unwrap().contains("--max-error"));
}

#[test]
fn skins_morphs_and_animations_survive() {
    let folder = folder("creature");
    let source = creature();
    source.save(folder.join("in.glb")).unwrap();
    let options = json!({ "ratio": 0.3, "lods": [0.5, 0.2], "quantize": true, "compress": true });
    optimize(&folder, options).unwrap();

    let mut result = open(&folder, "out.glb");
    result.decompress().unwrap();
    let (before, after) = (Stats::new(&source).unwrap(), Stats::new(&result).unwrap());
    assert_eq!(after.skins, before.skins);
    assert_eq!(after.morph_targets, 1);
    assert_eq!(after.animations[0].seconds, 1.0);
    assert_eq!(after.levels.len(), 2);
    // Morph weights also drive the two further levels.
    assert_eq!(
        after.animations[0].channels,
        before.animations[0].channels + 2
    );

    // Posed points are points of the original, so weights and offsets match.
    let points = |asset: &Asset| -> Vec<glam::Vec3> {
        world_triangles(asset)
            .unwrap()
            .into_iter()
            .flatten()
            .collect()
    };
    let original = points(&source);
    for point in points(&result) {
        let nearest = original
            .iter()
            .map(|other| other.distance(point))
            .fold(9.0, f32::min);
        assert!(nearest < 0.01, "{point} is {nearest} away");
    }
}

#[test]
fn levels_share_vertices_or_get_files() {
    let folder = folder("levels");
    ball(64, 48).save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "lods": [0.5, 0.1] })).unwrap();
    let asset = open(&folder, "out.glb");
    let doc = &asset.document;
    let first = doc
        .nodes
        .iter()
        .find(|node| node.extensions.contains_key("MSFT_lod"))
        .unwrap();
    let ids = first.extensions["MSFT_lod"]["ids"].as_array().unwrap();
    assert_eq!(ids.len(), 2);
    let primitives = |mesh: Index<gltf_kit::Mesh>| &doc[mesh].primitives;
    for id in ids {
        let level = &doc.nodes[id.as_u64().unwrap() as usize];
        for (a, b) in primitives(first.mesh.unwrap())
            .iter()
            .zip(primitives(level.mesh.unwrap()))
        {
            assert_eq!(a.attributes, b.attributes);
            assert_ne!(a.indices, b.indices);
        }
    }

    let report = optimize(&folder, json!({ "lods": [0.5, 0.1], "lod_files": true })).unwrap();
    let full = report["after"]["triangles"].as_u64().unwrap() as f64;
    for (index, share) in [0.5, 0.1].iter().enumerate() {
        let level = Stats::new(&open(&folder, &format!("out.lod{}.glb", index + 1))).unwrap();
        assert_eq!(level.open_edges, 0);
        assert!((level.triangles as f64 / full / share - 1.0).abs() < 0.05);
    }
}

#[test]
fn textures_shrink_and_convert() {
    let folder = folder("textures");
    let mut asset = ball(16, 12);
    paint(&mut asset, &picture(200, 100));
    asset.save(folder.join("in.glb")).unwrap();

    optimize(&folder, json!({ "max_texture": 64, "textures": "jpeg" })).unwrap();
    let small = open(&folder, "out.glb");
    let bytes = small.image_bytes(Index::new(0)).unwrap();
    assert_eq!(image_size(&bytes), Some((64, 32)));
    assert_eq!(
        small.document.images[0].mime_type.as_deref(),
        Some("image/jpeg")
    );

    optimize(&folder, json!({ "textures": "dds" })).unwrap();
    let both = open(&folder, "out.glb");
    let images: Vec<_> = both.document.textures[0].images().collect();
    let dds = both.image_bytes(images[1]).unwrap();
    // 200 x 100 in 4 x 4 blocks of 16 bytes, then seven smaller levels.
    let blocks = |w: u32, h: u32| (w.div_ceil(4) * h.div_ceil(4) * 16) as usize;
    let levels = (0..8).map(|l| blocks((200 >> l).max(1), (100u32 >> l).max(1)));
    assert_eq!(dds.len(), 148 + levels.sum::<usize>());
    // Programs without DDS support still find the original.
    assert_eq!(*both.image_bytes(images[0]).unwrap(), picture(200, 100)[..]);
    assert!(both.document.extensions_required.is_empty());
}

#[test]
fn dds_and_avif_pictures_are_converted() {
    let folder = folder("others");
    // A texture whose only picture is `bytes`, through the extension.
    let only = |bytes: &[u8], mime: &str, extension: &str| {
        let mut asset = ball(16, 12);
        paint(&mut asset, &picture(16, 16));
        asset.set_image(Index::new(0), mime, bytes).unwrap();
        let texture = &mut asset.document.textures[0];
        texture.source = None;
        texture
            .extensions
            .insert(extension.into(), json!({ "source": 0 }));
        asset.document.use_extension(extension, true);
        asset.save(folder.join("in.glb")).unwrap();
        optimize(&folder, json!({ "textures": "png" })).unwrap();
        let after = open(&folder, "out.glb");
        assert!(after.document.extensions_used.is_empty());
        assert_eq!(after.document.textures[0].source, Some(Index::new(0)));
        let bytes = after.image_bytes(Index::new(0)).unwrap();
        assert_eq!(gltf_kit::sniff_image(&bytes), Some("image/png"));
        let color = meshcook::texture::decode(&bytes).unwrap().to_rgb8();
        color.get_pixel(0, 0).0
    };
    let avif = include_bytes!("data/small.avif");
    let color = only(avif, "image/avif", "EXT_texture_avif");
    for (found, wanted) in color.into_iter().zip([200i32, 100, 50]) {
        assert!((i32::from(found) - wanted).abs() < 6, "{color:?}");
    }
    // A red BC1 block.
    let mut words = vec![124, 0x1007, 4, 4, 0, 0, 1];
    words.extend([0; 11]);
    words.extend([32, 4, u32::from_le_bytes(*b"DXT1"), 0, 0, 0, 0, 0]);
    words.extend([0x1000, 0, 0, 0, 0, 0xf800, 0]);
    let mut dds = b"DDS ".to_vec();
    dds.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    let color = only(&dds, "image/vnd-ms.dds", "MSFT_texture_dds");
    assert_eq!(color, [255, 0, 0]);

    // Next to a picture every program reads, that one is converted.
    let mut asset = ball(16, 12);
    paint(&mut asset, &picture(16, 16));
    asset.save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "textures": "dds" })).unwrap();
    std::fs::rename(folder.join("out.glb"), folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "max_texture": 8 })).unwrap();
    let after = open(&folder, "out.glb");
    assert_eq!(after.document.images.len(), 1);
    let bytes = after.image_bytes(Index::new(0)).unwrap();
    assert_eq!(image_size(&bytes), Some((8, 8)));
}

#[test]
fn ktx2_pictures_can_be_written_and_read() {
    let folder = folder("ktx2");
    let mut asset = ball(16, 12);
    paint(&mut asset, &picture(200, 100));
    let color = asset.document.materials[0].pbr_metallic_roughness.clone();
    let color = color.unwrap().base_color_texture.unwrap();
    // A second picture serves as a normal map.
    let image = asset.document.push(gltf_kit::Image::default());
    let bytes = picture(102, 51);
    asset.set_image(image, "image/png", &bytes).unwrap();
    let texture = asset.document.push(gltf_kit::Texture {
        source: Some(image),
        ..Default::default()
    });
    let info = gltf_kit::TextureInfo {
        index: texture,
        ..color
    };
    asset.document.materials[0].normal_texture = Some(info);
    asset.save(folder.join("in.glb")).unwrap();

    optimize(&folder, json!({ "textures": "ktx2" })).unwrap();
    let small = open(&folder, "out.glb");
    let doc = &small.document;
    assert_eq!(doc.extensions_required, ["KHR_texture_basisu"]);
    assert_eq!((doc.images.len(), doc.textures.len()), (2, 2));
    // The extension wants sides that are multiples of four.
    for (texture, size) in doc.textures.iter().zip([(200, 100), (100, 48)]) {
        assert_eq!(texture.source, None);
        let bytes = small.image_bytes(texture.images().next().unwrap()).unwrap();
        assert_eq!(image_size(&bytes), Some(size));
    }

    // Pictures of this kind can be read again, too.
    std::fs::rename(folder.join("out.glb"), folder.join("small.glb")).unwrap();
    let back = json!({ "input": "small.glb", "textures": "png" });
    optimize(&folder, back).unwrap();
    let plain = open(&folder, "out.glb");
    assert!(plain.document.extensions_used.is_empty());
    let read = |bytes: &[u8]| image::load_from_memory(bytes).unwrap().to_rgb8();
    let original = read(&picture(200, 100));
    let image = plain.document.textures[0].source.unwrap();
    let result = read(&plain.image_bytes(image).unwrap());
    let pairs = result.iter().zip(original.iter());
    let off: u64 = pairs.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
    let off = off as f64 / original.len() as f64;
    assert!(off < 8.0, "{off} levels off on average");
}

#[test]
fn joined_and_instanced_models_look_the_same() {
    let folder = folder("batch");
    let mut asset = Asset::new("test");
    let post = add_mesh(&mut asset, &sphere(12, 8), 1);
    let signs = [
        add_mesh(&mut asset, &sphere(10, 6), 1),
        add_mesh(&mut asset, &sphere(14, 9), 1),
        add_mesh(&mut asset, &sphere(16, 5), 1),
    ];
    let mut shown: Vec<_> = (0..8)
        .map(|i| (post, [f64::from(i) * 3.0, 0.0, 0.0]))
        .collect();
    shown.extend(
        signs
            .iter()
            .enumerate()
            .map(|(i, mesh)| (*mesh, [i as f64 * 3.0, 4.0, 0.0])),
    );
    // Too large to be stored twice.
    let statue = add_mesh(&mut asset, &sphere(48, 32), 1);
    shown.extend([0.0, 5.0].map(|x| (statue, [x, 8.0, 0.0])));
    show(&mut asset, &shown);
    asset.save(folder.join("in.glb")).unwrap();

    // Materials that are equal count as one.
    for (options, draws) in [
        (json!({ "instance": true }), 5),
        (json!({ "join": true }), 3),
        (
            json!({ "instance": true, "join": true, "drop_unused": true }),
            3,
        ),
    ] {
        let report = optimize(&folder, options.clone()).unwrap();
        assert_eq!(report["before"]["draw_calls"], 13);
        assert_eq!(report["after"]["draw_calls"], draws, "{options}");
        let diff = Diff {
            a: "in.glb".into(),
            b: "out.glb".into(),
            max_distance: Some(1e-5),
            subdivide: None,
        };
        let diff = diff.run(&Access::below(&folder).unwrap()).unwrap();
        assert!(diff.passed, "{options}: {diff}");
        let result = open(&folder, "out.glb");
        let attributes = &result.document.meshes[0].primitives[0].attributes;
        // These materials have no texture.
        let kept = attributes.contains_key("TEXCOORD_0");
        assert_eq!(kept, options.get("drop_unused").is_none());
    }
    let error = optimize(&folder, json!({ "join": true, "lods": [0.5] })).unwrap_err();
    assert!(error.0.contains("--lod-files"), "{error}");
}

#[test]
fn colliders_follow_the_pieces() {
    let folder = folder("collider");
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &sphere(24, 16), 1);
    show(&mut asset, &[(mesh, [0.0; 3]), (mesh, [5.0, 0.0, 0.0])]);
    asset.save(folder.join("in.glb")).unwrap();

    let one = optimize(&folder, json!({ "collider": "hull" })).unwrap();
    // A single hull also fills the space between the spheres.
    assert!(one["collider"]["gap"].as_f64().unwrap() > 1.0);
    let two = optimize(&folder, json!({ "collider": "pieces" })).unwrap();
    assert_eq!(two["collider"]["hulls"], 2);
    assert!(two["collider"]["gap"].as_f64().unwrap() < 0.15);
    let shapes = Stats::new(&open(&folder, "out.collision.glb")).unwrap();
    assert_eq!((shapes.pieces, shapes.open_edges), (2, 0));
    assert!(shapes.size[0] >= 6.99);
}

#[test]
fn small_round_details_keep_their_form() {
    let folder = folder("lens");
    // A dome, with a disc of its own in the texture at the top.
    let mut grid = sphere(48, 48);
    let count = grid.positions.len() as u32;
    let inside = |triangle: &[u32]| triangle.iter().all(|v| *v < 49 * 4);
    let disc: Vec<u32> = grid
        .indices
        .chunks(3)
        .filter(|t| inside(t))
        .flatten()
        .map(|v| v + count)
        .collect();
    let rest = grid.indices.chunks(3).filter(|t| !inside(t));
    grid.indices = rest.flatten().copied().chain(disc).collect();
    grid.positions.extend_from_within(..);
    grid.normals.extend_from_within(..);
    for vertex in 0..count as usize {
        let [x, _, z] = grid.positions[vertex];
        grid.coordinates[vertex] = [x * 0.25 + 0.25, z * 0.25 + 0.25];
        grid.coordinates.push([x * 0.25 + 0.75, z * 0.25 + 0.75]);
    }
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let area = |name: &str| -> f32 {
        let asset = open(&folder, name);
        let part = &asset.document.meshes[0].primitives[0];
        let places = asset
            .read_vectors::<2>(part.attributes["TEXCOORD_0"])
            .unwrap();
        let indices = asset.read_integers(part.indices.unwrap()).unwrap();
        let triangles = indices
            .chunks(3)
            .map(|t| t.iter().map(|v| places[*v as usize]));
        let triangles = triangles.map(Vec::from_iter).filter(|t| t[0][0] > 0.6);
        triangles
            .map(|t| {
                let side = |i: usize| [t[i][0] - t[0][0], t[i][1] - t[0][1]];
                let (a, b) = (side(1), side(2));
                (a[0] * b[1] - a[1] * b[0]).abs() / 2.0
            })
            .sum()
    };
    optimize(&folder, json!({ "ratio": 0.05, "max_error": 0.1 })).unwrap();
    let left = area("out.glb") / area("in.glb");
    assert!(left > 0.85, "{left}");
}

#[test]
fn the_gap_counts_openings_that_face_each_other() {
    let folder = folder("facing");
    // Two boxes without the side towards the other, a hundredth apart.
    let quads = [[0, 1, 3, 2], [0, 4, 5, 1], [2, 3, 7, 6], [0, 2, 6, 4]];
    let mut text = String::new();
    for (corner, open) in [(0.0f32, 1.0), (2.01, -1.0)] {
        for i in 0..8 {
            let [x, y, z] = [i >> 2 & 1, i >> 1 & 1, i & 1].map(|v| v as f32);
            text += &format!("v {} {y} {z}\n", corner + x * open);
        }
    }
    for start in [1, 9] {
        for quad in quads {
            let [a, b, c, d] = quad.map(|v| v + start);
            text += &format!("f {a} {b} {c} {d}\n");
        }
    }
    std::fs::write(folder.join("boxes.obj"), text).unwrap();
    let asset = load(&folder.join("boxes.obj"), None).unwrap().asset;
    let options = Options {
        shape: Shape::Pieces,
        corners: 64,
        hulls: 32,
    };
    let collider = Collider::new(&asset, options).unwrap();
    assert_eq!(collider.hulls.len(), 2);
    assert!(collider.gap > 0.4, "{}", collider.gap);
}

#[test]
fn colliders_in_parts_keep_the_hole_of_a_ring() {
    // A ring of radius 2 whose tube has a radius of 0.3.
    let mut grid = sphere(48, 12);
    for (point, [u, v]) in grid.positions.iter_mut().zip(&grid.coordinates) {
        let [turn, around] = [*u, *v].map(|part| part * std::f32::consts::TAU);
        let out = 2.0 + 0.3 * around.cos();
        *point = [out * turn.cos(), 0.3 * around.sin(), out * turn.sin()];
    }
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let make = |shape| {
        let options = Options {
            shape,
            corners: 32,
            hulls: 16,
        };
        Collider::new(&asset, options).unwrap()
    };
    assert!(make(Shape::Hull).gap > 1.5);
    let ring = make(Shape::Parts);
    assert!((6..=16).contains(&ring.hulls.len()), "{}", ring.hulls.len());
    assert!(ring.gap < 0.25, "{}", ring.gap);
}

#[test]
fn the_input_is_never_overwritten() {
    let folder = folder("overwrite");
    ball(8, 6).save(folder.join("in.glb")).unwrap();
    let before = std::fs::read(folder.join("in.glb")).unwrap();
    let error = optimize(&folder, json!({ "output": "./in.glb" })).unwrap_err();
    assert!(error.0.contains("also the input"), "{error}");
    assert_eq!(std::fs::read(folder.join("in.glb")).unwrap(), before);
}

#[test]
fn an_embedded_collider_is_not_drawn() {
    let folder = folder("embedded");
    ball(32, 24).save(folder.join("in.glb")).unwrap();
    let options = json!({ "collider": "box", "embed_collider": true });
    let report = optimize(&folder, options).unwrap();
    assert_eq!(report["after"]["triangles"], report["before"]["triangles"]);
    let asset = open(&folder, "out.glb");
    let names: Vec<_> = asset
        .document
        .nodes
        .iter()
        .filter_map(|n| n.name.as_deref())
        .collect();
    assert_eq!(names, ["out-convcolonly"]);
}

#[test]
fn a_box_stays_a_box() {
    let folder = folder("box");
    let boxed = json!({ "input": "ball.glb", "output": "in.glb", "shape": "box" });
    ball(16, 12).save(folder.join("ball.glb")).unwrap();
    let boxed: meshcook::commands::MakeCollider = serde_json::from_value(boxed).unwrap();
    boxed.run(&Access::below(&folder).unwrap()).unwrap();
    let mut asset = Asset::open(folder.join("in.glb")).unwrap();
    asset.document.nodes[0].name = Some("crate".into());
    asset.save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "ratio": 0.5, "lods": [0.5] })).unwrap();
    assert_eq!(report["after"]["triangles"], 12);
    assert_eq!(report["levels"], json!([]));
    assert_eq!(report["notes"].as_array().unwrap().len(), 2);
}

#[test]
fn thin_parts_do_not_get_shorter_than_the_limit_allows() {
    let folder = folder("thin");
    // A ball with a long needle, which costs the simplifier almost nothing.
    let mut grid = sphere(64, 48);
    for point in &mut grid.positions {
        if point[1] > 0.99 {
            point[1] = 1.0 + (point[1] - 0.99) * 200.0;
        }
    }
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "ratio": 0.02, "max_error": 0.02 })).unwrap();
    assert!(
        report["deviation_share"].as_f64().unwrap() <= 0.02,
        "{report}"
    );
}

#[test]
fn small_pieces_go_last() {
    let folder = folder("pieces");
    // A ball with a small lamp beside it, in one primitive.
    let mut grid = sphere(64, 48);
    let lamp = sphere(8, 6);
    let start = grid.positions.len() as u32;
    let place = |p: &[f32; 3]| [p[0] * 0.02 + 1.05, p[1] * 0.02, p[2] * 0.02];
    grid.positions.extend(lamp.positions.iter().map(place));
    grid.normals.extend(lamp.normals);
    grid.coordinates.extend(lamp.coordinates);
    grid.indices
        .extend(lamp.indices.iter().map(|index| index + start));
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "ratio": 0.03 })).unwrap();
    assert_eq!(report["after"]["pieces"], 2, "{report}");
    assert!(
        report["after"]["triangles"].as_u64().unwrap() < 200,
        "{report}"
    );
}

#[test]
fn shapes_only_seen_in_a_morph_target_are_kept() {
    let folder = folder("morph");
    // A flat sheet of a single quad, except for a target that raises a bump.
    let mut grid = common::Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    let mut bump = Vec::new();
    for i in 0..441u32 {
        let (x, y) = ((i % 21) as f32 / 10.0 - 1.0, (i / 21) as f32 / 10.0 - 1.0);
        grid.positions.push([x, y, 0.0]);
        grid.normals.push([0.0, 0.0, 1.0]);
        grid.coordinates.push([0.0, 0.0]);
        bump.push([0.0, 0.0, (1.0 - x.hypot(y) * 2.0).max(0.0)]);
        if i % 21 < 20 && i / 21 < 20 {
            grid.indices.extend([i, i + 1, i + 22, i, i + 22, i + 21]);
        }
    }
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    let bump = asset.add_vectors(&bump, None, true).unwrap();
    let primitive = &mut asset.document[mesh].primitives[0];
    primitive.targets = vec![[("POSITION".to_owned(), bump)].into_iter().collect()];
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.document.nodes[0].weights = vec![1.0];
    asset.save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "ratio": 0.01 })).unwrap();
    let height = Stats::new(&open(&folder, "out.glb")).unwrap().size[2];
    assert!(height > 0.85, "{height}");
}

#[test]
fn a_shared_seam_is_kept_in_every_mesh() {
    let folder = folder("shared-seam");
    // The right half of a sphere is also part of a mesh of its own, listed
    // first; its border must still match the left half.
    let mut asset = Asset::new("test");
    let whole = add_mesh(&mut asset, &sphere(48, 32), 2);
    let half = asset.document[whole].primitives[1].clone();
    let alone = gltf_kit::Mesh {
        primitives: vec![half],
        ..gltf_kit::Mesh::default()
    };
    asset.document.meshes.insert(0, alone);
    show(
        &mut asset,
        &[(Index::new(0), [5.0, 0.0, 0.0]), (Index::new(1), [0.0; 3])],
    );
    asset.save(folder.join("in.glb")).unwrap();
    let border = Stats::new(&asset).unwrap().open_edges;
    optimize(&folder, json!({ "ratio": 0.2 })).unwrap();
    let mut result = open(&folder, "out.glb");
    let nodes = &mut result.document.scenes[0].nodes;
    nodes.remove(0);
    assert!(border > 0);
    assert_eq!(Stats::new(&result).unwrap().open_edges, 0);
}

#[test]
fn eight_joints_can_be_quantized() {
    let folder = folder("eight");
    let mut asset = creature();
    // A third joint in a second set, which together must add up to one.
    let joint = asset.document.push(gltf_kit::Node::default());
    let base = asset.document.skins[0].joints[0];
    asset.document[base].children.push(joint);
    asset.document.skins[0].joints.push(joint);
    let weights = asset.document.meshes[0].primitives[0].attributes["WEIGHTS_0"];
    let halves: Vec<[f32; 4]> = asset
        .read_vectors::<4>(weights)
        .unwrap()
        .into_iter()
        .map(|w| w.map(|v| v / 2.0))
        .collect();
    let count = halves.len();
    let halves = asset.add_vectors(&halves, None, false).unwrap();
    let half = vec![[0.5f32, 0.0, 0.0, 0.0]; count];
    let half = asset.add_vectors(&half, None, false).unwrap();
    let format = gltf_kit::Format {
        component: gltf_kit::Component::U8,
        element: gltf_kit::Element::Vec4,
        normalized: false,
    };
    let third = [2u8, 0, 0, 0].repeat(count);
    let third = asset.add_accessor(format, &third, None, false).unwrap();
    let primitive = &mut asset.document.meshes[0].primitives[0];
    for (name, accessor) in [
        ("WEIGHTS_0", halves),
        ("JOINTS_1", third),
        ("WEIGHTS_1", half),
    ] {
        primitive.attributes.insert(name.into(), accessor);
    }
    asset.save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "quantize": true })).unwrap();
    open(&folder, "out.glb");
}

#[test]
fn new_levels_replace_old_ones() {
    let folder = folder("relevel");
    ball(48, 32).save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "lods": [0.5, 0.2] })).unwrap();
    std::fs::rename(folder.join("out.glb"), folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "lods": [0.5] })).unwrap();
    let asset = open(&folder, "out.glb");
    assert_eq!(Stats::new(&asset).unwrap().levels.len(), 1);
    assert!(report["notes"].to_string().contains("levels of detail"));
}

#[test]
fn weights_animated_through_a_pointer_reach_every_level() {
    let folder = folder("pointer");
    let mut asset = creature();
    let doc = &mut asset.document;
    let target = &mut doc.animations[0].channels[1].target;
    let node = target.node.take().unwrap().get();
    target.path = "pointer".into();
    target.extensions.insert(
        "KHR_animation_pointer".into(),
        json!({ "pointer": format!("/nodes/{node}/weights") }),
    );
    doc.extensions_used.push("KHR_animation_pointer".into());
    asset.save(folder.join("in.glb")).unwrap();
    optimize(&folder, json!({ "lods": [0.5] })).unwrap();
    let doc = open(&folder, "out.glb").document;
    let channels = &doc.animations[0].channels;
    assert_eq!(channels.len(), 3);
    for channel in &channels[1..] {
        let pointer = channel.target.extensions["KHR_animation_pointer"]["pointer"].clone();
        let node: usize = pointer
            .as_str()
            .unwrap()
            .split('/')
            .nth(2)
            .unwrap()
            .parse()
            .unwrap();
        assert!(doc.nodes[node].mesh.is_some(), "{pointer}");
    }
}

#[test]
fn a_file_without_scenes_is_scaled_and_gets_its_collider() {
    let folder = folder("sceneless");
    let mut asset = ball(16, 12);
    asset.document.scenes.clear();
    asset.document.scene = None;
    asset.save(folder.join("in.glb")).unwrap();
    let options = json!({ "scale": 2.0, "collider": "box", "embed_collider": true });
    optimize(&folder, options).unwrap();
    let asset = open(&folder, "out.glb");
    let size = Stats::new(&asset).unwrap().size;
    assert!((size[1] - 4.0).abs() < 0.01, "{size:?}");
}

#[test]
fn data_of_the_input_is_not_replaced() {
    let folder = folder("data");
    let convert = |input: &str, output: &str| {
        let convert = json!({ "input": input, "output": output });
        let convert: meshcook::commands::Convert = serde_json::from_value(convert).unwrap();
        convert.run(&Access::below(&folder).unwrap())
    };
    ball(24, 16).save(folder.join("a.gltf")).unwrap();
    let data = std::fs::read(folder.join("a.bin")).unwrap();
    convert("a.gltf", "b.gltf").unwrap();
    let options = json!({ "input": "a.gltf", "output": "b.gltf", "ratio": 0.3 });
    optimize(&folder, options).unwrap();
    assert!(std::fs::read(folder.join("a.bin")).unwrap() == data);
    open(&folder, "a.gltf");
    open(&folder, "b.gltf");
}

#[test]
fn too_many_instances_to_measure_are_an_error() {
    let folder = folder("crowd");
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &sphere(64, 48), 1);
    let nodes: Vec<_> = (0..8000)
        .map(|x| (mesh, [f64::from(x), 0.0, 0.0]))
        .collect();
    show(&mut asset, &nodes);
    asset.save(folder.join("in.glb")).unwrap();
    let error = optimize(&folder, json!({ "collider": "hull" })).unwrap_err();
    assert!(error.to_string().contains("too many to measure"), "{error}");
}

#[test]
fn only_what_is_drawn_is_counted() {
    let mut asset = Asset::new("test");
    // Two triangles on one list of vertices, the second without area.
    let grid = common::Grid {
        positions: vec![[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.5, 0.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 4],
        coordinates: vec![[0.0; 2]; 4],
        indices: vec![0, 1, 2, 0, 3, 1],
    };
    let mesh = add_mesh(&mut asset, &grid, 2);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let stats = Stats::new(&asset).unwrap();
    assert_eq!((stats.triangles, stats.vertices), (2, 6));
    assert_eq!(stats.flat_triangles, 1);
}

#[test]
fn a_small_file_cannot_take_all_memory() {
    let folder = folder("greedy");
    // An accessor without data is all zeros, however long.
    let file = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
        "accessors": [{
            "componentType": 5126, "count": 99_000_000, "type": "VEC3",
            "min": [0, 0, 0], "max": [0, 0, 0],
        }],
    });
    std::fs::write(folder.join("in.gltf"), file.to_string()).unwrap();
    let error = optimize(&folder, json!({ "input": "in.gltf", "ratio": 0.5 })).unwrap_err();
    assert!(error.to_string().contains("too many vertices"), "{error}");

    // Parts that share one list of vertices each work on their own only.
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &sphere(256, 192), 500);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "ratio": 0.9 })).unwrap();
    assert_eq!(
        report["after"]["draw_calls"],
        report["before"]["draw_calls"]
    );
}

#[test]
fn a_thin_plate_keeps_two_sides() {
    let folder = folder("plate");
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &plate(60, 0.004), 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = optimize(&folder, json!({ "triangles": 400, "lods": [0.3] })).unwrap();
    let asset = open(&folder, "out.glb");
    let triangles = world_triangles(&asset).unwrap();
    assert!((350..=410).contains(&triangles.len()), "{report}");
    assert!(gap(&triangles) > 0.0008, "{}", gap(&triangles));
}
