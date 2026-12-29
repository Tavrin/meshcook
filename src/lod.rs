//! Writing levels of detail with `MSFT_lod`.

use std::collections::HashMap;

use gltf_kit::{Asset, Channel, Index, Mesh, Node};
use serde_json::{json, Value};

use crate::error::Result;
use crate::geometry::LevelIndices;

/// Removes the levels a file already has; they do not fit new ones. Returns
/// whether there were any.
pub fn remove(asset: &mut Asset) -> bool {
    let mut found = false;
    for node in &mut asset.document.nodes {
        if node.extensions.shift_remove("MSFT_lod").is_some() {
            found = true;
            if let Some(extras) = node.extras.as_mut().and_then(|e| e.as_object_mut()) {
                extras.shift_remove("MSFT_screencoverage");
            }
        }
    }
    found
}

/// Attaches further levels to every node that draws a mesh. The levels share
/// the vertices of the first. `coverage` holds, per level, the share of the
/// screen height below which the next one takes over.
pub fn attach(asset: &mut Asset, levels: &[LevelIndices], coverage: &[f64]) -> Result<()> {
    if levels.iter().all(LevelIndices::is_empty) {
        return Ok(());
    }
    // The meshes of each level.
    let doc = &mut asset.document;
    let mut meshes: HashMap<(usize, usize), Index<Mesh>> = HashMap::new();
    for mesh in 0..doc.meshes.len() {
        for (level, indices) in levels.iter().enumerate() {
            let mut copy = doc.meshes[mesh].clone();
            let mut changed = false;
            for (p, primitive) in copy.primitives.iter_mut().enumerate() {
                if let Some(accessor) = indices.get(&(mesh, p)) {
                    primitive.indices = Some(*accessor);
                    changed = true;
                }
            }
            if changed {
                copy.name = copy.name.map(|name| format!("{name} LOD{}", level + 1));
                meshes.insert((mesh, level), doc.push(copy));
            }
        }
    }

    let count = doc.nodes.len();
    for index in 0..count {
        let Some(mesh) = doc.nodes[index].mesh.map(Index::get) else {
            continue;
        };
        if !meshes.contains_key(&(mesh, 0)) || doc.nodes[index].extensions.contains_key("MSFT_lod")
        {
            continue;
        }
        // A level replaces its node with everything below it, so the mesh
        // moves to a node of its own, which has no transform to repeat.
        let node = &mut doc.nodes[index];
        let own = Node {
            name: node.name.as_ref().map(|name| format!("{name} LOD0")),
            mesh: node.mesh.take(),
            skin: node.skin.take(),
            weights: std::mem::take(&mut node.weights),
            ..Node::default()
        };
        let mut own = own;
        if let Some(instances) = node.extensions.shift_remove("EXT_mesh_gpu_instancing") {
            own.extensions
                .insert("EXT_mesh_gpu_instancing".into(), instances);
        }
        let mut ids = Vec::new();
        for level in 0..levels.len() {
            let Some(mesh) = meshes.get(&(mesh, level)) else {
                continue;
            };
            let name = own.name.as_ref().map(|name| {
                let base = name.strip_suffix("LOD0").unwrap_or(name);
                format!("{base}LOD{}", level + 1)
            });
            ids.push(doc.push(Node {
                name,
                mesh: Some(*mesh),
                ..own.clone()
            }));
        }
        own.extensions
            .insert("MSFT_lod".into(), json!({ "ids": ids }));
        own.extras = Some(json!({ "MSFT_screencoverage": coverage }));
        let first = doc.push(own);
        doc.nodes[index].children.push(first);

        // Morph weights animate the node that has the mesh, at every level.
        for animation in &mut doc.animations {
            let mut copies: Vec<Channel> = Vec::new();
            for channel in &mut animation.channels {
                if !drives_weights(channel, index) {
                    continue;
                }
                for level in &ids {
                    let mut copy = channel.clone();
                    drive(&mut copy, *level);
                    copies.push(copy);
                }
                drive(channel, first);
            }
            animation.channels.extend(copies);
        }
    }
    doc.use_extension("MSFT_lod", false);
    Ok(())
}

const POINTER: &str = "KHR_animation_pointer";

/// Whether a channel animates the morph weights of a node.
fn drives_weights(channel: &Channel, node: usize) -> bool {
    let target = &channel.target;
    let payload = target.extensions.get(POINTER);
    match payload.and_then(|payload| payload.get("pointer")) {
        Some(Value::String(pointer)) => *pointer == format!("/nodes/{node}/weights"),
        _ => target.path == "weights" && target.node.map(Index::get) == Some(node),
    }
}

/// Points such a channel at another node.
fn drive(channel: &mut Channel, node: Index<Node>) {
    match channel.target.extensions.get_mut(POINTER) {
        Some(payload) => payload["pointer"] = format!("/nodes/{}/weights", node.get()).into(),
        None => channel.target.node = Some(node),
    }
}
