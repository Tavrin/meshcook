//! What `repair` promises.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use common::{add_mesh, creature, folder, show, sphere, Grid};
use glam::Vec3;
use gltf_kit::{Asset, Component, Element, Format, Node, Primitive, Skin, ARRAY_BUFFER};
use meshcook::commands::Access;
use meshcook::repair::Repair;
use meshcook::scene::world_triangles;
use meshcook::stats::Stats;
use serde_json::{json, Value};

fn repair(folder: &Path) -> Value {
    repair_up_to(folder, None)
}

fn repair_up_to(folder: &Path, max_hole: Option<usize>) -> Value {
    let options = json!({ "input": "in.glb", "output": "out.glb", "max_hole": max_hole });
    let options: Repair = serde_json::from_value(options).unwrap();
    let report = options.run(&Access::below(folder).unwrap()).unwrap();
    serde_json::to_value(report).unwrap()
}

/// A cube of side 2 with a normal of its own for each side.
fn cube() -> Grid {
    let mut grid = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    for side in 0..6 {
        let sign = if side % 2 == 0 { 1.0 } else { -1.0 };
        let axis = side / 2;
        let start = grid.positions.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let mut point = [0.0; 3];
            point[axis] = sign;
            point[(axis + 1) % 3] = u * sign;
            point[(axis + 2) % 3] = v;
            let mut normal = [0.0; 3];
            normal[axis] = sign;
            grid.positions.push(point);
            grid.normals.push(normal);
            grid.coordinates.push([u * 0.5 + 0.5, v * 0.5 + 0.5]);
        }
        let corners = [0, 1, 2, 0, 2, 3].map(|corner| start + corner);
        grid.indices.extend(corners);
    }
    grid
}

#[test]
fn a_broken_cube_comes_back_closed_and_consistent() {
    let folder = folder("broken-cube");
    let mut grid = cube();
    let doubled = grid.indices[6..9].to_vec();
    grid.indices.swap(13, 14);
    grid.indices.truncate(30);
    grid.indices.extend(doubled);
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();

    let report = repair_up_to(&folder, Some(4));
    let done = &report["done"];
    assert_eq!(done["duplicates_removed"], 1, "{report}");
    assert_eq!(done["triangles_turned"], 1, "{report}");
    assert_eq!(done["holes_filled"], 1, "{report}");
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    assert!(asset.validate().is_valid());
    let stats = Stats::new(&asset).unwrap();
    assert_eq!((stats.triangles, stats.open_edges), (12, 0));
    // All sides face outwards: the volume is that of the cube.
    let volume: f32 = world_triangles(&asset)
        .unwrap()
        .iter()
        .map(|[a, b, c]| a.dot(b.cross(*c)) / 6.0)
        .sum();
    assert!((volume - 8.0).abs() < 1e-4, "{volume}");
    // Nor did the hard edges become round.
    let normals = &asset.document.meshes[0].primitives[0].attributes["NORMAL"];
    for normal in asset.read_vectors::<3>(*normals).unwrap() {
        assert!(normal.iter().any(|v| v.abs() > 0.999), "{normal:?}");
    }
}

#[test]
fn a_clean_model_keeps_its_geometry() {
    let mut hard = Asset::new("test");
    let mesh = add_mesh(&mut hard, &cube(), 2);
    show(&mut hard, &[(mesh, [0.0; 3])]);
    // Two points of the creature are used by nothing, which is not geometry.
    for (name, asset, unused) in [("cube", hard, 0), ("creature", creature(), 2)] {
        let folder = folder(&format!("clean-{name}"));
        asset.save(folder.join("in.glb")).unwrap();
        let report = repair(&folder);
        for (what, count) in report["done"].as_object().unwrap() {
            let wanted = if what == "vertices_removed" {
                unused
            } else {
                0
            };
            assert_eq!(count.as_f64(), Some(f64::from(wanted)), "{report}");
        }
        let after = Asset::open(folder.join("out.glb")).unwrap();
        assert_eq!(asset.document.meshes.len(), after.document.meshes.len());
        for (a, b) in asset.document.meshes.iter().zip(&after.document.meshes) {
            assert_eq!(a.primitives.len(), b.primitives.len());
            for (a, b) in a.primitives.iter().zip(&b.primitives) {
                assert_eq!(corners(&asset, a), corners(&after, b), "{name}");
            }
        }
    }
}

/// The bytes of every attribute, corner by corner.
fn corners(asset: &Asset, primitive: &Primitive) -> Vec<(String, Vec<u8>)> {
    let indices = asset.read_triangles(primitive).unwrap().unwrap();
    let lists = std::iter::once(&primitive.attributes).chain(&primitive.targets);
    let mut all = Vec::new();
    for (name, accessor) in lists.flatten() {
        let bytes = asset.packed(*accessor).unwrap();
        let size = bytes.len() / asset.document[*accessor].count as usize;
        let corners = indices.iter().map(|index| *index as usize * size);
        let bytes = corners.flat_map(|start| bytes[start..start + size].to_vec());
        all.push((name.clone(), bytes.collect()));
    }
    all
}

#[test]
fn a_cap_cut_out_of_a_ball_is_filled_round() {
    let folder = folder("cap");
    let mut asset = creature();
    let primitive = asset.document.meshes[0].primitives[0].clone();
    let points = primitive.attributes["POSITION"];
    let points = asset.read_vectors::<3>(points).unwrap();
    // Within 34 degrees of the top.
    let indices = asset.read_triangles(&primitive).unwrap().unwrap();
    let cap = |corners: &&[u32; 3]| corners.iter().all(|v| points[*v as usize][1] > 0.83);
    let rest = indices.as_chunks::<3>().0.iter().filter(|t| !cap(t));
    let rest: Vec<u32> = rest.flatten().copied().collect();
    let rest = asset.add_indices(&rest).unwrap();
    asset.document.meshes[0].primitives[0].indices = Some(rest);
    asset.save(folder.join("in.glb")).unwrap();

    let report = repair_up_to(&folder, Some(48));
    assert_eq!(report["done"]["holes_filled"], 1, "{report}");
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    assert!(asset.validate().is_valid());
    assert_eq!(Stats::new(&asset).unwrap().open_edges, 0);
    let primitive = &asset.document.meshes[0].primitives[0];
    let read = |name: &str| primitive.attributes[name];
    let points = asset.read_vectors::<3>(read("POSITION")).unwrap();
    let normals = asset.read_vectors::<3>(read("NORMAL")).unwrap();
    let weights = asset.read_vectors::<4>(read("WEIGHTS_0")).unwrap();
    let joints = asset.packed(read("JOINTS_0")).unwrap();
    let flat = 1.0 - (6.0 * std::f32::consts::PI / 32.0).cos();
    let mut inside = 0;
    for (i, point) in points.iter().enumerate().filter(|(_, p)| p[1] > 0.84) {
        let point = Vec3::from_array(*point);
        let away = (point.length() - 1.0).abs();
        assert!(away < flat / 2.0, "{away} of {flat} at {point}");
        let normal = Vec3::from_array(normals[i]);
        assert!(normal.dot(point.normalize()) > 0.9, "{normal} at {point}");
        // The upper joint moves the top.
        let weight: f32 = (0..4)
            .filter(|slot| joints[i * 4 + slot] == 1)
            .map(|slot| weights[i][slot])
            .sum();
        assert!(weight > 0.85, "{:?}", weights[i]);
        inside += usize::from(point.x.hypot(point.z) < 0.2);
    }
    assert!(inside > 0);
}

#[test]
fn a_small_hole_closes_and_the_mouth_of_a_cup_stays_open() {
    let folder = folder("cup");
    let mut grid = sphere(40, 120);
    // The lower tip is a hole of 40 edges, the upper half the mouth.
    let first = grid.indices.len() / 2;
    grid.indices.drain(..first);
    grid.indices.truncate(grid.indices.len() - 3 * 40);
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join("in.glb")).unwrap();

    let report = repair(&folder);
    let left = &report["left"];
    assert_eq!(report["done"]["holes_filled"], 1, "{report}");
    assert_eq!(report["open_edges_before"], 80, "{report}");
    assert_eq!(report["open_edges_after"], 40, "{report}");
    assert_eq!(
        (&left["large_holes"], &left["largest_hole"]),
        (&json!(1), &json!(40))
    );
    let width = left["largest_hole_width"].as_f64().unwrap();
    assert!((width - 2.0).abs() < 1e-3, "{report}");
    let notes = report["notes"].to_string();
    assert!(
        notes.contains("40 edges and is 2.000 m wide; use --max-hole 40"),
        "{notes}"
    );

    let report = repair_up_to(&folder, Some(40));
    assert_eq!(report["open_edges_after"], 0, "{report}");
}

/// A model of one mesh whose vertices have no normals.
fn bare(points: Vec<[f32; 3]>, indices: Vec<u32>) -> Asset {
    let count = points.len();
    let grid = Grid {
        positions: points,
        normals: vec![[0.0, 1.0, 0.0]; count],
        coordinates: vec![[0.0; 2]; count],
        indices,
    };
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 1);
    let primitive = &mut asset.document[mesh].primitives[0];
    primitive.attributes.shift_remove("NORMAL");
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset
}

/// Turns a line of radii and heights around the vertical axis. From the top
/// down the surface faces outwards.
fn lathe(line: &[(f32, f32)], sides: u32) -> (Vec<[f32; 3]>, Vec<u32>) {
    let mut points = Vec::new();
    let mut indices = Vec::new();
    for (row, (radius, height)) in line.iter().enumerate() {
        for side in 0..sides {
            let (sin, cos) = (side as f32 / sides as f32 * std::f32::consts::TAU).sin_cos();
            points.push([radius * cos, *height, -radius * sin]);
            if row > 0 {
                let c = row as u32 * sides + side;
                let d = row as u32 * sides + (side + 1) % sides;
                let (a, b) = (c - sides, d - sides);
                indices.extend([a, c, b, b, c, d]);
            }
        }
    }
    (points, indices)
}

/// Repairs a model and gives its report and the result.
fn repaired(name: &str, asset: &mut Asset, max_hole: Option<usize>) -> (Value, Asset) {
    let folder = folder(name);
    asset.save(folder.join("in.glb")).unwrap();
    let report = repair_up_to(&folder, max_hole);
    let after = Asset::open(folder.join("out.glb")).unwrap();
    assert!(after.validate().is_valid());
    (report, after)
}

#[test]
fn openings_stay_open_whatever_their_number_of_edges() {
    let mut open_box = cube();
    open_box.indices.truncate(30);
    let sheet = |line: &[[f32; 2]]| {
        let points = line
            .iter()
            .flat_map(|[x, y]| [[*x, *y, 0.0], [*x, *y, 3.0]]);
        let quads = (0..line.len() as u32 - 1).flat_map(|i| {
            let [a, b, c, d] = [0, 1, 2, 3].map(|corner| 2 * i + corner);
            [a, b, c, c, b, d]
        });
        (points.collect::<Vec<_>>(), quads.collect::<Vec<_>>())
    };
    let curl: Vec<[f32; 2]> = (0..=12)
        .map(|i| (i as f32 * 22.5).to_radians().sin_cos().into())
        .collect();
    let channel = [[-0.5, 1.0], [-0.5, 0.0], [0.5, 0.0], [0.5, 1.0]];
    let shapes = [
        ("pipe-8", lathe(&[(1.0, 2.0), (1.0, -2.0)], 8)),
        ("pipe-24", lathe(&[(1.0, 2.0), (1.0, -2.0)], 24)),
        // The opening is 2 % as wide as the whole.
        ("nozzle", lathe(&[(0.02, 1.0), (0.1, 0.9), (0.1, -1.0)], 24)),
        ("hole-in-a-disc", lathe(&[(0.02, 0.0), (1.0, 0.0)], 16)),
        (
            "wall-without-ring",
            lathe(&[(1.0, 1.0), (1.0, -1.0), (0.8, -1.0), (0.8, 1.0)], 12),
        ),
        ("box", (open_box.positions, open_box.indices)),
        ("channel", sheet(&channel)),
        ("curl", sheet(&curl)),
    ];
    for (name, (points, indices)) in shapes {
        let triangles = indices.len() / 3;
        let (report, after) = repaired(name, &mut bare(points, indices), None);
        assert_eq!(report["done"]["holes_filled"], 0, "{name} {report}");
        assert_eq!(report["done"]["triangles_turned"], 0, "{name} {report}");
        assert_eq!(Stats::new(&after).unwrap().triangles, triangles as u64);
    }
}

#[test]
fn a_report_tells_the_width_of_the_holes_filled() {
    let mut grid = sphere(96, 64);
    let corners = [grid.indices[3000], grid.indices[3001], grid.indices[3002]];
    let [a, b, c] = corners.map(|vertex| Vec3::from_array(grid.positions[vertex as usize]));
    let wide = a.distance(b).max(b.distance(c)).max(c.distance(a));
    grid.indices.drain(3000..3003);
    let (report, _) = repaired("widest", &mut bare(grid.positions, grid.indices), None);
    assert_eq!(report["done"]["holes_filled"], 1, "{report}");
    let width = report["done"]["widest_filled"].as_f64().unwrap();
    assert!((width - f64::from(wide)).abs() < 1e-3, "{width} {wide}");
}

#[test]
fn the_two_rims_of_a_wall_get_no_lids() {
    let line = [(1.0, 1.0), (1.0, -1.0), (0.8, -1.0), (0.8, 1.0)];
    let (points, indices) = lathe(&line, 32);
    let (report, _) = repaired("rims", &mut bare(points, indices), Some(40));
    assert_eq!(report["done"]["holes_filled"], 0, "{report}");
    assert_eq!(report["left"]["odd_holes"], 2, "{report}");
}

#[test]
fn normals_say_which_side_is_the_front() {
    // A room, seen from inside.
    let mut room = sphere(24, 16);
    for corners in room.indices.as_chunks_mut::<3>().0 {
        corners.swap(1, 2);
    }
    let mut without = bare(room.positions.clone(), room.indices.clone());
    let (report, _) = repaired("room-bare", &mut without, None);
    let all = room.indices.len() / 3;
    assert_eq!(report["done"]["triangles_turned"], all, "{report}");
    for value in room.normals.iter_mut().flatten() {
        *value = -*value;
    }
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &room, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let (report, _) = repaired("room", &mut asset, None);
    assert_eq!(report["done"]["triangles_turned"], 0, "{report}");

    // Four squares in a row, of which the last shows its other side.
    let mut row = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    for i in 0..4u32 {
        let x = i as f32;
        let corners = [[x, 0.0], [x + 1.0, 0.0], [x + 1.0, 1.0], [x, 1.0]];
        row.positions.extend(corners.map(|[x, y]| [x, y, 0.0]));
        let side = if i < 3 { 1.0 } else { -1.0 };
        row.normals.extend([[0.0, 0.0, side]; 4]);
        row.coordinates.extend(corners);
        let corners = if i < 3 {
            [0, 1, 2, 0, 2, 3]
        } else {
            [0, 2, 1, 0, 3, 2]
        };
        row.indices.extend(corners.map(|corner| i * 4 + corner));
    }
    // This one contradicts its normals.
    row.indices.swap(1, 2);
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &row, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let (report, after) = repaired("row", &mut asset, None);
    assert_eq!(report["done"]["triangles_turned"], 1, "{report}");
    for [a, b, c] in world_triangles(&after).unwrap() {
        let is_last = (a.x + b.x + c.x) / 3.0 > 3.0;
        let up = (b - a).cross(c - a).z > 0.0;
        assert!(up != is_last, "{a} {b} {c}");
    }
}

#[test]
fn a_strip_that_opens_in_motion_stays() {
    // Two squares that touch, and between them a strip without area.
    let points: Vec<[f32; 3]> = [0.0, 1.0f32]
        .into_iter()
        .flat_map(|y| [[0.0, y], [1.0, y], [1.0, y + 1.0], [0.0, y + 1.0]])
        .map(|[x, y]| [x, y, 0.0])
        .collect();
    let indices = vec![0, 1, 2, 0, 2, 3, 3, 2, 5, 3, 5, 4, 4, 5, 6, 4, 6, 7];
    let (report, _) = repaired("strip", &mut bare(points.clone(), indices.clone()), None);
    assert_eq!(report["done"]["flat_removed"], 2, "{report}");

    let vertex = Some(ARRAY_BUFFER);
    let mut asset = bare(points.clone(), indices.clone());
    let rise: Vec<[f32; 3]> = (0..8)
        .map(|i| [0.0, if i < 4 { 0.0 } else { 1.0 }, 0.0])
        .collect();
    let rise = asset.add_vectors(&rise, vertex, true).unwrap();
    let target = [("POSITION".to_owned(), rise)].into_iter().collect();
    asset.document.meshes[0].primitives[0].targets = vec![target];
    let (report, _) = repaired("strip-morph", &mut asset, None);
    assert_eq!(report["done"]["flat_removed"], 0, "{report}");

    // The upper square follows another joint.
    let mut asset = bare(points, indices);
    let format = Format {
        component: Component::U8,
        element: Element::Vec4,
        normalized: false,
    };
    let joints: Vec<u8> = (0..8).flat_map(|i| [i / 4, 0, 0, 0]).collect();
    let joints = asset.add_accessor(format, &joints, vertex, false).unwrap();
    let weights = [[1.0f32, 0.0, 0.0, 0.0]; 8];
    let weights = asset.add_vectors(&weights, vertex, false).unwrap();
    let doc = &mut asset.document;
    let attributes = &mut doc.meshes[0].primitives[0].attributes;
    attributes.insert("JOINTS_0".into(), joints);
    attributes.insert("WEIGHTS_0".into(), weights);
    let tip = doc.push(Node::default());
    let base = doc.push(Node {
        children: vec![tip],
        ..Node::default()
    });
    doc.scenes[0].nodes.push(base);
    let skin = doc.push(Skin {
        joints: vec![base, tip],
        ..Skin::default()
    });
    doc.nodes[0].skin = Some(skin);
    let (report, _) = repaired("strip-skin", &mut asset, None);
    assert_eq!(report["done"]["flat_removed"], 0, "{report}");
}

#[test]
fn a_patch_never_cuts_through_what_lies_behind() {
    let mut outer = sphere(48, 32);
    let points = outer.positions.clone();
    let triangles = outer.indices.as_chunks::<3>().0.iter();
    // A wide opening at the top.
    let rest = triangles.filter(|t| t.iter().any(|v| points[*v as usize][1] < 0.25));
    outer.indices = rest.flatten().copied().collect();
    let mut alone = bare(outer.positions.clone(), outer.indices.clone());
    let (report, _) = repaired("wide", &mut alone, Some(100));
    assert_eq!(report["done"]["holes_filled"], 1, "{report}");

    let inner = sphere(48, 32);
    let start = outer.positions.len() as u32;
    let points = inner.positions.iter().map(|p| p.map(|v| v * 0.8));
    outer.positions.extend(points);
    outer
        .indices
        .extend(inner.indices.iter().map(|v| start + v));
    let mut both = bare(outer.positions, outer.indices);
    let (report, _) = repaired("wide-core", &mut both, Some(100));
    assert_eq!(report["done"]["holes_filled"], 0, "{report}");
    assert_eq!(report["left"]["odd_holes"], 1, "{report}");
}

#[test]
fn two_holes_with_the_same_corners_get_different_diagonals() {
    // The rim of a card without front and back. They share two corners, which
    // are close to each other.
    let points = vec![
        [-0.5, 0.0, 0.0],
        [0.5, 0.0, 0.0],
        [0.0, -1.0, 0.05],
        [0.0, 1.0, 0.05],
        [0.0, -1.0, -0.05],
        [0.0, 1.0, -0.05],
    ];
    let indices = vec![0, 4, 2, 1, 5, 3, 2, 4, 1, 3, 5, 0];
    let (report, after) = repaired("card", &mut bare(points, indices), Some(4));
    assert_eq!(report["done"]["holes_filled"], 2, "{report}");
    let mut edges: HashMap<[String; 2], usize> = HashMap::new();
    for corners in world_triangles(&after).unwrap() {
        let corners = corners.map(|corner| format!("{corner:.3}"));
        for i in 0..3 {
            let mut edge = [corners[i].clone(), corners[(i + 1) % 3].clone()];
            edge.sort();
            *edges.entry(edge).or_default() += 1;
        }
    }
    assert!(edges.values().all(|users| *users == 2), "{edges:?}");
}

/// Pyramids with their inside out, side by side or each around the last.
fn pyramids(count: u32, nested: bool) -> Asset {
    let corners = [
        [1.0, 1.0, 1.0],
        [-1.0, -1.0, 1.0],
        [-1.0, 1.0, -1.0],
        [1.0, -1.0, -1.0],
    ];
    let mut points = Vec::new();
    let mut indices = Vec::new();
    for i in 0..count {
        let (size, x, z) = if nested {
            (1.0 + i as f32, 0.0, 0.0)
        } else {
            (1.0, (i % 300) as f32 * 3.0, (i / 300) as f32 * 3.0)
        };
        let start = points.len() as u32;
        points.extend(corners.map(|[a, b, c]| [a * size + x, b * size, c * size + z]));
        let sides = [0, 1, 2, 0, 3, 1, 0, 2, 3, 1, 3, 2];
        indices.extend(sides.map(|corner| start + corner));
    }
    bare(points, indices)
}

#[test]
fn many_parts_turn_outwards_in_good_time() {
    // Every other one is the wall of a hollow in the one around it.
    let (report, after) = repaired("nested", &mut pyramids(5, true), None);
    let triangles = world_triangles(&after).unwrap();
    let volume = |[a, b, c]: &[Vec3; 3]| a.dot(b.cross(*c));
    let mut signs: Vec<(f32, bool)> = triangles
        .as_chunks::<4>()
        .0
        .iter()
        .map(|t| (t[0][0].length(), t.iter().map(volume).sum::<f32>() > 0.0))
        .collect();
    signs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let signs: Vec<bool> = signs.into_iter().map(|(_, sign)| sign).collect();
    assert_eq!(signs, [true, false, true, false, true], "{report}");

    // Looking at all others for each one took minutes.
    let start = Instant::now();
    for (name, nested) in [("scattered", false), ("nested-many", true)] {
        let (report, _) = repaired(name, &mut pyramids(100_000, nested), None);
        let turned = if nested { 200_000 } else { 400_000 };
        assert_eq!(report["done"]["triangles_turned"], turned, "{report}");
    }
    assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
}

#[test]
fn a_tiny_distance_to_join_is_no_slower() {
    let points = (0..70_000u32).flat_map(|i| {
        let (x, y) = ((i % 300) as f32 * 3.0, (i / 300) as f32 * 3.0);
        [[x, y, 1.0], [x + 1.0, y, 1.0], [x, y + 1.0, 1.0]]
    });
    let points: Vec<[f32; 3]> = points.collect();
    let indices = (0..points.len() as u32).collect();
    let folder = folder("tiny-join");
    bare(points, indices).save(folder.join("in.glb")).unwrap();
    let options = json!({ "input": "in.glb", "output": "out.glb", "join": 1e-30 });
    let options: Repair = serde_json::from_value(options).unwrap();
    let start = Instant::now();
    let report = options.run(&Access::below(&folder).unwrap()).unwrap();
    assert_eq!(report.done.points_joined, 0);
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
}

#[test]
fn a_ball_with_missing_triangles_is_closed() {
    for percent in [2, 10, 20] {
        let mut grid = sphere(120, 80);
        let mut state = 7u32;
        let triangles = grid.indices.as_chunks::<3>().0.iter().copied();
        let rest = triangles.filter(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % 100 >= percent
        });
        grid.indices = rest.collect::<Vec<_>>().concat();
        let name = format!("missing-{percent}");
        let mut asset = bare(grid.positions, grid.indices);
        let (report, _) = repaired(&name, &mut asset, Some(1000));
        // Triangles that lost all their neighbours have an open border.
        let borders = report["left"]["borders"].as_u64().unwrap();
        let open = report["open_edges_after"].as_u64().unwrap();
        assert!(open == 3 * borders && borders < 5, "{percent} {report}");
        // Without a number all that is narrow is closed.
        let (report, after) = repaired(&name, &mut asset, None);
        let edges = |name: &str| report[name].as_f64().unwrap();
        let left = edges("open_edges_after") / edges("open_edges_before");
        assert!(left < 0.5, "{percent} {report}");
        assert!(percent > 2 || left < 0.01, "{report}");
        for [a, b, c] in world_triangles(&after).unwrap() {
            assert!((b - a).cross(c - a).dot(a + b + c) > 0.0, "{a} {b} {c}");
        }
    }
}
