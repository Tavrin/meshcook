//! Collision shapes: boxes and convex hulls.

use std::collections::{BTreeMap, HashMap};

use baryx_foundation::math as shape;
use baryx_vhacd::{decompose_mesh, VhacdParams};
use clap::ValueEnum;
use glam::Vec3;
use gltf_kit::{Asset, Index, Mesh, Node, Primitive, Scene as GltfScene};
use meshoptimizer_rs as mesh;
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
    /// Several convex hulls that follow the shape together: a room can be
    /// entered and a ring keeps its hole.
    Parts,
}

/// Limits of the shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// The shape.
    pub shape: Shape,
    /// Most corners of a hull.
    pub corners: usize,
    /// Most hulls; the smallest pieces or parts join their neighbours.
    pub hulls: usize,
}

/// The shapes and how well they fit.
#[derive(Debug, Clone, Default)]
pub struct Collider {
    /// Convex shapes in world space.
    pub hulls: Vec<Hull>,
    /// The largest distance from the outside of the shapes to the model, in
    /// metres: how far away something can already be stopped.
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
            Shape::Parts => parts(&triangles, options)?,
        };
        let surface = Surface::new(triangles);
        // Parts of one solid leave the width of a cell between them; other
        // shapes only cover each other where they touch.
        let reach = match options.shape {
            Shape::Parts => 1.0 / 40.0,
            _ => 1e-4,
        };
        let samples = outside(&hulls, (high - low).max_element() * reach);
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

/// Points spread over the outside of the shapes together. Where one shape
/// continues within `reach` in another, as parts of a solid do, nothing can
/// come in between.
fn outside(hulls: &[Hull], reach: f32) -> Vec<Vec3> {
    let faces: Vec<Vec<(Vec3, f32)>> = hulls
        .iter()
        .map(|hull| {
            let planes = corners(hull).filter_map(|[a, b, c]| {
                let normal = (b - a).cross(c - a).try_normalize()?;
                Some((normal, normal.dot(a)))
            });
            planes.collect()
        })
        .collect();
    let mut points = Vec::new();
    for (own, hull) in hulls.iter().enumerate() {
        let samples = Surface::new(corners(hull).collect()).samples(4000 / hulls.len().min(20));
        points.extend(samples.into_iter().filter(|point| {
            let above = |(normal, offset): &(Vec3, f32)| normal.dot(*point) - offset;
            let face = faces[own]
                .iter()
                .max_by(|a, b| above(a).total_cmp(&above(b)));
            let Some((normal, _)) = face else {
                return true;
            };
            let next = *point + *normal * reach;
            !faces.iter().enumerate().any(|(other, faces)| {
                let inside = |(normal, offset): &(Vec3, f32)| normal.dot(next) <= *offset;
                other != own && faces.iter().all(inside)
            })
        }));
    }
    points
}

fn corners(hull: &Hull) -> impl Iterator<Item = [Vec3; 3]> + '_ {
    let corner = |i: u32| hull.points[i as usize];
    hull.triangles.iter().map(move |t| t.map(corner))
}

/// Cuts the shape into convex parts.
fn parts(triangles: &[[Vec3; 3]], options: Options) -> Result<Vec<Hull>> {
    /// More detail than this does not change the parts, only the time.
    const TRIANGLES: usize = 100_000;
    let (points, indices) = shared_points(triangles);
    let indices = if triangles.len() > TRIANGLES {
        let flat: Vec<[f32; 3]> = points.iter().map(Vec3::to_array).collect();
        mesh::simplify_sloppy(
            &indices,
            mesh::Positions::from_packed(&flat),
            None,
            TRIANGLES * 3,
            f32::MAX,
            &mut mesh::Workspace::default(),
        )?
        .indices
    } else {
        indices
    };
    let points: Vec<_> = points
        .iter()
        .map(|p| shape::Vec3::new(p.x, p.y, p.z))
        .collect();
    let settings = VhacdParams {
        resolution: 64,
        max_convex_hulls: options.hulls.clamp(1, 256),
        max_vertices_per_hull: options.corners.clamp(4, 128),
        shrink_wrap: true,
        ..VhacdParams::default()
    };
    let output = decompose_mesh(&points, indices.as_chunks::<3>().0, &settings)
        .map_err(|error| fail!("the shape cannot be cut into convex parts: {error}"))?;
    let hulls = output.hulls.iter().map(|hull| {
        let corners = hull.vertices().iter().map(|p| Vec3::new(p.x, p.y, p.z));
        solid(&corners.collect::<Vec<_>>(), options.corners)
    });
    Ok(hulls.collect())
}

/// Equal corners as one point, and the triangles as indices.
fn shared_points(triangles: &[[Vec3; 3]]) -> (Vec<Vec3>, Vec<u32>) {
    let mut places = HashMap::new();
    let mut points = Vec::new();
    let indices = triangles
        .iter()
        .flatten()
        .map(|point| {
            *places
                .entry((*point + 0.0).to_array().map(f32::to_bits))
                .or_insert_with(|| {
                    points.push(*point);
                    points.len() as u32 - 1
                })
        })
        .collect();
    (points, indices)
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
    let (points, indices) = shared_points(triangles);
    let numbered = indices.as_chunks::<3>().0;
    let labels = pieces(points.len(), numbered.iter().copied());
    let mut groups: BTreeMap<u32, Vec<Vec3>> = BTreeMap::new();
    for (triangle, numbers) in triangles.iter().zip(numbered) {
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
