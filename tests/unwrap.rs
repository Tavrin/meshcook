//! What `unwrap` promises.

mod common;

use std::path::Path;

use common::{add_mesh, creature, folder, paint, picture, show, sphere, Grid};
use glam::Vec2;
use gltf_kit::{Asset, Index, TextureInfo};
use meshcook::commands::Access;
use meshcook::unwrap::Unwrap;
use serde_json::{json, Value};

fn unwrap(folder: &Path, options: Value) -> meshcook::error::Result<Value> {
    let mut all = json!({ "input": "in.glb", "output": "out.glb" });
    for (name, value) in options.as_object().unwrap() {
        all[name] = value.clone();
    }
    let options: Unwrap = serde_json::from_value(all).unwrap();
    let report = options.run(&Access::below(folder)?)?;
    Ok(serde_json::to_value(report).unwrap())
}

/// The share of the picture that set 1 covers, with no pixel twice.
fn covered(asset: &Asset, size: usize) -> f64 {
    let mut covered = vec![false; size * size];
    for primitive in asset
        .document
        .meshes
        .iter()
        .flat_map(|mesh| &mesh.primitives)
    {
        let set = primitive.attributes["TEXCOORD_1"];
        let set = asset.read_vectors::<2>(set).unwrap();
        assert!(set.iter().flatten().all(|v| (0.0..=1.0).contains(v)));
        let indices = asset.read_triangles(primitive).unwrap().unwrap();
        for corners in indices.as_chunks::<3>().0 {
            let [a, b, c] = corners.map(|v| Vec2::from_array(set[v as usize]) * size as f32);
            let area = (b - a).perp_dot(c - a);
            let (low, high) = (a.min(b).min(c), a.max(b).max(c));
            for y in low.y as usize..=(high.y as usize).min(size - 1) {
                for x in low.x as usize..=(high.x as usize).min(size - 1) {
                    let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
                    let sides = [(a, b), (b, c), (c, a)];
                    let inside = |(a, b): (Vec2, Vec2)| (b - a).perp_dot(p - a) / area > 1e-3;
                    if sides.into_iter().all(inside) {
                        assert!(!covered[y * size + x], "two triangles at {x}, {y}");
                        covered[y * size + x] = true;
                    }
                }
            }
        }
    }
    covered.iter().filter(|c| **c).count() as f64 / covered.len() as f64
}

#[test]
fn no_two_triangles_overlap() {
    const SIZE: usize = 512;
    let folder = folder("unwrap");
    let mut asset = creature();
    let ball = add_mesh(&mut asset, &sphere(24, 16), 2);
    // One part has no coordinates at all.
    let primitive = &mut asset.document[ball].primitives[0];
    primitive.attributes.shift_remove("TEXCOORD_0");
    show(
        &mut asset,
        &[(Index::new(0), [0.0; 3]), (ball, [3.0, 0.0, 0.0])],
    );
    asset.save(folder.join("in.glb")).unwrap();

    // Without a choice the part without coordinates gets some.
    let report = unwrap(&folder, json!({})).unwrap();
    assert_eq!((&report["uv"], &report["parts"]), (&json!(0), &json!(1)));
    assert_eq!(report["parts_kept"], 2);

    let report = unwrap(&folder, json!({ "uv": 1, "size": SIZE })).unwrap();
    assert_eq!(report["parts"], 3, "{report}");
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    assert!(asset.validate().is_valid());
    let share = covered(&asset, SIZE);
    assert!(share > 0.4, "{share}");

    let error = unwrap(&folder, json!({ "size": 16384 })).unwrap_err();
    assert!(error.to_string().contains("8192"), "{error}");
}

#[test]
fn many_small_parts_fill_the_picture() {
    let folder = folder("many-parts");
    let mut asset = Asset::new("test");
    let ball = add_mesh(&mut asset, &sphere(8, 6), 1);
    // Copies with vertices of their own, so that each gets a place.
    let mut meshes = vec![(ball, [0.0; 3])];
    for i in 1..500 {
        let copy = add_mesh(&mut asset, &sphere(8, 6), 1);
        meshes.push((copy, [f64::from(i) * 3.0, 0.0, 0.0]));
    }
    show(&mut asset, &meshes);
    asset.save(folder.join("in.glb")).unwrap();

    let report = unwrap(&folder, json!({ "uv": 1, "size": 1024 })).unwrap();
    assert_eq!(report["padding"], 2, "{report}");
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    let share = covered(&asset, 1024);
    assert!(share > 0.4, "{share}");

    // What was asked for stays, however little is left.
    let report = unwrap(&folder, json!({ "uv": 1, "size": 1024, "padding": 4 })).unwrap();
    assert_eq!(report["padding"], 4, "{report}");
}

#[test]
fn coordinates_a_texture_uses_stay() {
    let folder = folder("sets");
    let mut asset = Asset::new("test");
    let grid = sphere(24, 16);
    let mesh = add_mesh(&mut asset, &grid, 1);
    let tangents = vec![[1.0f32, 0.0, 0.0, 1.0]; grid.positions.len()];
    let tangents = asset.add_vectors(&tangents, None, false).unwrap();
    let own: Vec<[f32; 2]> = grid.coordinates.iter().map(|uv| [uv[1], uv[0]]).collect();
    let own = asset.add_vectors(&own, None, false).unwrap();
    let attributes = &mut asset.document[mesh].primitives[0].attributes;
    attributes.insert("TANGENT".into(), tangents);
    attributes.insert("TEXCOORD_1".into(), own);
    paint(&mut asset, &picture(8, 8));
    asset.document.materials[0].normal_texture = Some(TextureInfo {
        tex_coord: Some(1),
        ..TextureInfo::default()
    });
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let after = || {
        let asset = Asset::open(folder.join("out.glb")).unwrap();
        assert!(asset.validate().is_valid());
        let attributes = asset.document.meshes[0].primitives[0].attributes.clone();
        (asset, attributes)
    };

    let report = unwrap(&folder, json!({})).unwrap();
    assert_eq!(report["uv"], 2, "{report}");
    assert!(report["notes"].to_string().contains("set 2"), "{report}");
    let (asset, attributes) = after();
    assert!(attributes.contains_key("TANGENT"));
    let [first, second] =
        ["TEXCOORD_0", "TEXCOORD_1"].map(|name| asset.read_vectors::<2>(attributes[name]).unwrap());
    let same = |(a, b): (&[f32; 2], &[f32; 2])| a[0] == b[1] && a[1] == b[0];
    assert!(first.iter().zip(&second).all(same));

    let report = unwrap(&folder, json!({ "uv": 1 })).unwrap();
    let notes = report["notes"].to_string();
    assert!(notes.contains("textures of 1 parts use set 1"), "{report}");
    assert!(!after().1.contains_key("TANGENT"));
}

#[test]
fn front_and_back_of_a_sheet_are_pieces_of_their_own() {
    let folder = folder("double-sided");
    // A tube, each side with its own triangles in the same place.
    let mut grid = sphere(32, 8);
    for (i, point) in grid.positions.iter_mut().enumerate() {
        let turn = (i % 33 % 32) as f32 / 32.0 * std::f32::consts::TAU;
        *point = [turn.cos(), 2.0 - (i / 33) as f32 * 0.5, -turn.sin()];
    }
    let back = grid.indices.as_chunks::<3>().0.iter();
    let back: Vec<u32> = back.flat_map(|[a, b, c]| [*a, *c, *b]).collect();
    grid.indices.extend(back);
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = unwrap(&folder, json!({ "size": 512 })).unwrap();
    let pieces = report["charts"].as_u64().unwrap();
    assert!(pieces <= 16, "{report}");
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    let share = covered(&asset, 512);
    assert!(share > 0.6, "{share}");
}

#[test]
fn what_gets_no_room_is_told() {
    let folder = folder("no-room");
    let model = |points: &[[f32; 3]]| {
        let grid = Grid {
            positions: points.to_vec(),
            normals: vec![[0.0, 0.0, 1.0]; points.len()],
            coordinates: vec![[0.0; 2]; points.len()],
            indices: (0..points.len() as u32).collect(),
        };
        let mut asset = Asset::new("test");
        let mesh = add_mesh(&mut asset, &grid, 1);
        show(&mut asset, &[(mesh, [0.0; 3])]);
        asset.save(folder.join("in.glb")).unwrap();
    };
    model(&[[0.0; 3], [1000.0, 0.0, 0.0], [0.0, 1e-4, 0.0]]);
    let error = unwrap(&folder, json!({})).unwrap_err().to_string();
    assert!(error.contains("no area"), "{error}");

    let near = [[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let far = near.map(|point| point.map(|v| 1e6 + v * 1e6));
    model(&[near, far].concat());
    let report = unwrap(&folder, json!({})).unwrap();
    let notes = report["notes"].to_string();
    assert!(notes.contains("1 triangles are too small"), "{report}");
}

#[test]
fn meshes_nothing_draws_take_no_room() {
    let folder = folder("unused");
    let mut asset = Asset::new("test");
    let ball = add_mesh(&mut asset, &sphere(24, 16), 1);
    add_mesh(&mut asset, &sphere(48, 32), 1);
    show(&mut asset, &[(ball, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();
    let report = unwrap(&folder, json!({ "size": 512 })).unwrap();
    assert_eq!(report["parts"], 1, "{report}");
    let share = covered(&Asset::open(folder.join("out.glb")).unwrap(), 512);
    let told = report["coverage"].as_f64().unwrap();
    assert!((share - told).abs() < 0.05, "{share} {told}");
}
