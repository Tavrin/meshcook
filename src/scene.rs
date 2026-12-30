//! What a file draws: node transforms, instances, and posed vertices.

use glam::{DMat4, DQuat, DVec3, Vec3};
use gltf_kit::{Accessor, Asset, Document, Index, Node, Primitive};

use crate::error::{fail, Result};

/// The most mesh instances followed, so that a small file cannot ask for
/// billions through `EXT_mesh_gpu_instancing`.
const MAX_DRAWS: usize = 1 << 20;

/// Triangles laid out in space, instances included, need up to this many
/// bytes each in all; the size of the file sets how many fit.
const TRIANGLE_BYTES: usize = 32;

/// One mesh drawn once.
#[derive(Debug, Clone, Copy)]
pub struct Draw {
    /// The node that draws it.
    pub node: usize,
    /// The mesh.
    pub mesh: usize,
    /// Mesh to world.
    pub world: DMat4,
}

/// World transforms of the nodes in the default scene and what they draw.
#[derive(Debug, Default)]
pub struct Scene {
    /// Per node: its transform to world, or `None` outside the scene.
    pub worlds: Vec<Option<DMat4>>,
    /// Every mesh drawn, instances included.
    pub draws: Vec<Draw>,
}

impl Scene {
    /// Follows the default scene, else the first one, else all root nodes.
    pub fn new(asset: &Asset) -> Result<Self> {
        let doc = &asset.document;
        let scene = doc.scene.map_or(0, Index::get);
        let roots: Vec<usize> = match doc.scenes.get(scene) {
            Some(scene) => scene.nodes.iter().map(|node| node.get()).collect(),
            None => roots(doc),
        };
        let mut worlds: Vec<Option<DMat4>> = vec![None; doc.nodes.len()];
        let (mut draws, mut shapes) = (Vec::new(), Vec::new());
        let mut open: Vec<(usize, DMat4)> = roots
            .into_iter()
            .rev()
            .map(|node| (node, DMat4::IDENTITY))
            .collect();
        while let Some((index, parent)) = open.pop() {
            let Some(node) = doc.nodes.get(index) else {
                return Err(fail!("node {index} does not exist"));
            };
            if worlds[index].is_some() {
                return Err(fail!("node {index} is in the scene twice"));
            }
            let world = parent * DMat4::from_cols_array(&node.local_matrix());
            worlds[index] = Some(world);
            open.extend(node.children.iter().rev().map(|child| (child.get(), world)));
            let Some(mesh) = node.mesh.map(Index::get) else {
                continue;
            };
            let list = match &node.name {
                Some(name) if is_collision_shape(name) => &mut shapes,
                _ => &mut draws,
            };
            let copies = instances(asset, node)?;
            if list.len() + copies.as_ref().map_or(1, Vec::len) > MAX_DRAWS {
                return Err(fail!("the scene draws more than {MAX_DRAWS} meshes"));
            }
            let draw = |world| Draw {
                node: index,
                mesh,
                world,
            };
            match copies {
                Some(copies) => list.extend(copies.into_iter().map(|copy| draw(world * copy))),
                None => list.push(draw(world)),
            }
        }
        // Collision shapes are not drawn, but a file of nothing else is
        // about them.
        if draws.is_empty() {
            draws = shapes;
        }
        Ok(Self { worlds, draws })
    }

    /// The world positions of a primitive's vertices in the pose the file
    /// stores: morph weights and skin applied, animations not.
    pub fn posed(&self, asset: &Asset, draw: &Draw, primitive: &Primitive) -> Result<Vec<Vec3>> {
        let doc = &asset.document;
        let Some(position) = primitive.attributes.get("POSITION") else {
            return Ok(Vec::new());
        };
        let mut points: Vec<DVec3> = asset
            .read_vectors::<3>(*position)?
            .into_iter()
            .map(|p| DVec3::from_array(p.map(f64::from)))
            .collect();
        let node = &doc.nodes[draw.node];
        let weights = if node.weights.is_empty() {
            &doc.meshes[draw.mesh].weights
        } else {
            &node.weights
        };
        for (target, weight) in primitive.targets.iter().zip(weights) {
            let Some(accessor) = target.get("POSITION").filter(|_| *weight != 0.0) else {
                continue;
            };
            let deltas = asset.read_vectors::<3>(*accessor)?;
            for (point, delta) in points.iter_mut().zip(deltas) {
                *point += DVec3::from_array(delta.map(f64::from)) * *weight;
            }
        }
        let joints = match node.skin {
            Some(skin) => self.joints(asset, skin.get())?,
            None => Vec::new(),
        };
        let influences = influences(asset, primitive)?;
        if joints.is_empty() || influences.is_empty() {
            return Ok(points
                .into_iter()
                .map(|point| draw.world.transform_point3(point).as_vec3())
                .collect());
        }
        let mut posed = Vec::with_capacity(points.len());
        for (vertex, point) in points.into_iter().enumerate() {
            let mut sum = DVec3::ZERO;
            let mut total = 0.0;
            for (joint, weight) in influences
                .iter()
                .filter_map(|set| set.get(vertex))
                .flatten()
            {
                if *weight != 0.0 {
                    let matrix = joints.get(*joint as usize).ok_or_else(|| {
                        fail!("a vertex uses joint {joint}, which does not exist")
                    })?;
                    sum += matrix.transform_point3(point) * f64::from(*weight);
                    total += f64::from(*weight);
                }
            }
            posed.push(if total > 0.0 {
                (sum / total).as_vec3()
            } else {
                draw.world.transform_point3(point).as_vec3()
            });
        }
        Ok(posed)
    }

    /// Bind pose to world for every joint of a skin.
    pub fn joints(&self, asset: &Asset, skin: usize) -> Result<Vec<DMat4>> {
        let Some(skin) = asset.document.skins.get(skin) else {
            return Err(fail!("skin {skin} does not exist"));
        };
        let binds = match skin.inverse_bind_matrices {
            Some(accessor) => asset.read_vectors::<16>(accessor)?,
            None => Vec::new(),
        };
        Ok(skin
            .joints
            .iter()
            .enumerate()
            .map(|(slot, joint)| {
                let world = self.worlds.get(joint.get()).copied().flatten();
                let bind = binds
                    .get(slot)
                    .map(|bind| DMat4::from_cols_array(&bind.map(f64::from)));
                world.unwrap_or_default() * bind.unwrap_or_default()
            })
            .collect())
    }
}

/// The nodes that are no node's child.
pub(crate) fn roots(doc: &Document) -> Vec<usize> {
    let mut root = vec![true; doc.nodes.len()];
    for child in doc.nodes.iter().flat_map(|node| &node.children) {
        if let Some(slot) = root.get_mut(child.get()) {
            *slot = false;
        }
    }
    (0..root.len()).filter(|node| root[*node]).collect()
}

/// Four joints and their weights for each vertex.
pub(crate) type Influences = Vec<[(u32, f32); 4]>;

/// `JOINTS_n` and `WEIGHTS_n` of each set, per vertex.
pub(crate) fn influences(asset: &Asset, primitive: &Primitive) -> Result<Vec<Influences>> {
    let mut sets = Vec::new();
    for set in 0.. {
        let (Some(joints), Some(weights)) = (
            primitive.attributes.get(&format!("JOINTS_{set}")),
            primitive.attributes.get(&format!("WEIGHTS_{set}")),
        ) else {
            break;
        };
        let joints = asset.read_integers(*joints)?;
        let weights = asset.read_floats(*weights)?;
        sets.push(
            joints
                .as_chunks::<4>()
                .0
                .iter()
                .zip(weights.as_chunks::<4>().0)
                .map(|(j, w)| std::array::from_fn(|i| (j[i], w[i])))
                .collect(),
        );
    }
    Ok(sets)
}

/// Whether a node name marks a collision shape that is never drawn, the way
/// Godot reads names.
pub fn is_collision_shape(name: &str) -> bool {
    name.ends_with("-colonly") || name.ends_with("-convcolonly")
}

/// The copies `EXT_mesh_gpu_instancing` draws, relative to the node.
pub(crate) fn instances(asset: &Asset, node: &Node) -> Result<Option<Vec<DMat4>>> {
    let Some(attributes) = node
        .extensions
        .get("EXT_mesh_gpu_instancing")
        .and_then(|payload| payload.get("attributes")?.as_object())
    else {
        return Ok(None);
    };
    let accessor = |name: &str| {
        let index = attributes.get(name)?.as_u64()?;
        u32::try_from(index).ok().map(Index::<Accessor>::new)
    };
    let (translation, rotation, scale) = (
        accessor("TRANSLATION"),
        accessor("ROTATION"),
        accessor("SCALE"),
    );
    let Some(first) = translation.or(rotation).or(scale) else {
        return Ok(None);
    };
    let count = asset.document.get(first)?.count as usize;
    if count > MAX_DRAWS {
        return Err(fail!("a node draws more than {MAX_DRAWS} instances"));
    }
    let translations = translation
        .map(|a| asset.read_vectors::<3>(a))
        .transpose()?;
    let rotations = rotation.map(|a| asset.read_vectors::<4>(a)).transpose()?;
    let scales = scale.map(|a| asset.read_vectors::<3>(a)).transpose()?;
    let vector = |list: &Option<Vec<[f32; 3]>>, i: usize, other: DVec3| {
        list.as_ref()
            .and_then(|list| list.get(i))
            .map_or(other, |v| DVec3::from_array(v.map(f64::from)))
    };
    Ok(Some(
        (0..count)
            .map(|i| {
                let rotation = rotations
                    .as_ref()
                    .and_then(|list| list.get(i))
                    .map_or(DQuat::IDENTITY, |q| {
                        DQuat::from_array(q.map(f64::from)).normalize()
                    });
                DMat4::from_scale_rotation_translation(
                    vector(&scales, i, DVec3::ONE),
                    rotation,
                    vector(&translations, i, DVec3::ZERO),
                )
            })
            .collect(),
    ))
}

/// The largest factor by which a transform stretches a length.
pub fn largest_scale(matrix: &DMat4) -> f64 {
    let axes = [matrix.x_axis, matrix.y_axis, matrix.z_axis];
    axes.map(|axis| axis.truncate().length())
        .into_iter()
        .fold(0.0, f64::max)
}

/// The triangles the scene draws, posed, in world space.
pub fn world_triangles(asset: &Asset) -> Result<Vec<[Vec3; 3]>> {
    let scene = Scene::new(asset)?;
    let most = (asset.limits.max_decoded_bytes / TRIANGLE_BYTES).min(1 << 25);
    let mut triangles = Vec::new();
    for draw in &scene.draws {
        for primitive in mesh_primitives(&asset.document, draw.mesh) {
            let Some(indices) = asset.read_triangles(primitive)? else {
                continue;
            };
            if triangles.len() + indices.len() / 3 > most {
                return Err(fail!(
                    "the scene draws more than {most} triangles, too many to measure"
                ));
            }
            let points = scene.posed(asset, draw, primitive)?;
            for corner in indices.as_chunks::<3>().0 {
                let triangle = [0, 1, 2].map(|i| points.get(corner[i] as usize).copied());
                if let [Some(a), Some(b), Some(c)] = triangle {
                    triangles.push([a, b, c]);
                }
            }
        }
    }
    Ok(triangles)
}

/// The primitives of a mesh, none when the index is wrong.
pub fn mesh_primitives(doc: &Document, mesh: usize) -> &[Primitive] {
    doc.meshes.get(mesh).map_or(&[], |mesh| &mesh.primitives)
}

/// Lower and upper corner of some points, `None` without points.
pub fn bounds(points: impl IntoIterator<Item = Vec3>) -> Option<(Vec3, Vec3)> {
    points.into_iter().fold(None, |bounds, point| match bounds {
        None => Some((point, point)),
        Some((low, high)) => Some((low.min(point), high.max(point))),
    })
}
