//! Small models built in code.
#![allow(dead_code)]

use std::path::PathBuf;

use glam::Vec3;
use gltf_kit::{
    Animation, AnimationSampler, Asset, Channel, ChannelTarget, Component, Element, Format, Image,
    Index, Material, Mesh, Node, PbrMetallicRoughness, Primitive, Scene, Skin, Texture,
    TextureInfo, ARRAY_BUFFER,
};

/// An empty folder for one test.
pub fn folder(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("meshcook-{name}"));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

pub struct Grid {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub coordinates: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
}

/// A sphere of radius 1 with a texture seam.
pub fn sphere(columns: u32, rows: u32) -> Grid {
    let mut grid = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    for row in 0..=rows {
        for column in 0..=columns {
            let (u, v) = (column as f32 / columns as f32, row as f32 / rows as f32);
            // The last column repeats the first exactly.
            let turn = (column % columns) as f32 / columns as f32 * std::f32::consts::TAU;
            let (sin, cos) = (v * std::f32::consts::PI).sin_cos();
            let sin = if row == 0 || row == rows { 0.0 } else { sin };
            let point = [sin * turn.cos(), cos, -sin * turn.sin()];
            grid.positions.push(point);
            grid.normals.push(point);
            grid.coordinates.push([u, v]);
        }
    }
    for row in 0..rows {
        for column in 0..columns {
            let a = row * (columns + 1) + column;
            let (b, c, d) = (a + 1, a + columns + 1, a + columns + 2);
            if row > 0 {
                grid.indices.extend([a, c, b]);
            }
            if row + 1 < rows {
                grid.indices.extend([b, c, d]);
            }
        }
    }
    grid
}

/// A sheet from -1 to 1 whose middle hangs down, with `steps` squares along
/// each side. Its upper side comes first, then the lower one, then the rim.
pub fn plate(steps: u32, thickness: f32) -> Grid {
    let mut grid = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    let place = |x: u32, z: u32, top: bool| {
        let [x, z] = [x, z].map(|v| v as f32 / steps as f32 * 2.0 - 1.0);
        let low = if top { 0.0 } else { thickness };
        [x, 0.1 * (x * x + z * z) - low, z]
    };
    for top in [true, false] {
        let first = grid.positions.len() as u32;
        for z in 0..=steps {
            for x in 0..=steps {
                let [px, y, pz] = place(x, z, top);
                grid.positions.push([px, y, pz]);
                let up = if top { 1.0 } else { -1.0 };
                let length = (1.0 + 0.04 * (px * px + pz * pz)).sqrt();
                let normal = [-0.2 * px, 1.0, -0.2 * pz].map(|v| v * up / length);
                grid.normals.push(normal);
                grid.coordinates.push([px, pz]);
            }
        }
        for z in 0..steps {
            for x in 0..steps {
                let a = first + z * (steps + 1) + x;
                let [b, c, d] = [a + 1, a + steps + 2, a + steps + 1];
                let corners = if top {
                    [a, c, b, a, d, c]
                } else {
                    [a, b, c, a, c, d]
                };
                grid.indices.extend(corners);
            }
        }
    }
    for side in 0..4 {
        let corner = |step: u32| match side {
            0 => (step, steps),
            1 => (steps, steps - step),
            2 => (steps - step, 0),
            _ => (0, step),
        };
        let normal = [
            [0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0],
            [-1.0, 0.0, 0.0],
        ][side];
        for step in 0..steps {
            let first = grid.positions.len() as u32;
            for (step, top) in [
                (step, false),
                (step + 1, false),
                (step + 1, true),
                (step, true),
            ] {
                let (x, z) = corner(step);
                grid.positions.push(place(x, z, top));
                grid.normals.push(normal);
                grid.coordinates.push([0.0, 0.0]);
            }
            let corners = [0, 1, 2, 0, 2, 3].map(|corner| first + corner);
            grid.indices.extend(corners);
        }
    }
    grid
}

/// How close triangles come to others that face the opposite way.
pub fn gap(triangles: &[[Vec3; 3]]) -> f32 {
    let normal = |[a, b, c]: [Vec3; 3]| (b - a).cross(c - a).normalize_or_zero();
    let mut gap = f32::INFINITY;
    for triangle in triangles {
        let own = normal(*triangle);
        let middle = (triangle[0] + triangle[1] + triangle[2]) / 3.0;
        for other in triangles
            .iter()
            .filter(|other| normal(**other).dot(own) < -0.9)
        {
            let facing = normal(*other);
            // The middle, seen from above, is on the inner side of each edge.
            let inside = (0..3).all(|i| {
                let edge = other[(i + 1) % 3] - other[i];
                edge.cross(middle - other[i]).dot(facing) >= 0.0
            });
            if inside {
                // Positive while the other side is behind this one.
                gap = gap.min((middle - other[0]).dot(facing) / own.dot(facing));
            }
        }
    }
    gap
}

/// Adds a mesh with one primitive for each slice of the triangles.
pub fn add_mesh(asset: &mut Asset, grid: &Grid, parts: usize) -> Index<Mesh> {
    let vertex = Some(ARRAY_BUFFER);
    let position = asset.add_vectors(&grid.positions, vertex, true).unwrap();
    let normal = asset.add_vectors(&grid.normals, vertex, false).unwrap();
    let coordinate = asset.add_vectors(&grid.coordinates, vertex, false).unwrap();
    let size = (grid.indices.len() / 3).div_ceil(parts) * 3;
    let mut primitives = Vec::new();
    for part in grid.indices.chunks(size) {
        let material = asset.document.push(Material {
            name: Some(format!("material {}", primitives.len())),
            ..Material::default()
        });
        primitives.push(Primitive {
            attributes: [
                ("POSITION".to_owned(), position),
                ("NORMAL".to_owned(), normal),
                ("TEXCOORD_0".to_owned(), coordinate),
            ]
            .into_iter()
            .collect(),
            indices: Some(asset.add_indices(part).unwrap()),
            material: Some(material),
            ..Primitive::default()
        });
    }
    asset.document.push(Mesh {
        primitives,
        ..Mesh::default()
    })
}

/// Puts meshes into a scene, each on a node of its own.
pub fn show(asset: &mut Asset, meshes: &[(Index<Mesh>, [f64; 3])]) {
    let doc = &mut asset.document;
    let nodes = meshes
        .iter()
        .map(|(mesh, translation)| {
            doc.push(Node {
                mesh: Some(*mesh),
                translation: Some(*translation),
                ..Node::default()
            })
        })
        .collect();
    let scene = doc.push(Scene {
        nodes,
        ..Scene::default()
    });
    doc.scene = Some(scene);
}

/// A sphere of two materials.
pub fn ball(columns: u32, rows: u32) -> Asset {
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &sphere(columns, rows), 2);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset
}

/// A checkered PNG.
pub fn picture(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        let light = if (x / 8 + y / 8) % 2 == 0 { 230 } else { 40 };
        image::Rgb([light, (x * 255 / width) as u8, 90])
    });
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

/// Gives every material a base colour picture.
pub fn paint(asset: &mut Asset, png: &[u8]) {
    let image = asset.document.push(Image {
        name: Some("paint".into()),
        ..Image::default()
    });
    asset.set_image(image, "image/png", png).unwrap();
    let texture = asset.document.push(Texture {
        source: Some(image),
        ..Texture::default()
    });
    for material in &mut asset.document.materials {
        material.pbr_metallic_roughness = Some(PbrMetallicRoughness {
            base_color_texture: Some(TextureInfo {
                index: texture,
                ..TextureInfo::default()
            }),
            ..PbrMetallicRoughness::default()
        });
    }
}

/// A ball whose upper half follows a joint that tilts, with one morph target
/// and animations of both.
pub fn creature() -> Asset {
    let mut asset = Asset::new("test");
    let grid = sphere(48, 32);
    let mesh = add_mesh(&mut asset, &grid, 1);
    let vertex = Some(ARRAY_BUFFER);
    let joints: Vec<u8> = grid.positions.iter().flat_map(|_| [0u8, 1, 0, 0]).collect();
    let format = Format {
        component: Component::U8,
        element: Element::Vec4,
        normalized: false,
    };
    let joints = asset.add_accessor(format, &joints, vertex, false).unwrap();
    let weights: Vec<[f32; 4]> = grid
        .positions
        .iter()
        .map(|p| {
            let upper = (p[1] * 0.5 + 0.5).clamp(0.0, 1.0);
            [1.0 - upper, upper, 0.0, 0.0]
        })
        .collect();
    let weights = asset.add_vectors(&weights, vertex, false).unwrap();
    let bulge: Vec<[f32; 3]> = grid
        .positions
        .iter()
        .map(|p| [0.0, 0.0, if p[2] > 0.5 { 0.3 } else { 0.0 }])
        .collect();
    let bulge = asset.add_vectors(&bulge, vertex, true).unwrap();
    let times = asset.add_vectors(&[[0.0f32], [1.0]], None, true).unwrap();
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let turns = [[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, half, half]];
    let turns = asset.add_vectors(&turns, None, false).unwrap();
    let strengths = asset.add_vectors(&[[0.0f32], [1.0]], None, false).unwrap();

    let doc = &mut asset.document;
    let primitive = &mut doc[mesh].primitives[0];
    primitive.attributes.insert("JOINTS_0".into(), joints);
    primitive.attributes.insert("WEIGHTS_0".into(), weights);
    primitive.targets = vec![[("POSITION".to_owned(), bulge)].into_iter().collect()];
    let tip = doc.push(Node {
        name: Some("tip".into()),
        ..Node::default()
    });
    let base = doc.push(Node {
        name: Some("base".into()),
        children: vec![tip],
        ..Node::default()
    });
    let skin = doc.push(Skin {
        joints: vec![base, tip],
        ..Skin::default()
    });
    let body = doc.push(Node {
        name: Some("body".into()),
        mesh: Some(mesh),
        skin: Some(skin),
        weights: vec![0.25],
        ..Node::default()
    });
    let channel = |sampler, node, path: &str| Channel {
        sampler,
        target: ChannelTarget {
            node: Some(node),
            path: path.into(),
            ..ChannelTarget::default()
        },
        ..Channel::default()
    };
    let sampler = |output| AnimationSampler {
        input: times,
        output,
        ..AnimationSampler::default()
    };
    doc.push(Animation {
        name: Some("nod".into()),
        channels: vec![channel(0, tip, "rotation"), channel(1, body, "weights")],
        samplers: vec![sampler(turns), sampler(strengths)],
        ..Animation::default()
    });
    let scene = doc.push(Scene {
        nodes: vec![base, body],
        ..Scene::default()
    });
    doc.scene = Some(scene);
    asset
}
