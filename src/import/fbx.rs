//! FBX: meshes, materials, skins, blend shapes, cameras, lights, animation.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use fbx_rs as fbx;
use glam::DMat4;
use gltf_kit::{
    Animation, AnimationSampler, Camera, Channel, ChannelTarget, Document, Image, Index, Kind,
    Material, Mesh, Node, Orthographic, PbrMetallicRoughness, Perspective, Primitive, Sampler,
    Skin, Texture, TextureInfo,
};
use serde_json::{json, Value};

use super::soup::{add_primitive, Corners, Morph, Points};
use super::{named, Context};
use crate::error::{fail, Result};
use crate::texture;

/// The most sets of texture coordinates and of colours kept; engines read two.
const COORDINATES: usize = 8;
const COLORS: usize = 4;

pub(super) fn load(bytes: &[u8], context: &mut Context) -> Result<()> {
    let scene = fbx::load(bytes, &fbx::LoadOptions::default())?;
    for warning in scene.warnings() {
        context.note(warning.clone());
    }
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for item in scene.unsupported() {
        *skipped.entry(format!("{:?}", item.kind)).or_default() += 1;
    }
    for (kind, count) in skipped {
        context.note(format!("skipped, not supported: {kind} ({count})"));
    }

    let mut import = Import {
        scene: &scene,
        context,
        images: HashMap::new(),
        materials: Vec::new(),
        meshes: scene.meshes().iter().map(|_| None).collect(),
        mesh_nodes: vec![Vec::new(); scene.meshes().len()],
    };
    import.materials()?;
    import.nodes()?;
    import.skins()?;
    import.animations()?;
    context.finish(vec![Index::new(0)])?;
    drop_root(&mut context.asset.document);
    Ok(())
}

/// The first node is the root of the FBX scene, which has no meaning of its
/// own: its children become the roots, unless something refers to it.
fn drop_root(doc: &mut Document) {
    let root = &mut doc.nodes[0];
    let children = std::mem::take(&mut root.children);
    let mut placeholder = *root
        == Node {
            name: root.name.clone(),
            ..Node::default()
        };
    // The joints of a skin must hang below one node, which may be the root.
    let mut top: Vec<usize> = (0..doc.nodes.len()).collect();
    let mut open: Vec<(usize, usize)> = children.iter().map(|c| (c.get(), c.get())).collect();
    while let Some((node, first)) = open.pop() {
        top[node] = first;
        open.extend(doc.nodes[node].children.iter().map(|c| (c.get(), first)));
    }
    placeholder &= doc.skins.iter().all(|skin| {
        let mut tops = skin.joints.iter().map(|joint| top[joint.get()]);
        let first = tops.next();
        tops.all(|other| Some(other) == first)
    });
    let scenes = std::mem::take(&mut doc.scenes);
    doc.visit_refs(&mut |kind, index, _| placeholder &= kind != Kind::Node || *index != 0);
    doc.scenes = scenes;
    if placeholder {
        doc.scenes[0].nodes = children;
        doc.nodes.remove(0);
        doc.visit_refs(&mut |kind, index, _| {
            if kind == Kind::Node {
                *index -= 1;
            }
        });
    } else {
        doc.nodes[0].children = children;
    }
}

/// A converted mesh, before a node picks its materials.
struct Converted {
    /// Each primitive with its material slot.
    primitives: Vec<(Primitive, usize)>,
    /// `(channel, keyframe)` of each morph target.
    targets: Vec<(usize, usize)>,
    /// Whether some points follow no joint but the mesh itself.
    unbound: bool,
    /// glTF meshes by the materials nodes assign.
    variants: Vec<(Vec<usize>, Index<Mesh>)>,
}

struct Import<'a> {
    scene: &'a fbx::Scene,
    context: &'a mut Context,
    images: HashMap<usize, Option<Index<Image>>>,
    materials: Vec<Index<Material>>,
    meshes: Vec<Option<Converted>>,
    /// The glTF nodes that draw each mesh.
    mesh_nodes: Vec<Vec<Index<Node>>>,
}

impl Import<'_> {
    /// Nodes keep their numbers, so that other lists can refer to them.
    fn nodes(&mut self) -> Result<()> {
        for node in self.scene.nodes() {
            let local = node.local_transform();
            let rotation = glam::DQuat::from_array(local.rotation).normalize();
            let mut out = Node {
                name: named(node.name()),
                children: node
                    .children()
                    .iter()
                    .map(|c| Index::new(*c as u32))
                    .collect(),
                translation: (local.translation != [0.0; 3]).then_some(local.translation),
                rotation: (rotation.w != 1.0 && rotation.is_finite()).then(|| rotation.to_array()),
                scale: (local.scale != [1.0; 3]).then_some(local.scale),
                ..Node::default()
            };
            if !node.visible() {
                out.extensions
                    .insert("KHR_node_visibility".into(), json!({ "visible": false }));
                self.context
                    .asset
                    .document
                    .use_extension("KHR_node_visibility", false);
            }
            self.context.asset.document.push(out);
        }
        for (index, node) in self.scene.nodes().iter().enumerate() {
            if let Some(camera) = node.camera() {
                let camera = self.camera(&self.scene.cameras()[camera]);
                self.context.asset.document.nodes[index].camera = Some(camera);
            }
            if let Some(light) = node.light() {
                let light = self.light(&self.scene.lights()[light]);
                self.context.asset.document.nodes[index]
                    .extensions
                    .insert("KHR_lights_punctual".into(), json!({ "light": light }));
            }
            let Some(mesh) = node.mesh() else { continue };
            let Some(converted) = self.mesh(mesh, node.materials())? else {
                continue;
            };
            let doc = &mut self.context.asset.document;
            let geometry = matrix(node.geometry_to_node());
            let target = if geometry.abs_diff_eq(DMat4::IDENTITY, 1e-9) {
                Index::new(index as u32)
            } else {
                // An offset of the geometry alone, shared by several nodes.
                let child = doc.push(Node {
                    name: named(node.name()).map(|name| name + " geometry"),
                    matrix: Some(geometry.to_cols_array()),
                    ..Node::default()
                });
                doc.nodes[index].children.push(child);
                child
            };
            doc[target].mesh = Some(converted);
            self.mesh_nodes[mesh].push(target);
        }
        Ok(())
    }

    fn mesh(&mut self, index: usize, materials: &[usize]) -> Result<Option<Index<Mesh>>> {
        let source = &self.scene.meshes()[index];
        if self.meshes[index].is_none() {
            let converted = self.convert(source)?;
            self.meshes[index] = Some(converted);
        }
        let materials = if materials.is_empty() {
            source.materials()
        } else {
            materials
        };
        let Some(converted) = &mut self.meshes[index] else {
            return Ok(None);
        };
        if converted.primitives.is_empty() {
            return Ok(None);
        }
        if let Some((_, mesh)) = converted
            .variants
            .iter()
            .find(|(known, _)| known == materials)
        {
            return Ok(Some(*mesh));
        }
        let primitives = converted
            .primitives
            .iter()
            .map(|(primitive, slot)| {
                let material = materials.get(*slot).and_then(|m| self.materials.get(*m));
                Primitive {
                    material: material.copied(),
                    ..primitive.clone()
                }
            })
            .collect();
        let mut mesh = Mesh {
            name: named(source.name()).or_else(|| {
                let node = source.instances().first()?;
                named(self.scene.nodes()[*node].name())
            }),
            primitives,
            ..Mesh::default()
        };
        if !converted.targets.is_empty() {
            let channels = self.scene.blend_channels();
            let names: Vec<&str> = converted
                .targets
                .iter()
                .map(|(channel, key)| {
                    let channel = &channels[*channel];
                    let shape = channel.keyframes.get(*key);
                    let shape = shape.map(|key| self.scene.blend_shapes()[key.shape].name.as_str());
                    match shape {
                        Some(shape) if channel.keyframes.len() > 1 || channel.name.is_empty() => {
                            shape
                        }
                        _ => channel.name.as_str(),
                    }
                })
                .collect();
            mesh.extras = Some(json!({ "targetNames": names }));
            mesh.weights = converted
                .targets
                .iter()
                .map(|(channel, key)| channels[*channel].keyframes[*key].effective_weight)
                .collect();
        }
        let mesh = self.context.asset.document.push(mesh);
        converted.variants.push((materials.to_vec(), mesh));
        Ok(Some(mesh))
    }

    fn convert(&mut self, mesh: &fbx::Mesh) -> Result<Converted> {
        let mut points = Points {
            positions: mesh
                .positions()
                .values()
                .iter()
                .map(|p| p.map(|v| v as f32))
                .collect(),
            ..Points::default()
        };
        let count = points.positions.len();
        let unbound = self.weights(mesh, &mut points);
        let mut targets = Vec::new();
        for deformer in mesh.blend_deformers() {
            for channel in &self.scene.blend_deformers()[*deformer].channels {
                for (key, frame) in self.scene.blend_channels()[*channel]
                    .keyframes
                    .iter()
                    .enumerate()
                {
                    let shape = &self.scene.blend_shapes()[frame.shape];
                    let streams = 1 + usize::from(!shape.normal_offsets.is_empty());
                    self.context
                        .spend(count.saturating_mul(streams * size_of::<[f32; 3]>()))?;
                    let spread = |offsets: &[[f64; 3]]| {
                        let mut all = vec![[0.0f32; 3]; count];
                        for (vertex, offset) in shape.offset_vertices.iter().zip(offsets) {
                            if let Some(slot) = all.get_mut(*vertex as usize) {
                                *slot = offset.map(|v| v as f32);
                            }
                        }
                        all
                    };
                    points.morphs.push(Morph {
                        positions: spread(&shape.position_offsets),
                        normals: if shape.normal_offsets.is_empty() {
                            Vec::new()
                        } else {
                            spread(&shape.normal_offsets)
                        },
                    });
                    targets.push((*channel, key));
                }
            }
        }

        // The triangles of each face follow one another in face order.
        let mut starts = Vec::with_capacity(mesh.faces().len());
        let mut next = 0;
        for face in mesh.faces() {
            starts.push(next);
            next += face.count.saturating_sub(2) as usize * 3;
        }
        if next != mesh.triangles().len() {
            return Err(fail!(
                "the triangles of mesh {:?} do not match its faces",
                mesh.name()
            ));
        }
        let coordinates = &mesh.uv_sets()[..mesh.uv_sets().len().min(COORDINATES)];
        let colors = &mesh.color_sets()[..mesh.color_sets().len().min(COLORS)];
        if mesh.uv_sets().len() > COORDINATES || mesh.color_sets().len() > COLORS {
            self.context.note(format!(
                "only the first {COORDINATES} sets of texture coordinates and {COLORS} of colours \
                 of {:?} were kept",
                mesh.name()
            ));
        }
        let mut primitives = Vec::new();
        for part in mesh.parts() {
            let mut corners = Corners {
                coordinates: vec![Vec::new(); coordinates.len()],
                colors: vec![Vec::new(); colors.len()],
                ..Corners::default()
            };
            for face in part.face_indices() {
                let face = *face as usize;
                let (Some(start), Some(count)) = (
                    starts.get(face),
                    mesh.faces().get(face).map(|face| face.count),
                ) else {
                    continue;
                };
                let end = start + count.saturating_sub(2) as usize * 3;
                for corner in &mesh.triangles()[*start..end] {
                    let corner = *corner as usize;
                    let point = mesh.positions().indices().get(corner);
                    corners.points.push(point.copied().unwrap_or(u32::MAX));
                    if let Some(normals) = mesh.normals() {
                        let normal = normals.get(corner).unwrap_or_default();
                        corners.normals.push(normal.map(|v| v as f32));
                    }
                    for (set, out) in coordinates.iter().zip(&mut corners.coordinates) {
                        let [u, v] = set.uv().get(corner).unwrap_or_default();
                        out.push([u as f32, (1.0 - v) as f32]);
                    }
                    for (set, out) in colors.iter().zip(&mut corners.colors) {
                        let color = set.color().get(corner).unwrap_or([1.0; 4]);
                        out.push(color.map(|v| v as f32));
                    }
                }
            }
            if let Some(primitive) =
                add_primitive(&mut self.context.asset, &points, &corners, None)?
            {
                primitives.push((primitive, part.material_slot() as usize));
            }
        }
        Ok(Converted {
            primitives,
            targets,
            unbound,
            variants: Vec::new(),
        })
    }

    /// The strongest joints of each point. Slot numbers are the clusters
    /// of the first skin deformer, in order; one more slot stands for the
    /// mesh itself and holds points without any joint. Returns whether there
    /// are such points.
    fn weights(&mut self, mesh: &fbx::Mesh, points: &mut Points) -> bool {
        let Some(skin) = mesh.skin_deformers().first() else {
            return false;
        };
        let skin = &self.scene.skin_deformers()[*skin];
        if skin.clusters.is_empty() {
            return false;
        }
        if mesh.skin_deformers().len() > 1 {
            self.context.note(format!(
                "{:?} has several skins; the first was used",
                mesh.name()
            ));
        }
        let most = if self.context.choices.more_joints {
            8
        } else {
            4
        };
        let mut unbound = false;
        let mut lost: f64 = 0.0;
        for point in 0..points.positions.len() {
            let mut influences: Vec<(usize, f64)> = skin
                .vertices
                .get(point)
                .and_then(|v| {
                    skin.weights
                        .get(v.weight_begin..v.weight_begin + v.num_weights)
                })
                .unwrap_or_default()
                .iter()
                .map(|weight| (weight.cluster_index, weight.weight))
                .filter(|(slot, weight)| *weight > 0.0 && *slot < skin.clusters.len())
                .collect();
            influences.sort_by(|a, b| b.1.total_cmp(&a.1));
            let all: f64 = influences.iter().map(|(_, weight)| weight).sum();
            influences.truncate(most);
            let kept: f64 = influences.iter().map(|(_, weight)| weight).sum();
            if kept <= 0.0 {
                influences = vec![(skin.clusters.len(), 1.0)];
                unbound = true;
            } else {
                lost = lost.max(1.0 - kept / all);
            }
            points.attach(&influences);
        }
        points.drop_empty_joints();
        if lost > 0.01 {
            self.context.note(format!(
                "{:?} has points with more than {most} joints; the weakest were dropped (up to {:.0} % of the weight{})",
                mesh.name(),
                lost * 100.0,
                if most == 4 { "; --more-joints keeps eight" } else { "" }
            ));
        }
        unbound
    }

    fn skins(&mut self) -> Result<()> {
        for (index, mesh) in self.scene.meshes().iter().enumerate() {
            let Some(skin) = mesh.skin_deformers().first() else {
                continue;
            };
            let skin = &self.scene.skin_deformers()[*skin];
            if skin.clusters.is_empty() {
                continue;
            }
            for node in self.mesh_nodes[index].clone() {
                let mut joints: Vec<Index<Node>> = Vec::new();
                let mut binds: Vec<[f32; 16]> = Vec::new();
                for cluster in &skin.clusters {
                    let cluster = &self.scene.skin_clusters()[*cluster];
                    joints.push(
                        cluster
                            .bone_node
                            .map_or(node, |bone| Index::new(bone as u32)),
                    );
                    let bind = matrix(&cluster.geometry_to_bone);
                    binds.push(bind.to_cols_array().map(|v| v as f32));
                }
                if self.meshes[index].as_ref().is_some_and(|mesh| mesh.unbound) {
                    joints.push(node);
                    binds.push(DMat4::IDENTITY.as_mat4().to_cols_array());
                }
                // A joint may appear once; clusters can share a bone.
                let mut seen = HashMap::new();
                for slot in 0..joints.len() {
                    if seen.insert(joints[slot], slot).is_some() {
                        let doc = &mut self.context.asset.document;
                        let copy = doc.push(Node {
                            name: doc.nodes[joints[slot].get()].name.clone(),
                            ..Node::default()
                        });
                        let original = joints[slot];
                        doc[original].children.push(copy);
                        joints[slot] = copy;
                    }
                }
                let accessor = self.context.asset.add_vectors(&binds, None, false)?;
                let doc = &mut self.context.asset.document;
                let skin = doc.push(Skin {
                    name: named(&skin.name),
                    inverse_bind_matrices: Some(accessor),
                    joints,
                    ..Skin::default()
                });
                doc[node].skin = Some(skin);
            }
        }
        Ok(())
    }

    fn animations(&mut self) -> Result<()> {
        let mut options = fbx::BakeOptions::default();
        options.trim_start_time = true;
        for (index, stack) in self.scene.animation_stacks().iter().enumerate() {
            let baked = self.scene.bake_animation(Some(index), &options)?;
            let mut animation = Animation {
                name: named(&stack.name),
                ..Animation::default()
            };
            for node in &baked.nodes {
                let target = Index::new(node.node as u32);
                let rest = self.scene.nodes()[node.node].local_transform();
                self.channel(
                    &mut animation,
                    target,
                    "translation",
                    &node.translation_keys,
                    rest.translation,
                )?;
                self.channel(
                    &mut animation,
                    target,
                    "rotation",
                    &node.rotation_keys,
                    rest.rotation,
                )?;
                self.channel(
                    &mut animation,
                    target,
                    "scale",
                    &node.scale_keys,
                    rest.scale,
                )?;
            }
            self.morph_channels(&mut animation, &baked)?;
            if !animation.channels.is_empty() {
                self.context.asset.document.push(animation);
            }
        }
        Ok(())
    }

    fn channel<const N: usize>(
        &mut self,
        animation: &mut Animation,
        node: Index<Node>,
        path: &str,
        keys: &[fbx::BakedKey<N>],
        rest: [f64; N],
    ) -> Result<()> {
        let still = |value: &[f64; N]| value.iter().zip(rest).all(|(a, b)| (a - b).abs() < 1e-7);
        if keys.iter().all(|key| still(&key.value)) {
            return Ok(());
        }
        let keys: Vec<(f64, [f64; N])> = keys.iter().map(|key| (key.time, key.value)).collect();
        let values: Vec<[f32; N]> = keys
            .iter()
            .map(|(_, value)| {
                let length = match path {
                    "rotation" => value.iter().map(|v| v * v).sum::<f64>().sqrt(),
                    _ => 1.0,
                };
                value.map(|v| (v / length) as f32)
            })
            .collect();
        let times: Vec<f64> = keys.iter().map(|(time, _)| *time).collect();
        self.add_channel(animation, node, path, &times, values.as_flattened(), N)
    }

    /// Adds a linear channel; `width` floats belong to each key.
    fn add_channel(
        &mut self,
        animation: &mut Animation,
        node: Index<Node>,
        path: &str,
        times: &[f64],
        values: &[f32],
        width: usize,
    ) -> Result<()> {
        // Times grow strictly even after rounding to single precision.
        let mut input: Vec<[f32; 1]> = Vec::with_capacity(times.len());
        let mut output: Vec<f32> = Vec::with_capacity(values.len());
        for (time, value) in times.iter().zip(values.chunks_exact(width)) {
            let time = (*time as f32).max(0.0);
            if input.last().is_some_and(|[last]| time <= *last) {
                output.truncate(output.len() - width);
            } else {
                input.push([time]);
            }
            output.extend_from_slice(value);
        }
        let asset = &mut self.context.asset;
        let input = asset.add_vectors(&input, None, true)?;
        let output = match width {
            3 if path != "weights" => asset.add_vectors(output.as_chunks::<3>().0, None, false)?,
            4 if path != "weights" => asset.add_vectors(output.as_chunks::<4>().0, None, false)?,
            _ => asset.add_vectors(output.as_chunks::<1>().0, None, false)?,
        };
        let sampler = animation.samplers.len() as u32;
        animation.samplers.push(AnimationSampler {
            input,
            output,
            ..AnimationSampler::default()
        });
        animation.channels.push(Channel {
            sampler,
            target: ChannelTarget {
                node: Some(node),
                path: path.to_owned(),
                ..ChannelTarget::default()
            },
            ..Channel::default()
        });
        Ok(())
    }

    /// Blend channels animate one percentage each; glTF wants the weights of
    /// all targets at common times.
    fn morph_channels(
        &mut self,
        animation: &mut Animation,
        baked: &fbx::BakedAnimation,
    ) -> Result<()> {
        let mut curves: HashMap<i64, Vec<(f64, f64)>> = HashMap::new();
        for property in baked
            .properties
            .iter()
            .filter(|p| p.name == b"DeformPercent")
        {
            let keys = property
                .keys
                .iter()
                .map(|key| (key.time, key.value[0] / 100.0));
            curves.insert(property.source_id, keys.collect());
        }
        if curves.is_empty() {
            return Ok(());
        }
        let channels = self.scene.blend_channels();
        for mesh in 0..self.meshes.len() {
            let Some(targets) = self.meshes[mesh].as_ref().map(|m| m.targets.clone()) else {
                continue;
            };
            let curve = |channel: usize| channels[channel].source_id.and_then(|id| curves.get(&id));
            let mut times: Vec<f64> = Vec::new();
            for (channel, key) in &targets {
                let Some(curve) = curve(*channel) else {
                    continue;
                };
                times.extend(curve.iter().map(|(time, _)| *time));
                // In-between targets bend where the curve passes them.
                let full = channels[*channel].keyframes[*key].target_weight;
                for pair in curve.windows(2) {
                    let ((t0, w0), (t1, w1)) = (pair[0], pair[1]);
                    for bend in [0.0, full] {
                        if (w0 - bend) * (w1 - bend) < 0.0 {
                            times.push(t0 + (t1 - t0) * (bend - w0) / (w1 - w0));
                        }
                    }
                }
            }
            times.sort_by(f64::total_cmp);
            times.dedup();
            if times.is_empty() {
                continue;
            }
            let size = times.len().saturating_mul(targets.len());
            self.context.spend(size.saturating_mul(size_of::<f32>()))?;
            let mut values = Vec::with_capacity(size);
            for time in &times {
                for (channel, key) in &targets {
                    let weight = match curve(*channel) {
                        Some(curve) => sample(curve, *time),
                        None => channels[*channel].weight,
                    };
                    let frames: Vec<f64> = channels[*channel]
                        .keyframes
                        .iter()
                        .map(|k| k.target_weight)
                        .collect();
                    values.push(share(&frames, *key, weight) as f32);
                }
            }
            for node in self.mesh_nodes[mesh].clone() {
                self.add_channel(animation, node, "weights", &times, &values, targets.len())?;
            }
        }
        Ok(())
    }

    fn camera(&mut self, camera: &fbx::Camera) -> Index<Camera> {
        let near = camera.near_plane().max(1e-3);
        let far = camera.far_plane().max(near * 1.001);
        let mut out = Camera {
            name: named(camera.name()),
            ..Camera::default()
        };
        if camera.is_orthographic() {
            let [width, height] = camera.orthographic_size();
            out.kind = "orthographic".into();
            out.orthographic = Some(Orthographic {
                xmag: (width / 2.0).max(1e-6),
                ymag: (height / 2.0).max(1e-6),
                znear: near,
                zfar: far,
                ..Orthographic::default()
            });
        } else {
            out.kind = "perspective".into();
            out.perspective = Some(Perspective {
                aspect_ratio: Some(camera.aspect_ratio()).filter(|ratio| *ratio > 0.0),
                yfov: camera.field_of_view_deg()[1].clamp(0.1, 179.0).to_radians(),
                znear: near,
                zfar: Some(far),
                ..Perspective::default()
            });
        }
        self.context.asset.document.push(out)
    }

    /// Adds a light and returns its number.
    fn light(&mut self, light: &fbx::Light) -> usize {
        let kind = match light.kind() {
            fbx::LightKind::Point => "point",
            fbx::LightKind::Directional => "directional",
            fbx::LightKind::Spot => "spot",
            other => {
                self.context
                    .note(format!("{other:?} lights became point lights"));
                "point"
            }
        };
        self.context
            .note("FBX lights have no physical unit: their brightness needs a check");
        let color = light.color().map(|v| v.clamp(0.0, 1.0));
        let intensity = if light.cast_light() {
            light.intensity().max(0.0)
        } else {
            0.0
        };
        let mut out = json!({ "type": kind, "color": color, "intensity": intensity });
        if let Some(name) = named(light.name()) {
            out["name"] = name.into();
        }
        if kind == "spot" {
            let outer = (light.outer_angle() / 2.0).clamp(0.1, 90.0).to_radians();
            let inner = (light.inner_angle() / 2.0)
                .to_radians()
                .clamp(0.0, outer * 0.999);
            out["spot"] = json!({ "innerConeAngle": inner, "outerConeAngle": outer });
        }
        let doc = &mut self.context.asset.document;
        doc.use_extension("KHR_lights_punctual", false);
        let payload = doc
            .extensions
            .entry("KHR_lights_punctual")
            .or_insert_with(|| json!({ "lights": [] }));
        match payload.get_mut("lights").and_then(Value::as_array_mut) {
            Some(lights) => {
                lights.push(out);
                lights.len() - 1
            }
            None => 0,
        }
    }

    fn materials(&mut self) -> Result<()> {
        for source in self.scene.materials() {
            let material = self.material(source)?;
            let material = self.context.asset.document.push(material);
            self.materials.push(material);
        }
        Ok(())
    }

    fn material(&mut self, source: &fbx::Material) -> Result<Material> {
        let map = |name: &str| source.pbr_map(name);
        let value = |name: &str| map(name).filter(|m| m.has_value).map(|m| m.value);
        let scalar = |name: &str| value(name).map(|v| v[0]);
        let textured = |name: &str| {
            map(name)
                .filter(|m| m.texture_enabled)
                .and_then(|m| m.texture)
        };
        let enabled = |name: &str| source.feature(name).is_some_and(|feature| feature.enabled);
        let name = source.name().to_owned();

        let classic = |name: &str| source.fbx_map(name).filter(|m| m.has_value);
        let mut opacity = match value("opacity") {
            Some(opacity) => opacity[0],
            None => {
                // Older materials store transparency, and many exporters
                // leave its factor at a value that means nothing.
                let factor = classic("transparency_factor").map_or(0.0, |m| m.value[0]);
                let color = classic("transparency_color").map(|m| m.value[0]);
                let stored = source.source_property(b"Opacity").map(|p| p.value_real[0]);
                if factor > 0.0 && factor < 1.0 {
                    1.0 - factor
                } else {
                    stored.or(color.map(|v| 1.0 - v)).unwrap_or(1.0)
                }
            }
        }
        .clamp(0.0, 1.0);
        if opacity == 0.0 {
            // Exporters disagree on the direction of this value.
            self.context.note(format!(
                "{name:?} is stored as invisible; it was made opaque"
            ));
            opacity = 1.0;
        }
        let mut base = self.image(textured("base_color"))?;
        let color = match (base, value("base_color")) {
            // A picture replaces the colour next to it.
            (Some(_), _) => [1.0; 3],
            (None, Some([r, g, b, _])) => {
                let factor = scalar("base_factor").unwrap_or(1.0);
                [r, g, b].map(|v| (v * factor).clamp(0.0, 1.0))
            }
            (None, None) => [0.8; 3],
        };
        let mut mode = (opacity < 1.0).then_some("BLEND");
        let opacity_texture = textured("opacity").or_else(|| {
            let maps = ["transparency_color", "transparency_factor"];
            let mut maps = maps.iter().filter_map(|name| source.fbx_map(name));
            maps.find(|m| m.texture_enabled && m.texture.is_some())?
                .texture
        });
        if let Some(picture) = self.image(opacity_texture)? {
            let same = base == Some(picture);
            let color_bytes = match base {
                Some(image) => Some(self.context.asset.image_bytes(image)?.into_owned()),
                None => None,
            };
            let alpha = self.context.asset.image_bytes(picture)?.into_owned();
            match texture::add_opacity(color_bytes.as_deref(), &alpha) {
                Ok((packed, cut)) => {
                    if !same {
                        let label = format!("{name} colour and opacity");
                        base = Some(self.context.add_image(&label, packed)?);
                    }
                    // Cutting would remove a part that is half clear everywhere.
                    mode = Some(if cut && opacity >= 1.0 {
                        "MASK"
                    } else {
                        "BLEND"
                    });
                }
                Err(error) => self.context.note(format!("opacity of {name:?}: {error}")),
            }
        }
        let mut surface = PbrMetallicRoughness {
            base_color_factor: Some([color[0], color[1], color[2], opacity]),
            metallic_factor: Some(scalar("metalness").unwrap_or(0.0).clamp(0.0, 1.0)),
            roughness_factor: Some(scalar("roughness").unwrap_or(0.8).clamp(0.0, 1.0)),
            ..PbrMetallicRoughness::default()
        };
        let color_texture = textured("base_color").or(opacity_texture);
        surface.base_color_texture = base.map(|image| self.texture(image, color_texture));

        let glossy = enabled("roughness_as_glossiness") || enabled("glossiness");
        let rough_texture = textured("roughness").or(textured("glossiness"));
        let rough = self.image(rough_texture)?;
        let metal = self.image(textured("metalness"))?;
        if rough.is_some() || metal.is_some() {
            let read = |image: Option<Index<Image>>| -> Result<Option<Vec<u8>>> {
                Ok(match image {
                    Some(image) => Some(self.context.asset.image_bytes(image)?.into_owned()),
                    None => None,
                })
            };
            let glossy = glossy || textured("roughness").is_none();
            match texture::pack_roughness_metalness(
                read(rough)?.as_deref(),
                glossy,
                read(metal)?.as_deref(),
            ) {
                Ok(packed) => {
                    let label = format!("{name} roughness and metalness");
                    let image = self.context.add_image(&label, packed)?;
                    let texture = rough_texture.or(textured("metalness"));
                    surface.metallic_roughness_texture = Some(self.texture(image, texture));
                    if rough.is_some() {
                        surface.roughness_factor = Some(1.0);
                    }
                    if metal.is_some() {
                        surface.metallic_factor = Some(1.0);
                    }
                }
                Err(error) => self.context.note(format!(
                    "the roughness and metalness of {name:?} were skipped: {error}"
                )),
            }
        }

        let mut out = Material {
            name: named(&name),
            pbr_metallic_roughness: Some(surface),
            alpha_mode: mode.map(str::to_owned),
            double_sided: enabled("double_sided").then_some(true),
            ..Material::default()
        };
        let bump = source
            .fbx_map("bump")
            .filter(|m| m.texture_enabled)
            .and_then(|m| m.texture);
        let normal = textured("normal_map");
        if let Some(texture) = normal.or(bump) {
            if let Some(image) = self.image(Some(texture))? {
                let bytes = self.context.asset.image_bytes(image)?.into_owned();
                if texture::looks_like_normals(&bytes) || (normal.is_some() && bump.is_none()) {
                    out.normal_texture = Some(self.texture(image, Some(texture)));
                } else {
                    // The strength has no unit in FBX; this is the look of a
                    // bump map at its default in the common programs.
                    let strength = source.fbx_map("bump_factor").filter(|m| m.has_value);
                    let strength = strength.map_or(1.0, |m| m.value[0].clamp(-10.0, 10.0));
                    let depth = texture::BUMP_DEPTH * strength as f32;
                    match texture::heights_to_normals(&bytes, depth) {
                        Ok(normals) => {
                            let label = format!("{name} normals from heights");
                            let image = self.context.add_image(&label, normals)?;
                            texture::mark_made(&mut self.context.asset.document[image]);
                            out.normal_texture = Some(self.texture(image, Some(texture)));
                            self.context.note(format!(
                                "the bump map of {name:?} became a normal map; its strength is a \
                                 guess"
                            ));
                        }
                        Err(error) => self
                            .context
                            .note(format!("the bump map of {name:?} was skipped: {error}")),
                    }
                }
            }
        }
        if let Some(texture) = textured("ambient_occlusion") {
            if let Some(image) = self.image(Some(texture))? {
                out.occlusion_texture = Some(self.texture(image, Some(texture)));
            }
        }
        let factor = scalar("emission_factor").unwrap_or(1.0).max(0.0);
        let mut glow = value("emission_color").map_or([0.0; 3], |v| [v[0], v[1], v[2]]);
        if let Some(texture) = textured("emission_color") {
            if let Some(image) = self.image(Some(texture))? {
                out.emissive_texture = Some(self.texture(image, Some(texture)));
                glow = [1.0; 3];
            }
        }
        let glow = glow.map(|v| (v * factor).max(0.0));
        let strongest = glow.into_iter().fold(0.0, f64::max);
        if strongest > 0.0 {
            out.emissive_factor = Some(glow.map(|v| v / strongest.max(1.0)));
            if strongest > 1.0 {
                out.extensions.insert(
                    "KHR_materials_emissive_strength".into(),
                    json!({ "emissiveStrength": strongest }),
                );
                let doc = &mut self.context.asset.document;
                doc.use_extension("KHR_materials_emissive_strength", false);
            }
        }
        if enabled("unlit") {
            out.extensions
                .insert("KHR_materials_unlit".into(), json!({}));
            let doc = &mut self.context.asset.document;
            doc.use_extension("KHR_materials_unlit", false);
        }
        Ok(out)
    }

    /// The picture of an FBX texture: embedded, or found near the file.
    fn image(&mut self, texture: Option<usize>) -> Result<Option<Index<Image>>> {
        let Some(index) = texture else {
            return Ok(None);
        };
        if let Some(image) = self.images.get(&index) {
            return Ok(*image);
        }
        let source = &self.scene.textures()[index];
        if source.is_layered() {
            let image = self.layers(source)?;
            self.images.insert(index, image);
            return Ok(image);
        }
        let paths = [
            source.relative_filename(),
            source.filename(),
            source.absolute_filename(),
        ];
        let written = paths
            .into_iter()
            .find(|path| !path.is_empty())
            .unwrap_or(source.name());
        let label = written
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(written)
            .to_owned();
        let bytes = if source.content().is_empty() {
            let mut found = None;
            for path in paths.into_iter().filter(|path| !path.is_empty()) {
                found = self.context.find(path);
                if found.is_some() {
                    break;
                }
            }
            found.and_then(|path| self.context.open(&path))
        } else {
            Some(source.content().to_vec())
        };
        let image = match bytes.map(|bytes| self.context.add_image(&label, bytes)) {
            Some(Ok(image)) => Some(image),
            Some(Err(error)) => {
                self.context
                    .note(format!("the texture {label} cannot be read: {error}"));
                None
            }
            None => {
                self.context.note(format!("the texture {label} is missing"));
                None
            }
        };
        self.images.insert(index, image);
        Ok(image)
    }

    /// The layers of a texture as one picture, or the lowest one when they do
    /// not lie on the surface in the same way.
    fn layers(&mut self, source: &fbx::Texture) -> Result<Option<Index<Image>>> {
        let all = self.scene.textures();
        let place = |t: &fbx::Texture| (t.uv_set().to_owned(), t.wrap());
        let mut layers = Vec::new();
        let mut together = true;
        for layer in source.layers() {
            // Layers of layers are rare, and could lead back here.
            match all.get(layer.texture).filter(|t| !t.is_layered()) {
                Some(texture) => {
                    let first = source.layers()[0].texture;
                    together &= all.get(first).map(place) == Some(place(texture));
                    match self.image(Some(layer.texture))? {
                        Some(image) => layers.push((image, layer)),
                        None => together = false,
                    }
                }
                None => together = false,
            }
        }
        if together && layers.len() > 1 {
            let mut pictures = Vec::with_capacity(layers.len());
            for (image, layer) in &layers {
                pictures.push(texture::Layer {
                    image: self.context.asset.image_bytes(*image)?,
                    mode: layer.blend_mode,
                    alpha: layer.alpha as f32,
                });
            }
            if let Some(flat) = texture::flatten(&pictures)? {
                return self.context.add_image(source.name(), flat).map(Some);
            }
        }
        let lowest = match layers.first() {
            Some((image, _)) => Some(*image),
            None => self.image(source.file_textures().first().copied())?,
        };
        if source.layers().len() > 1 {
            self.context.note(format!(
                "{:?} has several layers that cannot be put together; the lowest was used",
                source.name()
            ));
        }
        Ok(lowest)
    }

    /// The texture that says how the picture lies: the lowest layer of
    /// layered ones.
    fn placed(&self, texture: usize) -> usize {
        let source = &self.scene.textures()[texture];
        match source.file_textures().first() {
            Some(first) if source.is_layered() => *first,
            _ => texture,
        }
    }

    /// Which set of texture coordinates an FBX texture names, by its place in
    /// the meshes; they have to agree, as they can share the material.
    fn coordinates(&mut self, texture: usize) -> u32 {
        let texture = &self.scene.textures()[texture];
        let places: BTreeSet<Option<usize>> = self
            .scene
            .meshes()
            .iter()
            .map(fbx::Mesh::uv_sets)
            .filter(|sets| !sets.is_empty())
            .map(|sets| sets.iter().position(|set| set.name() == texture.uv_set()))
            .collect();
        match (places.first(), places.last()) {
            (Some(Some(first)), Some(Some(last))) if first == last && *last < COORDINATES => {
                *first as u32
            }
            (_, Some(Some(1..))) => {
                self.context.note(format!(
                    "the texture {:?} may need the coordinates {:?}, which not all meshes have at \
                     the same place; the first ones were used",
                    texture.name(),
                    texture.uv_set()
                ));
                0
            }
            _ => 0,
        }
    }

    fn texture(&mut self, image: Index<Image>, texture: Option<usize>) -> TextureInfo {
        let texture = texture.map(|t| self.placed(t));
        let wrap = texture.map_or([0, 0], |t| self.scene.textures()[t].wrap());
        let set = texture.map_or(0, |t| self.coordinates(t));
        let doc = &mut self.context.asset.document;
        let sampler = (wrap != [0, 0]).then(|| {
            let mode = |clamp: i64| (clamp == 1).then_some(33071);
            let wanted = Sampler {
                wrap_s: mode(wrap[0]),
                wrap_t: mode(wrap[1]),
                ..Sampler::default()
            };
            match doc.samplers.iter().position(|known| *known == wanted) {
                Some(index) => Index::new(index as u32),
                None => doc.push(wanted),
            }
        });
        let wanted = Texture {
            sampler,
            source: Some(image),
            ..Texture::default()
        };
        let index = match doc.textures.iter().position(|known| *known == wanted) {
            Some(index) => Index::new(index as u32),
            None => doc.push(wanted),
        };
        TextureInfo {
            index,
            tex_coord: (set > 0).then_some(set),
            ..TextureInfo::default()
        }
    }
}

/// The value of a curve of straight lines.
fn sample(curve: &[(f64, f64)], time: f64) -> f64 {
    let after = curve.partition_point(|(t, _)| *t <= time);
    match (
        after.checked_sub(1).map(|i| curve[i]),
        curve.get(after).copied(),
    ) {
        (Some((t0, w0)), Some((t1, w1))) => w0 + (w1 - w0) * (time - t0) / (t1 - t0),
        (Some((_, w)), None) | (None, Some((_, w))) => w,
        (None, None) => 0.0,
    }
}

/// How much target `key` contributes when its channel stands at `weight`;
/// `frames` are the ascending weights at which each target is reached.
fn share(frames: &[f64], key: usize, weight: f64) -> f64 {
    let own = frames[key];
    let before = if key > 0 { frames[key - 1] } else { 0.0 };
    let last = key + 1 == frames.len();
    if weight <= own || last {
        if own == before {
            return if weight >= own { 1.0 } else { 0.0 };
        }
        let share = (weight - before) / (own - before);
        // The first target also extrapolates below zero, as in FBX.
        if key == 0 {
            share
        } else {
            share.max(0.0)
        }
    } else {
        let next = frames[key + 1];
        if next == own {
            return 0.0;
        }
        (1.0 - (weight - own) / (next - own)).max(0.0)
    }
}

fn matrix(matrix: &fbx::Matrix) -> DMat4 {
    let column = |i: usize, w: f64| {
        let [x, y, z] = matrix.column(i);
        glam::DVec4::new(x, y, z, w)
    };
    DMat4::from_cols(
        column(0, 0.0),
        column(1, 0.0),
        column(2, 0.0),
        column(3, 1.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_between_targets_take_turns() {
        let frames = [0.5, 1.0];
        let shares = |weight| [share(&frames, 0, weight), share(&frames, 1, weight)];
        assert_eq!(shares(0.0), [0.0, 0.0]);
        assert_eq!(shares(0.25), [0.5, 0.0]);
        assert_eq!(shares(0.5), [1.0, 0.0]);
        assert_eq!(shares(0.75), [0.5, 0.5]);
        assert_eq!(shares(1.0), [0.0, 1.0]);
        // A single target follows the slider past both ends.
        assert_eq!(share(&[1.0], 0, 1.5), 1.5);
        assert_eq!(share(&[1.0], 0, -0.5), -0.5);
    }
}
