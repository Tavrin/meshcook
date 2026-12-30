//! Normals and tangents for the corners of triangles.

use std::collections::HashMap;
use std::hash::Hash;

use glam::{Vec3, Vec4};
use meshoptimizer_rs as mesh;

use crate::error::Result;

/// Corners that share one normal, for triangles given by place.
pub(super) struct Smoothing {
    /// Per corner a number that is equal for corners with one normal.
    pub groups: Vec<u32>,
    /// Edges, from each corner to the next, where the surface has a crease.
    pub creases: Vec<[bool; 3]>,
}

impl Smoothing {
    /// Joins the triangles around each place over edges that bend by less
    /// than the angle with cosine `most`.
    pub fn new(points: &[Vec3], triangles: &[[u32; 3]], most: f32) -> Self {
        let faces: Vec<Vec3> = triangles.iter().map(|t| face(points, t)).collect();
        // Edges sorted by their places bring neighbours together.
        let mut edges: Vec<(u32, u32, u32)> = Vec::with_capacity(triangles.len() * 3);
        for (index, triangle) in triangles.iter().enumerate() {
            for slot in 0..3 {
                let (a, b) = (triangle[slot], triangle[(slot + 1) % 3]);
                edges.push((a.min(b), a.max(b), (index * 3 + slot) as u32));
            }
        }
        edges.sort_unstable();
        let mut groups: Vec<u32> = (0..triangles.len() as u32 * 3).collect();
        let mut creases = vec![[false; 3]; triangles.len()];
        let next = |corner: u32| corner / 3 * 3 + (corner + 1) % 3;
        for users in edges.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)) {
            for (_, _, one) in users.iter().filter(|_| users.len() > 1) {
                let own = triangles[*one as usize / 3][*one as usize % 3];
                let mut smooth = false;
                // An edge with crowds of triangles has no clear neighbours.
                for (_, _, other) in users.iter().take(8) {
                    let across = triangles[*other as usize / 3][*other as usize % 3];
                    let (a, b) = (faces[*one as usize / 3], faces[*other as usize / 3]);
                    // A triangle without area has no angle.
                    let flat = a == Vec3::ZERO || b == Vec3::ZERO;
                    if own != across && (flat || a.dot(b) >= most) {
                        smooth = true;
                        join(&mut groups, *one, next(*other));
                        join(&mut groups, next(*one), *other);
                    }
                }
                creases[*one as usize / 3][*one as usize % 3] = !smooth;
            }
        }
        for corner in 0..groups.len() as u32 {
            groups[corner as usize] = root(&mut groups, corner);
        }
        Self { groups, creases }
    }

    /// The normal of each corner: the average of the triangles in its group,
    /// by the angle each has there.
    pub fn normals(&self, points: &[Vec3], triangles: &[[u32; 3]]) -> Vec<Vec3> {
        let mut sums = vec![Vec3::ZERO; self.groups.len()];
        for (index, triangle) in triangles.iter().enumerate() {
            let face = face(points, triangle);
            for (slot, angle) in angles(points, triangle).into_iter().enumerate() {
                sums[self.groups[index * 3 + slot] as usize] += face * angle;
            }
        }
        let faces = triangles.iter().flat_map(|t| [face(points, t); 3]);
        self.groups
            .iter()
            .zip(faces)
            .map(|(group, face)| {
                let sum = sums[*group as usize].try_normalize();
                sum.or(face.try_normalize()).unwrap_or(Vec3::Y)
            })
            .collect()
    }
}

fn root(groups: &mut [u32], mut corner: u32) -> u32 {
    while groups[corner as usize] != corner {
        groups[corner as usize] = groups[groups[corner as usize] as usize];
        corner = groups[corner as usize];
    }
    corner
}

fn join(groups: &mut [u32], a: u32, b: u32) {
    let (a, b) = (root(groups, a), root(groups, b));
    groups[a.max(b) as usize] = a.min(b);
}

fn face(points: &[Vec3], triangle: &[u32; 3]) -> Vec3 {
    let [a, b, c] = triangle.map(|corner| points[corner as usize].as_dvec3());
    (b - a).cross(c - a).normalize_or_zero().as_vec3()
}

fn angles(points: &[Vec3], triangle: &[u32; 3]) -> [f32; 3] {
    let corners = triangle.map(|corner| points[corner as usize]);
    [0, 1, 2].map(|slot| {
        let own = corners[slot];
        let ahead = (corners[(slot + 1) % 3] - own).normalize_or_zero();
        let behind = (corners[(slot + 2) % 3] - own).normalize_or_zero();
        ahead.dot(behind).clamp(-1.0, 1.0).acos()
    })
}

/// For each place the average of all triangles there, by their angles; zero
/// where they cancel out.
pub(super) fn all_around(points: &[Vec3], triangles: &[[u32; 3]]) -> Vec<Vec3> {
    let mut sums = vec![Vec3::ZERO; points.len()];
    for triangle in triangles {
        let face = face(points, triangle);
        for (place, angle) in triangle.iter().zip(angles(points, triangle)) {
            sums[*place as usize] += face * angle;
        }
    }
    sums.into_iter().map(Vec3::normalize_or_zero).collect()
}

/// `MikkTSpace` tangents for each corner, as glTF stores them.
pub(super) fn tangents(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    coordinates: &[[f32; 2]],
    indices: &[u32],
) -> Result<Vec<[f32; 4]>> {
    let tangents = mesh::generate_tangents(
        Some(indices),
        indices.len(),
        mesh::Positions::from_packed(positions),
        normals,
        coordinates,
        mesh::TANGENT_COMPATIBLE | mesh::TANGENT_ZERO_FALLBACK,
        &mut mesh::Workspace::default(),
    )?;
    let corners = tangents.into_iter().zip(indices);
    let tangents = corners.map(|(tangent, vertex)| {
        let normal = Vec3::from_array(normals[*vertex as usize]);
        let own = Vec4::from_array(tangent);
        let tangent = match own.truncate().try_normalize() {
            Some(tangent) if tangent.dot(normal).abs() < 0.99 => tangent,
            // Triangles without area in the picture have no direction.
            _ => normal.normalize_or(Vec3::Y).any_orthonormal_vector(),
        };
        // The library counts texture rows upwards, glTF downwards.
        let side = if own.w < 0.0 { 1.0 } else { -1.0 };
        tangent.extend(side).to_array()
    });
    Ok(tangents.collect())
}

/// Splits vertices whose corners differ in `key`. Returns the vertices to
/// pick, a corner of each, and the new indices.
pub(super) fn split<K: Eq + Hash>(
    indices: &[u32],
    key: impl Fn(usize) -> K,
) -> (Vec<u32>, Vec<usize>, Vec<u32>) {
    let mut known: HashMap<(u32, K), u32> = HashMap::with_capacity(indices.len() / 3);
    let (mut vertices, mut corners) = (Vec::new(), Vec::new());
    let split = indices.iter().enumerate().map(|(corner, vertex)| {
        let next = vertices.len() as u32;
        *known.entry((*vertex, key(corner))).or_insert_with(|| {
            vertices.push(*vertex);
            corners.push(corner);
            next
        })
    });
    let split = split.collect();
    (vertices, corners, split)
}
