//! From polygon corners to indexed vertices.

use std::collections::HashMap;

use glam::{DVec3, Vec3};
use gltf_kit::{Asset, Component, Element, Format, Index, Material, Primitive, ARRAY_BUFFER};

use crate::error::{fail, Result};

/// Data that belongs to a point of the surface, whatever face uses it.
#[derive(Default)]
pub(crate) struct Points {
    pub positions: Vec<[f32; 3]>,
    /// Joint slots and weights per point; empty without a skin.
    pub joints: Vec<[u16; 4]>,
    pub weights: Vec<[f32; 4]>,
    /// The fifth to eighth joint; empty when no point needs them.
    pub more_joints: Vec<[u16; 4]>,
    pub more_weights: Vec<[f32; 4]>,
    pub morphs: Vec<Morph>,
}

impl Points {
    /// Lets the next point follow up to eight joints. Their weights are
    /// brought to a sum of one.
    pub fn attach(&mut self, pulls: &[(usize, f64)]) {
        let all: f64 = pulls.iter().map(|(_, weight)| weight).sum();
        let mut joints = [0u16; 8];
        let mut weights = [0f32; 8];
        for (at, (joint, weight)) in pulls.iter().take(8).enumerate() {
            joints[at] = *joint as u16;
            weights[at] = (weight / all) as f32;
        }
        // Rounding must not move the sum away from one.
        weights[0] = 1.0 - weights[1..].iter().sum::<f32>();
        let half = |at: usize| std::array::from_fn(|i| joints[at + i]);
        self.joints.push(half(0));
        self.more_joints.push(half(4));
        let half = |at: usize| std::array::from_fn(|i| weights[at + i]);
        self.weights.push(half(0));
        self.more_weights.push(half(4));
    }

    /// Leaves out the second set of joints when no point uses it.
    pub fn drop_empty_joints(&mut self) {
        if self.more_weights.iter().all(|weights| *weights == [0.0; 4]) {
            self.more_joints.clear();
            self.more_weights.clear();
        }
    }
}

/// Offsets per point.
pub(crate) struct Morph {
    pub positions: Vec<[f32; 3]>,
    /// Empty when the file has none.
    pub normals: Vec<[f32; 3]>,
}

/// Triangle corners of one material. Every list but `points` may be empty.
#[derive(Default)]
pub(crate) struct Corners {
    pub points: Vec<u32>,
    pub normals: Vec<[f32; 3]>,
    pub coordinates: Vec<Vec<[f32; 2]>>,
    pub colors: Vec<Vec<[f32; 4]>>,
}

/// Adds the corners as a primitive in which equal corners share a vertex.
/// `None` without triangles.
pub(crate) fn add_primitive(
    asset: &mut Asset,
    points: &Points,
    corners: &Corners,
    material: Option<Index<Material>>,
) -> Result<Option<Primitive>> {
    if corners.points.len() < 3 {
        return Ok(None);
    }
    let mut vertices: HashMap<Vec<u32>, u32> = HashMap::new();
    // One corner for each vertex.
    let mut sources: Vec<usize> = Vec::new();
    let mut indices = Vec::with_capacity(corners.points.len());
    for corner in 0..corners.points.len() {
        let mut key = vec![corners.points[corner]];
        key.extend(
            corners
                .normals
                .get(corner)
                .into_iter()
                .flatten()
                .map(|v| v.to_bits()),
        );
        for set in &corners.coordinates {
            key.extend(set[corner].map(f32::to_bits));
        }
        for set in &corners.colors {
            key.extend(set[corner].map(f32::to_bits));
        }
        let next = sources.len() as u32;
        let vertex = *vertices.entry(key).or_insert(next);
        if vertex == next {
            sources.push(corner);
        }
        indices.push(vertex);
    }

    let point = |corner: &usize| corners.points[*corner] as usize;
    let mut positions = Vec::with_capacity(sources.len());
    for corner in &sources {
        let position = points.positions.get(point(corner));
        match position.filter(|p| p.iter().all(|v| v.is_finite())) {
            Some(position) => positions.push(*position),
            None => {
                return Err(fail!(
                    "a face uses a point that does not exist or is not finite"
                ))
            }
        }
    }
    let vertex = Some(ARRAY_BUFFER);
    let mut primitive = Primitive {
        material,
        ..Primitive::default()
    };
    let attributes = &mut primitive.attributes;
    let mut add = |name: String, accessor| {
        attributes.insert(name, accessor);
    };
    add(
        "POSITION".into(),
        asset.add_vectors(&positions, vertex, true)?,
    );
    if !corners.normals.is_empty() {
        let normals: Vec<[f32; 3]> = sources.iter().map(|c| unit(corners.normals[*c])).collect();
        add("NORMAL".into(), asset.add_vectors(&normals, vertex, false)?);
    }
    for (set, values) in corners.coordinates.iter().enumerate() {
        let values: Vec<[f32; 2]> = sources
            .iter()
            .map(|c| values[*c].map(|v| if v.is_finite() { v } else { 0.0 }))
            .collect();
        add(
            format!("TEXCOORD_{set}"),
            asset.add_vectors(&values, vertex, false)?,
        );
    }
    for (set, values) in corners.colors.iter().enumerate() {
        // Sixteen bits keep dark linear values apart.
        let bytes: Vec<u8> = sources
            .iter()
            .flat_map(|c| values[*c])
            .flat_map(|v| ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_le_bytes())
            .collect();
        let format = Format {
            component: Component::U16,
            element: Element::Vec4,
            normalized: true,
        };
        add(
            format!("COLOR_{set}"),
            asset.add_accessor(format, &bytes, vertex, false)?,
        );
    }
    let sets = [
        (&points.joints, &points.weights),
        (&points.more_joints, &points.more_weights),
    ];
    for (set, (joints, weights)) in sets.into_iter().enumerate() {
        if joints.is_empty() {
            continue;
        }
        let joints: Vec<u8> = sources
            .iter()
            .flat_map(|c| joints[point(c)])
            .flat_map(u16::to_le_bytes)
            .collect();
        let format = Format {
            component: Component::U16,
            element: Element::Vec4,
            normalized: false,
        };
        add(
            format!("JOINTS_{set}"),
            asset.add_accessor(format, &joints, vertex, false)?,
        );
        let weights: Vec<[f32; 4]> = sources.iter().map(|c| weights[point(c)]).collect();
        add(
            format!("WEIGHTS_{set}"),
            asset.add_vectors(&weights, vertex, false)?,
        );
    }
    for morph in &points.morphs {
        let of = |values: &[[f32; 3]]| -> Vec<[f32; 3]> {
            sources.iter().map(|c| values[point(c)]).collect()
        };
        let mut target = gltf_kit::Attributes::new();
        target.insert(
            "POSITION".into(),
            asset.add_vectors(&of(&morph.positions), vertex, true)?,
        );
        if !morph.normals.is_empty() && !corners.normals.is_empty() {
            target.insert(
                "NORMAL".into(),
                asset.add_vectors(&of(&morph.normals), vertex, false)?,
            );
        }
        primitive.targets.push(target);
    }
    primitive.indices = Some(asset.add_indices(&indices)?);
    Ok(Some(primitive))
}

/// Splits a polygon into triangles, given as places in `corners`. Convex
/// polygons become a fan; others lose one corner at a time.
pub(crate) fn triangulate(corners: &[[f32; 3]]) -> Vec<[usize; 3]> {
    let mut ring: Vec<usize> = (0..corners.len()).collect();
    let mut triangles = Vec::with_capacity(corners.len().saturating_sub(2));
    let at = |corner: usize| Vec3::from(corners[corner]).as_dvec3();
    if ring.len() > 3 {
        let last = ring.len() - 1;
        let normal: DVec3 = (1..last)
            .map(|i| (at(i) - at(0)).cross(at(i + 1) - at(0)))
            .sum();
        // Positive when the path over the three points turns with the polygon.
        let turn = |a: DVec3, b: DVec3, c: DVec3| (b - a).cross(c - b).dot(normal);
        let convex = (0..=last).all(|i| {
            let next = |step: usize| at((i + step) % (last + 1));
            turn(at(i), next(1), next(2)) >= 0.0
        });
        // Bounds the time a file with one enormous polygon can take.
        let mut work = 50_000_000usize;
        while !convex && ring.len() > 3 && work > 0 {
            let count = ring.len();
            let ear = (0..count).find(|i| {
                let [a, b, c] = [count - 1, 0, 1].map(|step| at(ring[(i + step) % count]));
                work = work.saturating_sub(8);
                turn(a, b, c) > 0.0
                    && !ring.iter().any(|other| {
                        work = work.saturating_sub(1);
                        let p = at(*other);
                        ![a, b, c].contains(&p)
                            && turn(a, b, p) >= 0.0
                            && turn(b, c, p) >= 0.0
                            && turn(c, a, p) >= 0.0
                    })
            });
            let Some(ear) = ear else { break };
            triangles.push([count - 1, 0, 1].map(|step| ring[(ear + step) % count]));
            ring.remove(ear);
        }
    }
    triangles.extend((2..ring.len()).map(|i| [ring[0], ring[i - 1], ring[i]]));
    triangles
}

/// The vector at length one; up when it has no direction.
pub(crate) fn unit(vector: [f32; 3]) -> [f32; 3] {
    let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length.is_finite() && length > 1e-20 {
        vector.map(|v| v / length)
    } else {
        [0.0, 1.0, 0.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygons_with_a_dent_are_split_inside() {
        // A kite with one corner pushed in: 6 - 2 = 4 square units.
        let shape = [
            [0.0, 0.0, 0.0],
            [4.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 4.0, 0.0],
        ];
        for start in 0..4 {
            let corners: Vec<[f32; 3]> = (0..4).map(|i| shape[(start + i) % 4]).collect();
            let triangles = triangulate(&corners);
            assert_eq!(triangles.len(), 2);
            let area: f32 = triangles
                .iter()
                .map(|t| {
                    let [a, b, c] = t.map(|i| Vec3::from(corners[i]));
                    let twice = (b - a).cross(c - a).z;
                    assert!(twice > 0.0, "{start}: {triangles:?}");
                    twice / 2.0
                })
                .sum();
            assert_eq!(area, 4.0);
        }
    }
}
