//! Collision shapes: boxes and convex hulls.

use std::collections::BTreeMap;

use clap::ValueEnum;
use glam::Vec3;
use gltf_kit::{Asset, Index, Mesh, Node, Primitive, Scene as GltfScene};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{fail, Result};
use crate::hull::{grown_hull, Hull};
use crate::import::need_scene;
use crate::scene::{bounds, world_triangles};
use crate::stats::pieces;
use crate::surface::Surface;

/// How the collision shape is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    /// One box around everything.
    Box,
    /// One convex hull around everything.
    Hull,
    /// One convex hull for each separate piece, so that gaps between pieces
    /// stay open.
    Pieces,
}

/// Limits of the shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// The shape.
    pub shape: Shape,
    /// Most corners of a hull.
    pub corners: usize,
    /// Most hulls; the smallest pieces join their neighbours.
    pub hulls: usize,
}

/// The shapes and how well they fit.
#[derive(Debug, Clone, Default)]
pub struct Collider {
    /// Convex shapes in world space.
    pub hulls: Vec<Hull>,
    /// The largest distance from the shapes to the model, in metres: how far
    /// away something can already be stopped.
    pub gap: f32,
}

impl Collider {
    /// Builds shapes around the posed model.
    pub fn new(asset: &Asset, options: Options) -> Result<Self> {
        let triangles = world_triangles(asset)?;
        let points = || triangles.iter().flatten().copied();
        let Some((low, high)) = bounds(points()) else {
            return Err(fail!("the model has no triangles to collide with"));
        };
        let hulls = match options.shape {
            Shape::Box => vec![box_hull(low, high)],
            Shape::Hull => vec![solid(&points().collect::<Vec<_>>(), options.corners)],
            Shape::Pieces => split(&triangles, options.hulls.max(1))
                .iter()
                .map(|points| solid(points, options.corners))
                .collect(),
        };
        let surface = Surface::new(triangles);
        let shapes = hulls
            .iter()
            .flat_map(|hull| {
                let corner = |i: u32| hull.points[i as usize];
                hull.triangles.iter().map(move |t| t.map(corner))
            })
            .collect();
        let samples = Surface::new(shapes).samples(4000);
        let gap = surface.distances(&samples).into_iter().fold(0.0, f32::max);
        Ok(Self { hulls, gap })
    }

    /// Triangles of all shapes.
    pub fn triangles(&self) -> usize {
        self.hulls.iter().map(|hull| hull.triangles.len()).sum()
    }

    /// The shapes as a file of their own.
    pub fn to_asset(&self, name: &str) -> Result<Asset> {
        let mut asset = Asset::new(concat!("meshcook ", env!("CARGO_PKG_VERSION")));
        let nodes = self.add_nodes(&mut asset, name)?;
        let doc = &mut asset.document;
        let scene = doc.push(GltfScene {
            nodes,
            ..GltfScene::default()
        });
        doc.scene = Some(scene);
        Ok(asset)
    }

    /// Adds the shapes to a model, as nodes whose names end in
    /// `-convcolonly`, which Godot turns into collision shapes.
    pub fn embed(&self, asset: &mut Asset, name: &str) -> Result<()> {
        need_scene(asset);
        let nodes = self.add_nodes(asset, name)?;
        let doc = &mut asset.document;
        let scene = doc.scene.map_or(0, Index::get);
        match doc.scenes.get_mut(scene) {
            Some(scene) => scene.nodes.extend(nodes),
            None => return Err(fail!("scene {scene} does not exist")),
        }
        Ok(())
    }

    fn add_nodes(&self, asset: &mut Asset, name: &str) -> Result<Vec<Index<Node>>> {
        let mut nodes = Vec::new();
        for (index, hull) in self.hulls.iter().enumerate() {
            let points: Vec<[f32; 3]> = hull.points.iter().map(Vec3::to_array).collect();
            let position = asset.add_vectors(&points, Some(gltf_kit::ARRAY_BUFFER), true)?;
            let indices = asset.add_indices(hull.triangles.as_flattened())?;
            let label = match self.hulls.len() {
                1 => format!("{name}-convcolonly"),
                _ => format!("{name}_{index}-convcolonly"),
            };
            let mesh = asset.document.push(Mesh {
                name: Some(label.clone()),
                primitives: vec![Primitive {
                    attributes: [("POSITION".to_owned(), position)].into_iter().collect(),
                    indices: Some(indices),
                    ..Primitive::default()
                }],
                ..Mesh::default()
            });
            nodes.push(asset.document.push(Node {
                name: Some(label),
                mesh: Some(mesh),
                ..Node::default()
            }));
        }
        Ok(nodes)
    }
}

/// A hull that always has volume: flat and thin pieces get a little more.
fn solid(points: &[Vec3], corners: usize) -> Hull {
    let corners = corners.clamp(4, 255);
    let tight = grown_hull(points, corners);
    let (low, high) = bounds(points.iter().copied()).unwrap_or_default();
    // Thickness along the normal of the largest triangle, and for needles
    // across it too.
    let largest = points
        .as_chunks::<3>()
        .0
        .iter()
        .max_by(|a, b| {
            let area = |t: &[Vec3; 3]| (t[1] - t[0]).cross(t[2] - t[0]).length_squared();
            area(a).total_cmp(&area(b))
        })
        .copied()
        .unwrap_or_default();
    let normal = (largest[1] - largest[0])
        .cross(largest[2] - largest[0])
        .try_normalize()
        .unwrap_or(Vec3::Y);
    let (side, other) = normal.any_orthonormal_pair();
    let half = (high - low).max_element().max(1e-3) * 0.005;
    let thicker = |along: &[Vec3]| {
        let spread = |points: Vec<Vec3>, axis: &Vec3| {
            let both = |p: &Vec3| [*p + *axis * half, *p - *axis * half];
            points.iter().flat_map(both).collect()
        };
        grown_hull(&along.iter().fold(points.to_vec(), spread), corners)
    };
    // A thin hull that lacks corners must grow a lot to hold its points.
    if let Some((hull, _)) = tight.as_ref().filter(|(_, growth)| *growth < 1.05) {
        return hull.clone();
    }
    tight
        .into_iter()
        .chain(thicker(&[normal]))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .or_else(|| thicker(&[normal, side, other]))
        .map_or_else(|| box_hull(low, high), |(hull, _)| hull)
}

fn box_hull(low: Vec3, high: Vec3) -> Hull {
    // A flat model still needs a box with volume.
    let pad = (high - low).max_element().max(1e-3) * 0.005;
    let thin = (high - low).cmple(Vec3::splat(pad));
    let low = Vec3::select(thin, low - pad, low);
    let high = Vec3::select(thin, high + pad, high);
    let points = (0..8)
        .map(|i| {
            Vec3::new(
                if i & 1 == 0 { low.x } else { high.x },
                if i & 2 == 0 { low.y } else { high.y },
                if i & 4 == 0 { low.z } else { high.z },
            )
        })
        .collect();
    let quads = [
        [0, 4, 6, 2],
        [1, 3, 7, 5],
        [0, 1, 5, 4],
        [2, 6, 7, 3],
        [0, 2, 3, 1],
        [4, 5, 7, 6],
    ];
    Hull {
        points,
        triangles: quads
            .iter()
            .flat_map(|[a, b, c, d]| [[*a, *b, *c], [*a, *c, *d]])
            .collect(),
    }
}

/// The points of each separate piece, as triangle corners. Beyond `most`,
/// the smallest pieces join the nearest larger one.
fn split(triangles: &[[Vec3; 3]], most: usize) -> Vec<Vec<Vec3>> {
    let mut places = std::collections::HashMap::new();
    let numbered: Vec<[u32; 3]> = triangles
        .iter()
        .map(|triangle| {
            triangle.map(|point| {
                let next = places.len() as u32;
                *places
                    .entry((point + 0.0).to_array().map(f32::to_bits))
                    .or_insert(next)
            })
        })
        .collect();
    let labels = pieces(places.len(), numbered.iter().copied());
    let mut groups: BTreeMap<u32, Vec<Vec3>> = BTreeMap::new();
    for (triangle, numbers) in triangles.iter().zip(&numbered) {
        groups
            .entry(labels[numbers[0] as usize])
            .or_default()
            .extend(triangle);
    }
    let volume = |points: &Vec<Vec3>| {
        let (low, high) = bounds(points.iter().copied()).unwrap_or_default();
        (high - low).max(Vec3::splat(1e-4)).element_product()
    };
    let mut groups: Vec<(f32, Vec<Vec3>)> = groups
        .into_values()
        .map(|points| (volume(&points), points))
        .collect();
    groups.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut groups: Vec<Vec<Vec3>> = groups.into_iter().map(|(_, points)| points).collect();
    if groups.len() > most {
        let small = groups.split_off(most);
        let large: Vec<Surface> = groups
            .iter()
            .map(|points| Surface::new(points.as_chunks::<3>().0.to_vec()))
            .collect();
        for points in small {
            let center = points.iter().copied().sum::<Vec3>() / points.len() as f32;
            let nearest = large
                .iter()
                .map(|surface| surface.distance(center))
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((index, _)) = nearest {
                groups[index].extend(points);
            }
        }
    }
    groups
}
