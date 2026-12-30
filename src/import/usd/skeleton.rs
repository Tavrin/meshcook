//! `UsdSkel`: joints as nodes, skins, the motion of joints and shapes.

use std::collections::HashMap;

use glam::DMat4;
use gltf_kit::{Index, Node, Skin};
use openusd::sdf;
use openusd::usd::{Prim, TimeCode};
use openusd::vt::Value;

use super::super::soup::{Morph, Points};
use super::moving::Moves;
use super::{parts, set_place, values, Import, Inherited, DEPTH};
use crate::error::Result;

pub(super) struct Skeleton {
    /// The path of its prim.
    path: sdf::Path,
    /// Paths such as `Hips/Spine`.
    joints: Vec<String>,
    parents: Vec<Option<usize>>,
    /// Where the joints were when the skin was attached.
    bind: Vec<DMat4>,
    /// Where they rest, relative to their parents.
    rest: Vec<DMat4>,
    motion: Option<sdf::Path>,
    /// A node for each joint, once the skeleton is part of the scene.
    pub(super) nodes: Vec<Index<Node>>,
}

/// The poses a `SkelAnimation` holds.
struct Motion {
    joints: Vec<String>,
    /// Place, turn and size of all joints.
    tracks: [Poses; 3],
}

struct Poses {
    times: Vec<f64>,
    /// For each time the numbers of all joints.
    poses: Vec<Vec<f32>>,
    /// The numbers while nothing plays, when the file has them.
    rest: Vec<f32>,
}

/// How much there is of each shape over time.
struct Weights {
    times: Vec<f64>,
    /// The numbers of all shapes, for one time after another.
    list: Vec<f32>,
    rest: Option<Vec<f32>>,
}

/// The `width` numbers at a moment, on the line between those that are known.
fn between(times: &[f64], list: &[f32], width: usize, time: f64) -> Vec<f32> {
    let after = times.partition_point(|own| *own <= time);
    let row = |at: usize| list.get(at * width..(at + 1) * width).unwrap_or_default();
    let (a, b) = (after.saturating_sub(1), after.min(times.len() - 1));
    let part = match times[b] - times[a] {
        gap if gap > 0.0 => ((time - times[a]) / gap).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    };
    let pairs = row(a).iter().zip(row(b));
    pairs.map(|(a, b)| a + (b - a) * part).collect()
}

impl Import<'_> {
    /// The number of the skeleton at `path`.
    pub(super) fn skeleton(&mut self, path: &sdf::Path) -> Result<Option<usize>> {
        if let Some(known) = self.skeletons.iter().position(|s| s.path == *path) {
            return Ok(Some(known));
        }
        let Ok(prim) = self.stage.prim(path.clone()) else {
            return Ok(None);
        };
        let joints = self.list(&prim.attribute("joints"), values::words)?;
        let Some(joints) = joints.filter(|joints| !joints.is_empty()) else {
            return Ok(None);
        };
        self.context.spend(joints.len().saturating_mul(1024))?;
        let places: HashMap<&str, usize> = joints
            .iter()
            .enumerate()
            .map(|(slot, joint)| (joint.as_str(), slot))
            .collect();
        let parents: Vec<Option<usize>> = joints
            .iter()
            .map(|joint| {
                let mut path = joint.as_str();
                for _ in 0..DEPTH {
                    let (above, _) = path.rsplit_once('/')?;
                    if let Some(slot) = places.get(above) {
                        return Some(*slot);
                    }
                    path = above;
                }
                None
            })
            .collect();
        let mut read = |name: &str| -> Result<Option<Vec<DMat4>>> {
            let list = self.list(&prim.attribute(name), values::matrices)?;
            let fits =
                |list: &Vec<DMat4>| list.len() == joints.len() && list.iter().all(DMat4::is_finite);
            Ok(list.filter(fits))
        };
        let (bind, rest) = (read("bindTransforms")?, read("restTransforms")?);
        if bind.is_none() {
            self.count("skeletons do not say how their skin was attached", &prim);
        }
        let rest = match (rest, &bind) {
            (Some(rest), _) => rest,
            (None, Some(bind)) => bind
                .iter()
                .zip(&parents)
                .map(|(own, parent)| match parent {
                    Some(parent) => inverse(&bind[*parent]) * *own,
                    None => *own,
                })
                .collect(),
            (None, None) => vec![DMat4::IDENTITY; joints.len()],
        };
        let bind = bind.unwrap_or_else(|| {
            let world = |joint: usize| {
                let (mut all, mut at) = (rest[joint], parents[joint]);
                while let Some(parent) = at {
                    all = rest[parent] * all;
                    at = parents[parent];
                }
                all
            };
            (0..joints.len()).map(world).collect()
        });
        self.skeletons.push(Skeleton {
            path: path.clone(),
            joints,
            parents,
            bind,
            rest,
            motion: None,
            nodes: Vec::new(),
        });
        Ok(Some(self.skeletons.len() - 1))
    }

    /// Adds the joints below the node of the skeleton.
    pub(super) fn skeleton_nodes(
        &mut self,
        prim: &Prim,
        here: &Inherited,
        node: Index<Node>,
    ) -> Result<()> {
        let Some(index) = self.skeleton(prim.path())? else {
            return Ok(());
        };
        if !self.skeletons[index].nodes.is_empty() {
            return Ok(());
        }
        let skeleton = &mut self.skeletons[index];
        let doc = &mut self.context.asset.document;
        let mut slanted = false;
        for (joint, rest) in skeleton.joints.iter().zip(&skeleton.rest) {
            let mut out = Node {
                name: super::named(joint.rsplit('/').next().unwrap_or(joint)),
                ..Node::default()
            };
            set_place(&mut out, rest);
            if out.matrix.take().is_some() {
                let (place, turn, size, _) = parts(rest);
                out.translation = Some(place);
                out.rotation = Some(turn);
                out.scale = Some(size);
                slanted = true;
            }
            skeleton.nodes.push(doc.push(out));
        }
        for (joint, parent) in skeleton.nodes.iter().zip(&skeleton.parents) {
            let parent = parent.map_or(node, |parent| skeleton.nodes[parent]);
            doc[parent].children.push(*joint);
        }
        skeleton.motion.clone_from(&here.motion);
        if slanted {
            self.count("joints rest with a slant, which glTF cannot hold", prim);
        }
        if let Some(motion) = &here.motion {
            self.pose(index, motion)?;
        }
        Ok(())
    }

    /// Lets the joints follow a `SkelAnimation`.
    fn pose(&mut self, skeleton: usize, motion: &sdf::Path) -> Result<()> {
        let Some(motion) = self.motion(motion)? else {
            return Ok(());
        };
        let names = ["translation", "rotation", "scale"];
        let mut slots: HashMap<&str, usize> = HashMap::new();
        for (slot, name) in motion.joints.iter().enumerate() {
            slots.entry(name).or_insert(slot);
        }
        for joint in 0..self.skeletons[skeleton].joints.len() {
            let own = &self.skeletons[skeleton];
            let node = own.nodes[joint];
            let Some(slot) = slots.get(own.joints[joint].as_str()).copied() else {
                continue;
            };
            for (path, Poses { times, poses, rest }) in names.into_iter().zip(&motion.tracks) {
                let width = if path == "rotation" { 4 } else { 3 };
                let size = poses.len().saturating_mul(width * 4 + 16);
                self.context.spend(size)?;
                let mut list: Vec<f32> = Vec::with_capacity(poses.len() * width);
                for pose in poses {
                    let Some(value) = pose.get(slot * width..(slot + 1) * width) else {
                        break;
                    };
                    let mut value = value.to_vec();
                    if path == "rotation" {
                        // The same turn has two signs; neighbours agree.
                        let last = list.last_chunk::<4>();
                        let dot = last.map(|last| last.iter().zip(&value).map(|(a, b)| a * b));
                        let sign = if dot.is_some_and(|dot| dot.sum::<f32>() < 0.0) {
                            -1.0
                        } else {
                            1.0
                        };
                        let length = value.iter().map(|v| v * v).sum::<f32>().sqrt();
                        value.iter_mut().for_each(|v| *v *= sign / length);
                    }
                    list.extend(value);
                }
                let resting = rest.get(slot * width..(slot + 1) * width).map(|rest| {
                    let length = rest.iter().map(|v| v * v).sum::<f32>().sqrt();
                    let length = if path == "rotation" { length } else { 1.0 };
                    rest.iter().map(|v| v / length).collect::<Vec<f32>>()
                });
                if list.len() == times.len() * width {
                    self.track(node, path, times, list, resting.as_deref());
                } else if let Some(resting) = resting {
                    self.rest(node, path, &resting);
                }
            }
        }
        Ok(())
    }

    fn motion(&mut self, path: &sdf::Path) -> Result<Option<Motion>> {
        let Ok(prim) = self.stage.prim(path.clone()) else {
            return Ok(None);
        };
        let Some(joints) = self.list(&prim.attribute("joints"), values::words)? else {
            return Ok(None);
        };
        let mut read = |name: &str, width: usize| -> Result<Poses> {
            let attribute = prim.attribute(name);
            let mut times = self.clip(attribute.time_sample_times().unwrap_or_default());
            // A pose that holds still has no times of its own.
            let moments: Vec<TimeCode> = match times.is_empty() {
                true => vec![TimeCode::EARLIEST],
                false => times.iter().copied().map(TimeCode::new).collect(),
            };
            times = match times.is_empty() {
                true => vec![0.0],
                false => times,
            };
            let plain = |value: Value| match width {
                4 => values::quaternions(value).map(Vec::into_flattened),
                _ => values::vectors3(value).map(Vec::into_flattened),
            };
            let query = attribute.query();
            let mut poses = Vec::with_capacity(moments.len());
            for moment in moments {
                let pose = self.paid(values::over(&query, moment), plain)?;
                poses.push(pose.unwrap_or_default());
            }
            let rest = self.paid(values::resting(&attribute), plain)?;
            let rest = rest.unwrap_or_default();
            Ok(Poses { times, poses, rest })
        };
        let tracks = [
            read("translations", 3)?,
            read("rotations", 4)?,
            read("scales", 3)?,
        ];
        Ok(Some(Motion { joints, tracks }))
    }

    /// Binds the meshes to the joints, and moves their shapes.
    pub(super) fn skins(&mut self) -> Result<()> {
        for skinned in std::mem::take(&mut self.skinned) {
            let mut motion = skinned.motion.clone();
            if let Some(index) = skinned.skeleton {
                if self.skeletons[index].nodes.is_empty() {
                    // It stands outside of what was read.
                    let path = self.skeletons[index].path.clone();
                    let node = self.context.asset.document.push(Node::default());
                    self.roots.push(node);
                    if let Ok(prim) = self.stage.prim(path.clone()) {
                        let above = self.inherit_above(&path);
                        let here = self.inherit(&prim, &above);
                        self.context.asset.document[node].name = super::label(&prim);
                        self.skeleton_nodes(&prim, &here, node)?;
                    }
                }
                match &self.skeletons[index].motion {
                    Some(own) => motion = Some(own.clone()),
                    None => {
                        if let Some(motion) = &motion {
                            self.pose(index, motion)?;
                            self.skeletons[index].motion = Some(motion.clone());
                        }
                    }
                }
                if skinned.weighted {
                    let skin = self.skin(&skinned.prim, index)?;
                    self.context.asset.document[skinned.node].skin = Some(skin);
                }
            }
            let own = match motion.filter(|_| !skinned.shapes.is_empty()) {
                Some(motion) => self.shape_weights(&skinned.shapes, &motion)?,
                None => None,
            };
            self.weigh(
                skinned.node,
                skinned.shapes.len(),
                own,
                skinned.moves.as_deref(),
            )?;
        }
        Ok(())
    }

    fn skin(&mut self, prim: &Prim, index: usize) -> Result<Index<Skin>> {
        let shape = values::of(prim, "primvars:skel:geomBindTransform").and_then(values::matrices);
        let shape = shape.and_then(|list| list.first().copied());
        let shape = shape.filter(DMat4::is_finite).unwrap_or(DMat4::IDENTITY);
        let key = (index, shape.to_cols_array().map(f64::to_bits));
        if let Some(known) = self.skins.get(&key) {
            return Ok(*known);
        }
        let skeleton = &self.skeletons[index];
        let binds: Vec<[f32; 16]> = skeleton
            .bind
            .iter()
            .map(|bind| {
                let mut all = (inverse(bind) * shape).as_mat4().to_cols_array();
                // The last row of an inverse is not quite what glTF asks for.
                for (at, value) in [(3, 0.0), (7, 0.0), (11, 0.0), (15, 1.0)] {
                    all[at] = value;
                }
                all
            })
            .collect();
        let accessor = self.context.asset.add_vectors(&binds, None, false)?;
        let skin = self.context.asset.document.push(Skin {
            name: super::named(skeleton.path.name().unwrap_or_default()),
            inverse_bind_matrices: Some(accessor),
            joints: skeleton.nodes.clone(),
            ..Skin::default()
        });
        self.skins.insert(key, skin);
        Ok(skin)
    }

    /// Moves the shapes of a mesh: `own` are the ones an animation names,
    /// `moves` those it passes through by itself, which come after them.
    fn weigh(
        &mut self,
        node: Index<Node>,
        shapes: usize,
        own: Option<Weights>,
        moves: Option<&Moves>,
    ) -> Result<()> {
        let Some(moves) = moves else {
            if let Some(own) = own {
                self.track(node, "weights", &own.times, own.list, own.rest.as_deref());
            }
            return Ok(());
        };
        let own = own.unwrap_or_else(|| Weights {
            times: vec![0.0],
            list: vec![0.0; shapes],
            rest: None,
        });
        let mut times = moves.times.clone();
        if own.times.len() > 1 {
            times.extend(&own.times);
            times.sort_by(f64::total_cmp);
            times.dedup();
        }
        let width = shapes + moves.names.len();
        self.context
            .spend(times.len().saturating_mul(width).saturating_mul(4))?;
        let mut list = Vec::with_capacity(times.len() * width);
        for time in &times {
            list.extend(between(&own.times, &own.list, shapes, *time));
            let count = moves.names.len();
            list.extend(between(&moves.times, &moves.weights, count, *time));
        }
        let first = own.list.get(..shapes).unwrap_or_default().to_vec();
        let mut rest = own.rest.unwrap_or(first);
        rest.resize(width, 0.0);
        self.track(node, "weights", &times, list, Some(&rest));
        Ok(())
    }

    fn shape_weights(&mut self, shapes: &[String], motion: &sdf::Path) -> Result<Option<Weights>> {
        let Ok(prim) = self.stage.prim(motion.clone()) else {
            return Ok(None);
        };
        let names = self.list(&prim.attribute("blendShapes"), values::words)?;
        let names = names.unwrap_or_default();
        let mut known: HashMap<&str, usize> = HashMap::new();
        for (slot, name) in names.iter().enumerate() {
            known.entry(name).or_insert(slot);
        }
        let slots: Vec<Option<usize>> = shapes
            .iter()
            .map(|shape| known.get(shape.as_str()).copied())
            .collect();
        if slots.iter().all(Option::is_none) {
            return Ok(None);
        }
        let attribute = prim.attribute("blendShapeWeights");
        let mut times = self.clip(attribute.time_sample_times().unwrap_or_default());
        let moments: Vec<TimeCode> = match times.is_empty() {
            true => vec![TimeCode::EARLIEST],
            false => times.iter().copied().map(TimeCode::new).collect(),
        };
        if times.is_empty() {
            times = vec![0.0];
        }
        let own = |weights: Option<Vec<f32>>| -> Vec<f32> {
            let weights = weights.unwrap_or_default();
            let weight = |slot: &Option<usize>| slot.and_then(|slot| weights.get(slot).copied());
            let all = slots.iter().map(|slot| weight(slot).unwrap_or(0.0));
            all.collect()
        };
        let query = attribute.query();
        let mut list = Vec::new();
        for moment in moments {
            let size = names.len().max(shapes.len());
            self.context.spend(size.saturating_mul(4))?;
            list.extend(own(self.paid(values::over(&query, moment), values::floats)?));
        }
        let resting = self.paid(values::resting(&attribute), values::floats)?;
        let rest = resting.map(|rest| own(Some(rest)));
        Ok(Some(Weights { times, list, rest }))
    }

    /// Reads which joints move which points. False when none do.
    pub(super) fn weights(
        &mut self,
        prim: &Prim,
        skeleton: usize,
        points: &mut Points,
    ) -> Result<bool> {
        let indices = prim.attribute("primvars:skel:jointIndices");
        let weights = prim.attribute("primvars:skel:jointWeights");
        let (Some(slots), Some(list)) = (
            self.list(&indices, values::integers)?,
            self.list(&weights, values::floats)?,
        ) else {
            return Ok(false);
        };
        let count = points.positions.len();
        let word = |name: &str| indices.metadata::<openusd::tf::Token>(name).ok().flatten();
        let same = word("interpolation").is_none_or(|word| word.as_str() == "constant");
        let each = indices.metadata::<i32>("elementSize").ok().flatten();
        let each = each.and_then(|size| usize::try_from(size).ok());
        // The number is often left out, and follows from the lengths.
        let each = match (each.filter(|size| *size > 1), same) {
            (Some(each), _) => each,
            (None, true) => slots.len(),
            (None, false) => slots.len() / count.max(1),
        };
        let needed = if same {
            each
        } else {
            each.saturating_mul(count)
        };
        if each == 0 || slots.len() != list.len() || slots.len() < needed {
            self.count("meshes have joint weights that do not match them", prim);
            return Ok(false);
        }
        if values::word(prim, "primvars:skel:skinningMethod").is_some_and(|m| m != "classicLinear")
        {
            self.count("meshes bend by another method than glTF, which shows", prim);
        }
        self.context.spend(count.saturating_mul(24))?;
        // A mesh may name joints of its own order.
        let own = self.list(&prim.attribute("skel:joints"), values::words)?;
        let joints = &self.skeletons[skeleton].joints;
        let mut known: HashMap<&str, usize> = HashMap::new();
        for (slot, joint) in joints.iter().enumerate() {
            known.entry(joint).or_insert(slot);
        }
        let place = |slot: i32| -> Option<usize> {
            let slot = usize::try_from(slot).ok()?;
            match &own {
                Some(own) => known.get(own.get(slot)?.as_str()).copied(),
                None => (slot < joints.len()).then_some(slot),
            }
        };
        let mut places: HashMap<i32, Option<usize>> = HashMap::new();
        let more = self.context.choices.more_joints;
        let most = if more { 8 } else { 4 };
        let (mut lost, mut unbound) = (0.0f64, false);
        let mut gather = |start: usize| {
            let mut pulls: Vec<(usize, f64)> = Vec::new();
            for at in start..start + each {
                let weight = f64::from(list[at]);
                if !(weight.is_finite() && weight > 0.0) {
                    continue;
                }
                let slot = *places.entry(slots[at]).or_insert_with(|| place(slots[at]));
                let Some(slot) = slot.filter(|slot| *slot <= usize::from(u16::MAX)) else {
                    continue;
                };
                pulls.push((slot, weight));
            }
            // A joint may come more than once.
            pulls.sort_by_key(|(slot, _)| *slot);
            pulls.dedup_by(|(slot, weight), (last, sum)| {
                let again = slot == last;
                *sum += if again { *weight } else { 0.0 };
                again
            });
            pulls.sort_by(|a, b| b.1.total_cmp(&a.1));
            let all: f64 = pulls.iter().map(|(_, weight)| weight).sum();
            pulls.truncate(most);
            let kept: f64 = pulls.iter().map(|(_, weight)| weight).sum();
            if pulls.is_empty() {
                pulls.push((0, 1.0));
                unbound = true;
            } else {
                lost = lost.max(1.0 - kept / all);
            }
            pulls
        };
        let everywhere = same.then(|| gather(0));
        for point in 0..count {
            match &everywhere {
                Some(pulls) => points.attach(pulls),
                None => points.attach(&gather(point * each)),
            }
        }
        points.drop_empty_joints();
        if unbound {
            let what = "meshes have points without a joint, which follow the first one";
            self.count(what, prim);
        }
        if lost > 0.01 {
            self.context.note(format!(
                "{:?} has points with more than {most} joints; the weakest were dropped (up to {:.0} % of the weight{})",
                prim.path().name().unwrap_or_default(),
                lost * 100.0,
                if more { "" } else { "; --more-joints keeps eight" }
            ));
        }
        Ok(true)
    }

    /// Reads the shapes a mesh can change to, and returns their names.
    pub(super) fn shapes(&mut self, prim: &Prim, points: &mut Points) -> Result<Vec<String>> {
        let names = self.list(&prim.attribute("skel:blendShapes"), values::words)?;
        let names = names.unwrap_or_default();
        let targets = prim.relationship("skel:blendShapeTargets");
        let targets = targets.forwarded_targets().unwrap_or_default();
        let count = points.positions.len();
        let mut kept = Vec::new();
        for (name, target) in names.into_iter().zip(targets) {
            let Ok(shape) = self.stage.prim(target) else {
                continue;
            };
            let mut read = |name: &str| self.list(&shape.attribute(name), values::vectors3);
            let Some(offsets) = read("offsets")? else {
                continue;
            };
            let turns = read("normalOffsets")?.filter(|turns| turns.len() == offsets.len());
            self.context
                .spend(count.saturating_mul(size_of::<[[f32; 3]; 2]>()))?;
            let places = self.list(&shape.attribute("pointIndices"), values::integers)?;
            let spread = |offsets: &[[f32; 3]]| {
                let mut all = vec![[0.0f32; 3]; count];
                for (at, offset) in offsets.iter().enumerate() {
                    let point = match &places {
                        Some(places) => places.get(at).and_then(|p| usize::try_from(*p).ok()),
                        None => Some(at),
                    };
                    let slot = point.and_then(|point| all.get_mut(point));
                    if let (Some(slot), true) = (slot, offset.iter().all(|v| v.is_finite())) {
                        *slot = *offset;
                    }
                }
                all
            };
            points.morphs.push(Morph {
                positions: spread(&offsets),
                normals: turns.map(|turns| spread(&turns)).unwrap_or_default(),
            });
            let between = shape.authored_property_names().unwrap_or_default();
            if between
                .iter()
                .any(|name| name.as_str().starts_with("inbetweens:"))
            {
                self.count("shapes have steps in between, which were left out", &shape);
            }
            kept.push(name);
        }
        // glTF wants normals for all shapes or none.
        if points.morphs.iter().any(|morph| morph.normals.is_empty()) {
            for morph in &mut points.morphs {
                morph.normals = Vec::new();
            }
        }
        Ok(kept)
    }
}

/// The inverse, or no change where there is none.
fn inverse(matrix: &DMat4) -> DMat4 {
    let inverse = matrix.inverse();
    if inverse.is_finite() {
        inverse
    } else {
        DMat4::IDENTITY
    }
}
