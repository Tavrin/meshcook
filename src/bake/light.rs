//! The light model: from the original or a file, laid flat, with normals and
//! tangents for the pictures.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use glam::{DMat3, DMat4, DVec3, Mat3, Vec3, Vec4};
use gltf_kit::{Asset, Attributes, Primitive};

use super::maps::Light;
use super::normals::{all_around, split, tangents, Smoothing};
use super::tree::{Shade, Tree, Triangle};
use crate::edit::{
    is_mirrored, matrix_of, mesh_scales, normal_matrix, places, unit, Part, Pose, Slot,
};
use crate::error::{fail, Result};
use crate::scene::Scene;
use crate::unwrap::{lay_out, AtlasReport, Shape};

/// Edges of a simplified model that bend by more stay hard: the cosine of 66
/// degrees. Steps smaller than that are round in the original, and the
/// normal map brings back what is not.
const CREASE: f32 = 0.4;

/// Normals on both sides of an edge that differ by more get a seam in the
/// picture: the cosine of 30 degrees.
const SEAM: f32 = 0.866;

/// A primitive on its way to the result.
pub(super) struct Piece {
    pub mesh: usize,
    pub primitive: usize,
    /// The kind of its surface.
    pub kind: usize,
    pub part: Part,
    seams: Vec<[bool; 3]>,
}

/// The kinds of primitives, by mesh and number.
pub(super) type KindOf = BTreeMap<(usize, usize), usize>;

/// Joins the primitives of each drawn mesh whose materials are about to be
/// one, and removes what baking replaces. `known` has their kinds; without
/// it, the model is somebody else's and keeps what a program may need from
/// it. Returns the kinds of what is left.
pub(super) fn strip(
    asset: &mut Asset,
    scene: &Scene,
    known: Option<&KindOf>,
    notes: &mut Vec<String>,
) -> Result<KindOf> {
    let full = known.is_none();
    let mut kinds = KindOf::new();
    let drawn: BTreeSet<usize> = scene.draws.iter().map(|draw| draw.mesh).collect();
    let (mut lines, mut own) = (0, BTreeSet::new());
    let mut empty = BTreeSet::new();
    for mesh in 0..asset.document.meshes.len() {
        if !drawn.contains(&mesh) {
            // Nothing of it is in the pictures.
            for primitive in &mut asset.document.meshes[mesh].primitives {
                primitive.material = None;
                primitive.extensions.clear();
            }
            continue;
        }
        let old = std::mem::take(&mut asset.document.meshes[mesh].primitives);
        let mut parts: Vec<(Part, usize, usize)> = Vec::new();
        for (number, primitive) in old.iter().enumerate() {
            let Some(mut part) = Part::read_used(asset, primitive)? else {
                lines += 1;
                continue;
            };
            // Targets that bend normals say how the mesh is shaded; new
            // normals would not match them.
            let bends = |target: &Attributes| target.contains_key("NORMAL");
            let shaded =
                primitive.attributes.contains_key("NORMAL") && primitive.targets.iter().any(bends);
            part.streams.retain(|stream| {
                let name = stream.slot.name.as_str();
                let skin = name.starts_with("JOINTS_") || name.starts_with("WEIGHTS_");
                let keep = if full {
                    !(name == "TANGENT" || name == "TEXCOORD_0" || name.starts_with("COLOR_"))
                } else {
                    name == "POSITION" || skin || (shaded && name == "NORMAL")
                };
                if !keep && name.starts_with('_') {
                    own.insert(name.to_owned());
                }
                keep
            });
            let targets = primitive.targets.len();
            // A target that moved only what is left out must not be empty.
            for target in 0..targets {
                if part.streams.iter().all(|s| s.slot.target != Some(target)) {
                    let slot = Slot {
                        target: Some(target),
                        name: "POSITION".into(),
                    };
                    part.set(slot, &vec![[0.0f32; 3]; part.positions.len()]);
                }
            }
            let kind = known.and_then(|known| known.get(&(mesh, number)));
            let kind = kind.copied().unwrap_or(0);
            match parts
                .iter_mut()
                .find(|(other, count, of)| (*count, *of) == (targets, kind) && other.is_like(&part))
            {
                Some((other, ..)) => other.append(&part)?,
                None => parts.push((part, targets, kind)),
            }
        }
        if parts.is_empty() {
            empty.insert(mesh);
        }
        for (index, (mut part, targets, kind)) in parts.into_iter().enumerate() {
            part.weld();
            kinds.insert((mesh, index), kind);
            asset.document.meshes[mesh].primitives.push(Primitive {
                targets: vec![Attributes::new(); targets],
                ..Primitive::default()
            });
            part.write(asset, mesh, index)?;
        }
    }
    for node in &mut asset.document.nodes {
        // A mesh must not be left without primitives.
        if node.mesh.is_some_and(|mesh| empty.contains(&mesh.get())) {
            (node.mesh, node.skin) = (None, None);
            node.weights.clear();
            node.extensions.shift_remove("EXT_mesh_gpu_instancing");
        }
    }
    if lines > 0 {
        notes.push(format!(
            "{lines} parts of points or lines were left out; only surfaces are baked"
        ));
    }
    if !own.is_empty() {
        let own: Vec<String> = own.into_iter().collect();
        notes.push(format!("the attributes {} were left out", own.join(", ")));
    }
    Ok(kinds)
}

/// Reads the drawn meshes of a stripped model. Without normals they get
/// smooth ones, and morph targets the change of these.
pub(super) fn pieces(asset: &Asset, scene: &Scene, kinds: &KindOf) -> Result<Vec<Piece>> {
    let drawn: BTreeSet<usize> = scene.draws.iter().map(|draw| draw.mesh).collect();
    let mut pieces = Vec::new();
    for mesh in drawn {
        for (primitive, content) in asset.document.meshes[mesh].primitives.iter().enumerate() {
            let Some(mut part) = Part::read_used(asset, content)? else {
                continue;
            };
            let place = places(&part.positions);
            let corners: Vec<[u32; 3]> = triangles(&part.indices, &place);
            let normal = Slot::attribute("NORMAL");
            let own = part.floats::<3>(&normal);
            let seams = if own.is_empty() {
                smooth(&mut part, &corners, content.targets.len())
            } else {
                seams(&part.indices, &corners, &own)
            };
            pieces.push(Piece {
                mesh,
                primitive,
                kind: kinds.get(&(mesh, primitive)).copied().unwrap_or(0),
                part,
                seams,
            });
        }
    }
    if pieces.is_empty() {
        return Err(fail!("the light model draws no triangles"));
    }
    Ok(pieces)
}

/// Cuts pieces whose triangles show several kinds. `shown` has the kind of
/// each triangle, by piece.
pub(super) fn divide(asset: &mut Asset, pieces: &mut Vec<Piece>, shown: &[Vec<usize>]) {
    let mut more = Vec::new();
    for (piece, shown) in pieces.iter_mut().zip(shown) {
        let kinds: BTreeSet<usize> = shown.iter().copied().collect();
        let mut parts = kinds.into_iter().map(|kind| {
            let mut part = piece.part.clone();
            let corners = piece.part.indices.as_chunks::<3>().0.iter().zip(shown);
            let corners = corners.filter(|(_, of)| **of == kind);
            part.indices = corners.flat_map(|(corners, _)| *corners).collect();
            part.weld();
            let seams = piece.seams.iter().zip(shown);
            let seams = seams.filter(|(_, of)| **of == kind);
            (kind, part, seams.map(|(seams, _)| *seams).collect())
        });
        let Some(first) = parts.next() else { continue };
        let others: Vec<(usize, Part, Vec<[bool; 3]>)> = parts.collect();
        (piece.kind, piece.part, piece.seams) = first;
        for (kind, part, seams) in others {
            let primitives = &mut asset.document.meshes[piece.mesh].primitives;
            primitives.push(primitives[piece.primitive].clone());
            more.push(Piece {
                mesh: piece.mesh,
                primitive: primitives.len() - 1,
                kind,
                part,
                seams,
            });
        }
    }
    pieces.append(&mut more);
}

fn triangles(indices: &[u32], place: &[u32]) -> Vec<[u32; 3]> {
    let corners = indices.as_chunks::<3>().0.iter();
    corners
        .map(|corners| corners.map(|vertex| place[vertex as usize]))
        .collect()
}

fn points(positions: &[[f32; 3]]) -> Vec<Vec3> {
    positions.iter().map(|p| Vec3::from_array(*p)).collect()
}

/// Gives a part normals; returns its hard edges.
fn smooth(part: &mut Part, corners: &[[u32; 3]], targets: usize) -> Vec<[bool; 3]> {
    let rest = points(&part.positions);
    let smoothing = Smoothing::new(&rest, corners, CREASE);
    let normals = smoothing.normals(&rest, corners);
    let morphs: Vec<(usize, Vec<Vec3>)> = (0..targets)
        .filter_map(|target| {
            let slot = Slot {
                target: Some(target),
                name: "POSITION".into(),
            };
            let moves = part.floats::<3>(&slot);
            if moves.is_empty() {
                return None;
            }
            let moves = moves.into_iter().map(Vec3::from_array);
            let moved: Vec<Vec3> = rest.iter().zip(moves).map(|(a, b)| *a + b).collect();
            Some((target, smoothing.normals(&moved, corners)))
        })
        .collect();
    let (vertices, first, indices) = split(&part.indices, |corner| smoothing.groups[corner]);
    part.pick(&vertices);
    part.indices = indices;
    let values: Vec<_> = first
        .iter()
        .map(|corner| normals[*corner].to_array())
        .collect();
    part.set(Slot::attribute("NORMAL"), &values);
    for (target, moved) in morphs {
        let change = |corner: &usize| (moved[*corner] - normals[*corner]).to_array();
        let values: Vec<_> = first.iter().map(change).collect();
        let slot = Slot {
            target: Some(target),
            name: "NORMAL".into(),
        };
        part.set(slot, &values);
    }
    smoothing.creases
}

/// Edges whose two sides have other normals.
fn seams(indices: &[u32], corners: &[[u32; 3]], normals: &[[f32; 3]]) -> Vec<[bool; 3]> {
    let normal =
        |corner: usize| Vec3::from_array(normals[indices[corner] as usize]).normalize_or_zero();
    let mut edges: HashMap<(u32, u32), [Vec3; 2]> = HashMap::with_capacity(indices.len());
    for (index, triangle) in corners.iter().enumerate() {
        for slot in 0..3 {
            let next = (slot + 1) % 3;
            let ends = [normal(index * 3 + slot), normal(index * 3 + next)];
            edges.insert((triangle[slot], triangle[next]), ends);
        }
    }
    corners
        .iter()
        .enumerate()
        .map(|(index, triangle)| {
            [0, 1, 2].map(|slot| {
                let next = (slot + 1) % 3;
                let across = edges.get(&(triangle[next], triangle[slot]));
                across.is_some_and(|[end, start]| {
                    normal(index * 3 + slot).dot(*start) < SEAM
                        || normal(index * 3 + next).dot(*end) < SEAM
                })
            })
        })
        .collect()
}

/// Gives the pieces texture coordinates in one picture, and tangents.
pub(super) fn unwrap(
    asset: &Asset,
    scene: &Scene,
    pieces: &mut [Piece],
    size: u32,
    padding: Option<u32>,
    notes: &mut Vec<String>,
) -> Result<AtlasReport> {
    let scales = mesh_scales(asset, scene)?;
    let shapes: Vec<Shape> = pieces
        .iter()
        .map(|piece| Shape {
            positions: &piece.part.positions,
            indices: &piece.part.indices,
            scale: scales[piece.mesh] as f32,
            seams: Some(&piece.seams),
        })
        .collect();
    let atlas = lay_out(&shapes, size, padding)?;
    notes.extend(atlas.notes);
    for (piece, layout) in pieces.iter_mut().zip(atlas.layouts) {
        let part = &mut piece.part;
        let vertices: Vec<u32> = layout.vertices.iter().map(|(vertex, _)| *vertex).collect();
        let coordinates: Vec<[f32; 2]> = layout.vertices.iter().map(|(_, uv)| *uv).collect();
        part.pick(&vertices);
        let normals = part.floats::<3>(&Slot::attribute("NORMAL"));
        let list = tangents(&part.positions, &normals, &coordinates, &layout.indices)?;
        let bits = |corner: usize| list[corner].map(f32::to_bits);
        let (vertices, corners, indices) = split(&layout.indices, bits);
        part.set(Slot::attribute("TEXCOORD_0"), &coordinates);
        part.pick(&vertices);
        part.indices = indices;
        let values: Vec<_> = corners.iter().map(|corner| list[*corner]).collect();
        part.set(Slot::attribute("TANGENT"), &values);
    }
    Ok(atlas.report)
}

/// A piece as it is drawn.
struct Placed<'a> {
    piece: usize,
    kind: usize,
    /// In the space of the mesh, its morph targets applied.
    part: Cow<'a, Part>,
    matrices: Vec<DMat4>,
    /// Around the center.
    positions: Vec<Vec3>,
}

/// Poses the pieces like the original, around the same `center`: each mesh
/// as it is drawn first, for the pictures, and every triangle drawn. With
/// `same` the draws are those of the original too.
pub(super) fn pose(
    asset: &Asset,
    scene: &Scene,
    pieces: &[Piece],
    center: DVec3,
    same: bool,
) -> Result<(Vec<Light>, Vec<[Vec3; 3]>)> {
    let most = (asset.limits.max_decoded_bytes / 32).min(1 << 25);
    let mut of_mesh: BTreeMap<usize, Vec<(usize, &Piece)>> = BTreeMap::new();
    for (index, piece) in pieces.iter().enumerate() {
        of_mesh.entry(piece.mesh).or_default().push((index, piece));
    }
    let mut done = BTreeSet::new();
    let (mut lights, mut surface) = (Vec::new(), Vec::new());
    for (group, draw) in scene.draws.iter().enumerate() {
        let Some(list) = of_mesh.get(&draw.mesh) else {
            continue;
        };
        let pose = Pose::new(asset, scene, draw)?;
        let mut placed = Vec::with_capacity(list.len());
        for (index, piece) in list {
            if surface.len() + piece.part.indices.len() / 3 > most {
                return Err(fail!("the light model draws more than {most} triangles"));
            }
            let (part, matrices) = if pose.bends(&piece.part) {
                let (part, matrices) = pose.bent(&piece.part)?;
                (Cow::Owned(part), matrices)
            } else {
                (Cow::Borrowed(&piece.part), pose.matrices(&piece.part)?)
            };
            let positions = posed(&part, &matrices, center);
            for corners in part.indices.as_chunks::<3>().0 {
                let [a, mut b, mut c] = corners.map(|vertex| positions[vertex as usize]);
                if is_mirrored(&matrices, *corners) {
                    (b, c) = (c, b);
                }
                surface.push([a, b, c]);
            }
            placed.push(Placed {
                piece: *index,
                kind: piece.kind,
                part,
                matrices,
                positions,
            });
        }
        if done.insert(draw.mesh) {
            let group = same.then_some(group as u32);
            lights.extend(aim(placed, group));
        }
    }
    Ok((lights, surface))
}

/// The drawn triangles, for rays.
pub(super) fn layers(surface: &[[Vec3; 3]]) -> Tree {
    let triangles = surface.iter().map(|[a, b, c]| Triangle {
        corner: *a,
        sides: [*b - *a, *c - *a],
        id: 0,
        group: 0,
        kind: 0,
        shade: Shade::Full,
    });
    Tree::new(triangles.collect()).limited()
}

fn posed(part: &Part, matrices: &[DMat4], center: DVec3) -> Vec<Vec3> {
    let positions = part.positions.iter().zip(0..);
    positions
        .map(|(p, vertex)| {
            let point = Vec3::from_array(*p).as_dvec3();
            (matrix_of(matrices, vertex).transform_point3(point) - center).as_vec3()
        })
        .collect()
}

/// Prepares the pieces of a mesh for baking. The way to the original is the
/// average over all triangles at a place, whatever their normals: that way
/// no gap opens at hard edges.
fn aim(list: Vec<Placed>, group: Option<u32>) -> Vec<Light> {
    let positions = list.iter().flat_map(|piece| &piece.part.positions);
    let positions: Vec<[f32; 3]> = positions.copied().collect();
    let place = places(&positions);
    let (mut start, mut corners) = (0, Vec::new());
    for piece in &list {
        corners.extend(triangles(&piece.part.indices, &place[start..]));
        start += piece.part.positions.len();
    }
    let around = all_around(&points(&positions), &corners);
    let mut start = 0;
    let mut lights = Vec::with_capacity(list.len());
    for piece in list {
        let part = &piece.part;
        let normals = part.floats::<3>(&Slot::attribute("NORMAL"));
        let normals: Vec<Vec3> = points(&normals);
        let to_world: Vec<Mat3> = piece.matrices.iter().map(normal_matrix).collect();
        let outwards = normals.iter().zip(&place[start..]).enumerate();
        let outwards = outwards.map(|(vertex, (normal, place))| {
            let way = around[*place as usize];
            let own = normal.normalize_or_zero();
            let way = if way.dot(own) < 0.2 { own } else { way };
            let to_world = to_world.get(vertex).unwrap_or(&to_world[0]);
            (*to_world * way).normalize_or_zero()
        });
        let outwards = outwards.collect();
        start += part.positions.len();
        let tangents = part.floats::<4>(&Slot::attribute("TANGENT"));
        lights.push(Light {
            positions: piece.positions,
            outwards,
            normals,
            tangents: tangents.into_iter().map(Vec4::from_array).collect(),
            coordinates: part.floats::<2>(&Slot::attribute("TEXCOORD_0")),
            indices: part.indices.clone(),
            to_mesh: piece
                .matrices
                .iter()
                .map(|matrix| DMat3::from_mat4(*matrix).transpose().as_mat3())
                .collect(),
            scale: unit(&piece.matrices),
            piece: piece.piece,
            kind: piece.kind,
            group,
        });
    }
    lights
}
