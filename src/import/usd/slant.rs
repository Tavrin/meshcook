//! Places with a slant, which nodes in glTF cannot hold.

use std::collections::{HashMap, HashSet};

use glam::{DMat3, DMat4, DQuat, DVec3, Vec3};
use gltf_kit::{Index, Mesh, Node, ARRAY_BUFFER};

use super::super::soup::unit;
use super::{parts, Import};
use crate::error::Result;

impl Import<'_> {
    /// Moves what place, turn and size leave of a matrix into the points of
    /// the meshes below.
    pub(super) fn slants(&mut self) -> Result<()> {
        let doc = &self.context.asset.document;
        if doc.nodes.iter().all(|node| node.matrix.is_none()) {
            return Ok(());
        }
        // What moves by itself cannot take over a slant.
        let moves = self.tracks.iter().filter(|track| track.path != "weights");
        let mut fixed: HashSet<Index<Node>> = moves.map(|track| track.node).collect();
        fixed.extend(self.skeletons.iter().flat_map(|own| own.nodes.iter()));
        let mut bent: HashMap<(Index<Mesh>, [u64; 9]), Index<Mesh>> = HashMap::new();
        let mut open: Vec<(Index<Node>, DMat3)> = Vec::new();
        open.extend(self.roots.iter().map(|root| (*root, DMat3::IDENTITY)));
        while let Some((index, above)) = open.pop() {
            let node = &self.context.asset.document[index];
            let mut slant = DMat3::IDENTITY;
            if fixed.contains(&index) {
                if above != DMat3::IDENTITY {
                    let what = "moving parts and joints are below a slant, which was left out";
                    let name = node.name.clone().unwrap_or_default();
                    self.tally.entry(what.to_owned()).or_insert((0, name)).0 += 1;
                }
            } else if above != DMat3::IDENTITY || node.matrix.is_some() {
                let own = DMat4::from_cols_array(&node.local_matrix());
                let side = |side: usize| above * own.col(side).truncate();
                let sides = DMat3::from_cols(side(0), side(1), side(2));
                let place = above * own.w_axis.truncate();
                let (place, turn, size, rest) = split(sides, place);
                let node = &mut self.context.asset.document[index];
                node.matrix = None;
                node.translation = Some(place.to_array());
                node.rotation = Some(turn.to_array());
                node.scale = Some(size.to_array());
                slant = rest;
            }
            let node = &self.context.asset.document[index];
            open.extend(node.children.iter().map(|child| (*child, slant)));
            // The joints alone place a mesh that follows them.
            let (Some(mesh), None) = (node.mesh, node.skin) else {
                continue;
            };
            if slant == DMat3::IDENTITY {
                continue;
            }
            let key = (mesh, slant.to_cols_array().map(f64::to_bits));
            let new = match bent.get(&key) {
                Some(known) => *known,
                None => {
                    let new = self.slanted(mesh, slant)?;
                    bent.insert(key, new);
                    new
                }
            };
            self.context.asset.document[index].mesh = Some(new);
        }
        Ok(())
    }

    /// A copy of a mesh with a slant in its points.
    fn slanted(&mut self, mesh: Index<Mesh>, slant: DMat3) -> Result<Index<Mesh>> {
        let mut mesh = self.context.asset.document[mesh].clone();
        // Normals stay upright on their surface.
        let upright = slant.inverse().transpose();
        let upright = match upright.is_finite() {
            true => upright,
            false => DMat3::IDENTITY,
        };
        let point = |v: [f32; 3]| (slant * Vec3::from(v).as_dvec3()).as_vec3();
        let normal = |v: [f32; 3]| upright * Vec3::from(v).as_dvec3();
        for primitive in &mut mesh.primitives {
            let mut normals: Vec<[f32; 3]> = Vec::new();
            if let Some(accessor) = primitive.attributes.get_mut("NORMAL") {
                normals = self.context.asset.read_vectors(*accessor)?;
                self.context.spend(normals.len().saturating_mul(24))?;
                let new: Vec<[f32; 3]> = normals
                    .iter()
                    .map(|v| unit(normal(*v).as_vec3().to_array()))
                    .collect();
                *accessor = self
                    .context
                    .asset
                    .add_vectors(&new, Some(ARRAY_BUFFER), false)?;
            }
            let targets = primitive.targets.iter_mut();
            for attributes in std::iter::once(&mut primitive.attributes).chain(targets) {
                if let Some(accessor) = attributes.get_mut("POSITION") {
                    let mut points = self.context.asset.read_vectors::<3>(*accessor)?;
                    self.context.spend(points.len().saturating_mul(24))?;
                    points.iter_mut().for_each(|v| *v = point(*v).to_array());
                    *accessor =
                        self.context
                            .asset
                            .add_vectors(&points, Some(ARRAY_BUFFER), true)?;
                }
            }
            for target in &mut primitive.targets {
                let Some(accessor) = target.get_mut("NORMAL") else {
                    continue;
                };
                // The change between two normals of length one.
                let changes = self.context.asset.read_vectors::<3>(*accessor)?;
                self.context.spend(changes.len().saturating_mul(24))?;
                let new: Vec<[f32; 3]> = changes
                    .iter()
                    .zip(&normals)
                    .map(|(change, start)| {
                        let start = normal(*start);
                        let length = start.length().max(1e-20);
                        (normal(*change) / length).as_vec3().to_array()
                    })
                    .collect();
                *accessor = self
                    .context
                    .asset
                    .add_vectors(&new, Some(ARRAY_BUFFER), false)?;
            }
        }
        Ok(self.context.asset.document.push(mesh))
    }
}

/// Place, turn and size of a node, and what they leave of its matrix.
fn split(sides: DMat3, place: DVec3) -> (DVec3, DQuat, DVec3, DMat3) {
    let (_, turn, size, exact) = parts(&DMat4::from_mat3(sides));
    let (turn, size) = (DQuat::from_array(turn), DVec3::from_array(size));
    if exact {
        return (place, turn, size, DMat3::IDENTITY);
    }
    let rest = (DMat3::from_quat(turn) * DMat3::from_diagonal(size)).inverse() * sides;
    match rest.is_finite() && size.abs().min_element() > size.abs().max_element() * 1e-6 {
        true => (place, turn, size, rest),
        // Nothing takes back a side without length.
        false => (place, DQuat::IDENTITY, DVec3::ONE, sides),
    }
}
