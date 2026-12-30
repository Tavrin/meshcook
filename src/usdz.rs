//! Writing `.usdz`: one layer of USD text and its textures in a ZIP file
//! without compression, as AR Quick Look and Blender read it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::{Display, Write as _};

use glam::{DMat4, DQuat, DVec3, Quat};
use gltf_kit::{
    sniff_image, Accessor, Asset, Attributes, Document, Element, Image, Index, Material, Mesh,
    Node, Primitive, TextureInfo, Topology,
};
use serde_json::Value;

use crate::error::{fail, Result};
use crate::scene::{influences, instances, is_collision_shape, roots, Scene};
use crate::texture;

/// Time codes for each second.
const RATE: f64 = 60.0;

/// Curved keyframes are written as straight steps this far apart, in seconds.
const STEP: f64 = 1.0 / 30.0;

/// Keyframes far apart get at most this many steps, which is as smooth.
const STEPS: f64 = 64.0;

/// The most poses of joints, nodes and shapes the animation may have.
const MOST_POSES: usize = 1 << 24;

/// The most numbers a file may hold, which are about ten letters each.
const MOST_NUMBERS: usize = 1 << 27;

/// Deeper trees are refused, as few programs could read them.
const DEEPEST: usize = 256;

/// The file for a model, and what USD cannot hold of it.
pub fn write(asset: &Asset) -> Result<(Vec<u8>, Vec<String>)> {
    let mut plain = asset.clone();
    plain.decompress()?;
    let mut writer = Writer::new(&plain)?;
    let layer = writer.layer()?;
    let mut files = vec![("model.usda".to_owned(), layer.into_bytes())];
    files.append(&mut writer.files);
    Ok((zip(&files)?, writer.notes))
}

/// USD text that knows how deep it is.
#[derive(Default)]
struct Text {
    out: String,
    depth: usize,
}

impl Text {
    fn line(&mut self, line: impl Display) {
        for _ in 0..self.depth {
            self.out.push_str("    ");
        }
        // Writing to a string cannot fail.
        let _ = writeln!(self.out, "{line}");
    }

    /// Starts a prim; `header` is what stands in its parentheses.
    fn open(&mut self, line: impl Display, header: &[String]) {
        if header.is_empty() {
            self.line(line);
        } else {
            self.line(format_args!("{line} ("));
            self.depth += 1;
            for entry in header {
                self.line(entry);
            }
            self.depth -= 1;
            self.line(")");
        }
        self.line("{");
        self.depth += 1;
    }

    fn close(&mut self) {
        self.depth -= 1;
        self.line("}");
    }
}

/// A number USD can read.
struct Number(f64);

impl Display for Number {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = if self.0.is_finite() { self.0 } else { 0.0 };
        // Negative zero only takes space.
        let value = if value == 0.0 { 0.0 } else { value };
        if value.abs() >= 1e16 || (value != 0.0 && value.abs() < 1e-9) {
            write!(f, "{value:e}")
        } else if value as f32 as f64 == value {
            write!(f, "{}", value as f32)
        } else {
            write!(f, "{value}")
        }
    }
}

/// `(1, 2, 3)`.
fn tuple<T: Copy + Into<f64>>(values: &[T]) -> String {
    let mut out = String::from("(");
    for (index, value) in values.iter().enumerate() {
        let comma = if index > 0 { ", " } else { "" };
        let _ = write!(out, "{comma}{}", Number((*value).into()));
    }
    out + ")"
}

/// `[a, b, c]`.
fn list(values: impl IntoIterator<Item = impl Display>) -> String {
    let mut out = String::from("[");
    for (index, value) in values.into_iter().enumerate() {
        let comma = if index > 0 { ", " } else { "" };
        let _ = write!(out, "{comma}{value}");
    }
    out + "]"
}

fn tuples<const N: usize>(values: &[[f32; N]]) -> String {
    list(values.iter().map(|value| tuple(value)))
}

fn numbers(values: impl IntoIterator<Item = f32>) -> String {
    list(values.into_iter().map(|value| Number(value.into())))
}

/// A matrix; both formats list the axes one after the other.
fn matrix(matrix: &DMat4) -> String {
    let rows = matrix.to_cols_array_2d();
    let rows = rows.map(|row| tuple(&row));
    format!("({})", rows.join(", "))
}

/// A quaternion; USD puts the real part first.
fn turn([x, y, z, w]: [f32; 4]) -> String {
    tuple(&[w, x, y, z])
}

/// Sorts moments and leaves out the ones that come twice.
fn rising(moments: &mut Vec<f64>) {
    moments.sort_by(f64::total_cmp);
    moments.dedup();
}

/// The primvar that holds a set of texture coordinates.
fn coordinate(set: u32) -> String {
    match set {
        0 => "st".into(),
        _ => format!("st{set}"),
    }
}

/// The line that gives a prim its material.
fn binding(material: &str) -> String {
    format!("rel material:binding = </Root/Materials/{material}>")
}

/// Text in quotes.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for letter in text.chars() {
        match letter {
            '"' | '\\' => out.extend(['\\', letter]),
            '\n' => out.push_str("\\n"),
            letter if letter.is_control() => out.push(' '),
            letter => out.push(letter),
        }
    }
    out + "\""
}

/// Names in use, each with the last number that stands behind it, so that
/// many of the same name do not start to count again every time.
#[derive(Default)]
struct Names(HashMap<String, usize>);

impl Names {
    /// Names that are in use from the start.
    fn with<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self(names.into_iter().map(|name| (name.to_owned(), 1)).collect())
    }
}

/// A name for a prim that is not in `taken` yet.
fn identifier(name: Option<&str>, usual: &str, taken: &mut Names) -> String {
    let name = name.filter(|name| !name.is_empty()).unwrap_or(usual);
    let letter = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
    let mut base: String = name.chars().take(100).map(letter).collect();
    if base.starts_with(|c: char| c.is_ascii_digit()) {
        base.insert(0, '_');
    }
    let mut own = base.clone();
    while taken.0.contains_key(&own) {
        let number = taken.0.entry(base.clone()).or_insert(1);
        *number += 1;
        own = format!("{base}_{number}");
    }
    taken.0.insert(own.clone(), 1);
    own
}

/// The entry that keeps a name an identifier cannot hold.
fn shown(name: Option<&str>, own: &str) -> Vec<String> {
    let name = name.filter(|name| !name.is_empty() && *name != own);
    let entry = name.map(|name| format!("displayName = {}", quoted(name)));
    entry.into_iter().collect()
}

/// The keyframes of one property of a node.
struct Track {
    times: Vec<f64>,
    values: Vec<f32>,
    /// Numbers for each key.
    width: usize,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Step,
    Linear,
    Cubic,
}

impl Track {
    /// The key before `time`, and how far the next one is reached.
    fn at(&self, time: f64) -> (usize, usize, f64) {
        let next = self.times.partition_point(|key| *key <= time);
        let last = self.times.len() - 1;
        if next == 0 {
            return (0, 0, 0.0);
        }
        if next > last {
            return (last, last, 0.0);
        }
        let (a, b) = (self.times[next - 1], self.times[next]);
        (next - 1, next, (time - a) / (b - a))
    }

    fn key(&self, key: usize) -> &[f32] {
        // Curves have a tangent on each side of the value.
        let at = match self.kind {
            Kind::Cubic => key * 3 + 1,
            _ => key,
        } * self.width;
        self.values.get(at..at + self.width).unwrap_or_default()
    }

    fn sample(&self, time: f64, turns: bool) -> Vec<f32> {
        let (a, b, share) = self.at(time);
        let (from, to) = (self.key(a), self.key(b));
        if share == 0.0 || self.kind == Kind::Step {
            return from.to_vec();
        }
        let share = share as f32;
        if self.kind == Kind::Cubic {
            let span = (self.times[b] - self.times[a]) as f32;
            let own = |key: usize, part: usize| {
                let at = (key * 3 + part) * self.width;
                self.values.get(at..at + self.width).unwrap_or_default()
            };
            let (out, into) = (own(a, 2), own(b, 0));
            let (s, s2, s3) = (share, share * share, share * share * share);
            let mut value: Vec<f32> = (0..from.len().min(to.len()))
                .map(|at| {
                    (2.0 * s3 - 3.0 * s2 + 1.0) * from[at]
                        + span * (s3 - 2.0 * s2 + s) * out[at]
                        + (3.0 * s2 - 2.0 * s3) * to[at]
                        + span * (s3 - s2) * into[at]
                })
                .collect();
            if turns {
                let length = value.iter().map(|v| v * v).sum::<f32>().sqrt();
                value.iter_mut().for_each(|v| *v /= length.max(1e-12));
            }
            return value;
        }
        match (turns, <[f32; 4]>::try_from(from), <[f32; 4]>::try_from(to)) {
            (true, Ok(from), Ok(to)) => {
                let from = Quat::from_array(from).normalize();
                let to = Quat::from_array(to).normalize();
                from.slerp(to, share).to_array().to_vec()
            }
            _ => {
                let pairs = from.iter().zip(to);
                pairs.map(|(a, b)| a + (b - a) * share).collect()
            }
        }
    }

    /// The steps from one key to the next.
    fn steps(&self, time: f64, next: f64) -> f64 {
        ((next - time) / STEP).ceil().clamp(1.0, STEPS)
    }

    /// How many [`Track::moments`] there are.
    fn count(&self) -> usize {
        match self.kind {
            Kind::Linear => self.times.len(),
            Kind::Step => self.times.len() * 2,
            Kind::Cubic => {
                let pairs = self.times.windows(2);
                let between = pairs.map(|pair| self.steps(pair[0], pair[1]) as usize);
                between.sum::<usize>() + 1
            }
        }
    }

    /// The moments that straight lines between them need.
    fn moments(&self, all: &mut Vec<f64>) {
        for (index, time) in self.times.iter().enumerate() {
            let next = self.times.get(index + 1);
            all.push(*time);
            let Some(next) = next else { break };
            match self.kind {
                Kind::Linear => {}
                // The value holds until just before the next key.
                Kind::Step => all.push(next - ((next - time) / 2.0).min(1e-4)),
                Kind::Cubic => {
                    let steps = self.steps(*time, *next);
                    let step = (next - time) / steps;
                    all.extend((1..steps as usize).map(|at| time + step * at as f64));
                }
            }
        }
    }
}

/// Where a node is: place, turn and size.
#[derive(Clone, Copy)]
struct Pose {
    place: [f32; 3],
    turn: [f32; 4],
    size: [f32; 3],
}

impl Pose {
    fn of(matrix: &DMat4) -> Self {
        let (size, turn, place) = matrix.to_scale_rotation_translation();
        let turn = if turn.is_finite() {
            turn.normalize()
        } else {
            DQuat::IDENTITY
        };
        Self {
            place: place.as_vec3().to_array(),
            turn: turn.as_quat().to_array(),
            size: size.as_vec3().to_array(),
        }
    }

    fn matrix(&self) -> DMat4 {
        DMat4::from_scale_rotation_translation(
            DVec3::from(self.size.map(f64::from)),
            DQuat::from_array(self.turn.map(f64::from)).normalize(),
            DVec3::from(self.place.map(f64::from)),
        )
    }
}

/// Primitives that become one mesh.
type Group<'a> = Vec<&'a Primitive>;

/// How a mesh hangs on a skeleton.
struct Bones {
    skeleton: String,
    /// The names of its shapes in the animation.
    shapes: Vec<String>,
    /// Whether its points have joints of their own.
    skinned: bool,
    /// Where each joint of the skin stands in the skeleton.
    places: Vec<u32>,
}

struct Writer<'a> {
    asset: &'a Asset,
    doc: &'a Document,
    scene: Scene,
    parents: Vec<Option<usize>>,
    text: Text,
    /// Tracks of the first animation by node and property.
    tracks: HashMap<(usize, &'a str), Track>,
    /// Nodes that only matter to a skeleton.
    hidden: Vec<bool>,
    names: Vec<String>,
    /// Meshes several nodes show, by the name of their prim.
    shared: BTreeMap<usize, String>,
    /// Materials in use, with whether vertices colour them and whether
    /// vertices fade them: their names.
    materials: BTreeMap<(usize, bool, bool), String>,
    material_names: Names,
    /// Pictures by index: their path in the package, and whether they are
    /// clear somewhere. `None` when unreadable.
    pictures: HashMap<usize, Option<(String, bool)>>,
    files: Vec<(String, Vec<u8>)>,
    file_names: Names,
    notes: Vec<String>,
    /// How many poses were written.
    poses: usize,
}

impl<'a> Writer<'a> {
    fn new(asset: &'a Asset) -> Result<Self> {
        let doc = &asset.document;
        // This finds loops and nodes that do not exist.
        let scene = Scene::new(asset)?;
        let mut parents = vec![None; doc.nodes.len()];
        for (index, node) in doc.nodes.iter().enumerate() {
            for child in &node.children {
                if let Some(slot) = parents.get_mut(child.get()) {
                    *slot = Some(index);
                }
            }
        }
        Ok(Self {
            asset,
            doc,
            scene,
            parents,
            text: Text::default(),
            tracks: HashMap::new(),
            hidden: vec![false; doc.nodes.len()],
            names: vec![String::new(); doc.nodes.len()],
            shared: BTreeMap::new(),
            materials: BTreeMap::new(),
            material_names: Names::default(),
            pictures: HashMap::new(),
            files: Vec::new(),
            file_names: Names::default(),
            notes: Vec::new(),
            poses: 0,
        })
    }

    /// Counts poses before they are written.
    fn pay(&mut self, poses: usize) -> Result<()> {
        self.poses = self.poses.saturating_add(poses);
        match self.poses > MOST_POSES {
            true => Err(fail!("the animation has too many poses for a USD file")),
            false => Ok(()),
        }
    }

    /// The moments of some properties of nodes, each once.
    fn moments(&self, tracks: impl IntoIterator<Item = (usize, &'static str)>) -> Result<Vec<f64>> {
        let mut all = Vec::new();
        for (node, path) in tracks {
            let Some(track) = self.tracks.get(&(node, path)) else {
                continue;
            };
            if all.len() + track.count() > MOST_POSES {
                rising(&mut all);
                if all.len() + track.count() > MOST_POSES {
                    return Err(fail!("the animation has too many poses for a USD file"));
                }
            }
            track.moments(&mut all);
        }
        rising(&mut all);
        Ok(all)
    }

    /// How many numbers an accessor holds.
    fn numbers(&self, accessor: Index<Accessor>) -> usize {
        let accessor = self.doc.accessors.get(accessor.get());
        accessor.map_or(0, |own| {
            let width = own.element().map_or(1, Element::components);
            (own.count as usize).saturating_mul(width)
        })
    }

    /// How many numbers a mesh takes in the file.
    fn size(&self, mesh: Index<Mesh>) -> usize {
        let Some(mesh) = self.doc.meshes.get(mesh.get()) else {
            return 0;
        };
        let mut total = 0usize;
        for primitive in &mesh.primitives {
            let targets = primitive.targets.iter();
            let lists = std::iter::once(&primitive.attributes).chain(targets);
            let lists = lists.flat_map(|own| own.values().copied());
            for accessor in lists.chain(primitive.indices) {
                total = total.saturating_add(self.numbers(accessor));
            }
        }
        total
    }

    fn note(&mut self, note: impl Into<String>) {
        let note = note.into();
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    fn layer(&mut self) -> Result<String> {
        let doc = self.doc;
        self.lost();
        self.read_tracks()?;
        let roots: Vec<usize> = match doc.scenes.get(doc.scene.map_or(0, Index::get)) {
            Some(scene) => scene.nodes.iter().map(|node| node.get()).collect(),
            None => roots(doc),
        };
        self.hide(&roots);

        let mut uses: BTreeMap<usize, usize> = BTreeMap::new();
        // Points several parts share are written for each of them, and a
        // mesh that bends for each of its nodes.
        let mut sizes: HashMap<usize, usize> = HashMap::new();
        let mut numbers = 0usize;
        for (index, node) in doc.nodes.iter().enumerate() {
            let Some(mesh) = node.mesh.filter(|_| self.scene.worlds[index].is_some()) else {
                continue;
            };
            let size = *sizes.entry(mesh.get()).or_insert_with(|| self.size(mesh));
            if self.is_still(node) {
                let copies = instances(self.asset, node)?.map_or(1, |copies| copies.len());
                let known = uses.entry(mesh.get()).or_default();
                let size = if *known == 0 { size } else { 0 };
                *known += copies;
                numbers = numbers.saturating_add(size.saturating_add(copies.saturating_mul(32)));
            } else {
                numbers = numbers.saturating_add(size);
            }
            if numbers > MOST_NUMBERS {
                return Err(fail!("the model has too many points for a USD file"));
            }
        }
        let mut names = Names::with(["Materials", "Root"]);
        for (mesh, _) in uses.into_iter().filter(|(_, uses)| *uses > 1) {
            let name = doc.meshes.get(mesh).and_then(|mesh| mesh.name.as_deref());
            let name = identifier(name, "Mesh", &mut names);
            self.shared.insert(mesh, name);
        }

        self.text.depth = 1;
        let mut taken = Names::with(["Materials"]);
        for root in &roots {
            self.name(*root, &mut taken);
        }
        for root in &roots {
            self.node(*root, 1)?;
        }
        self.skeletons(&mut taken)?;
        self.write_materials()?;
        let content = std::mem::take(&mut self.text);

        // The parts several nodes show stand beside the model.
        for (mesh, name) in self.shared.clone() {
            self.text
                .open(format_args!("class Xform {}", quoted(&name)), &[]);
            self.mesh(mesh, None, &mut Names::default())?;
            self.text.close();
        }
        // They may have brought further materials.
        let shared = std::mem::take(&mut self.text);

        let mut out = Text::default();
        out.line("#usda 1.0");
        out.line("(");
        out.depth = 1;
        out.line("defaultPrim = \"Root\"");
        let ends = self.tracks.values().filter_map(|track| track.times.last());
        let end = ends.copied().fold(0.0, f64::max);
        if !self.tracks.is_empty() {
            out.line(format_args!("endTimeCode = {}", Number(end * RATE)));
        }
        out.line("metersPerUnit = 1");
        if !self.tracks.is_empty() {
            out.line("startTimeCode = 0");
        }
        out.line(format_args!("timeCodesPerSecond = {RATE}"));
        out.line("upAxis = \"Y\"");
        out.depth = 0;
        out.line(")");
        out.line("");
        out.open("def Xform \"Root\"", &["kind = \"component\"".into()]);
        out.out.push_str(&content.out);
        out.close();
        out.out.push_str(&shared.out);
        Ok(out.out)
    }

    /// Says what has no place in the file.
    fn lost(&mut self) {
        let doc = self.doc;
        if doc.animations.len() > 1 {
            self.note(format!(
                "a USD file has one animation: {:?} was written, {} others were left out",
                doc.animations[0].name.as_deref().unwrap_or("the first"),
                doc.animations.len() - 1
            ));
        }
        if doc.nodes.iter().any(|node| node.camera.is_some()) {
            self.note("cameras were left out");
        }
        let scenes = doc.scenes.len();
        if scenes > 1 {
            self.note(format!("{} further scenes were left out", scenes - 1));
        }
        for name in &doc.extensions_used {
            let what = match name.as_str() {
                "KHR_lights_punctual" => "lights were left out",
                "KHR_materials_variants" => "variants of materials: only the first look was kept",
                "MSFT_lod" => "further levels of detail were left out",
                "KHR_animation_pointer" => "animations of materials were left out",
                "KHR_physics_rigid_bodies" => "physics were left out",
                _ => continue,
            };
            self.note(what);
        }
        let primitives = || doc.meshes.iter().flat_map(|mesh| &mesh.primitives);
        if primitives().any(|p| p.attributes.get("TANGENT").is_some()) {
            self.note("tangents were left out; programs work them out from the normals");
        }
    }

    fn read_tracks(&mut self) -> Result<()> {
        let Some(animation) = self.doc.animations.first() else {
            return Ok(());
        };
        // Many channels may share one long list.
        let samplers = animation.channels.iter();
        let samplers =
            samplers.filter_map(|channel| animation.samplers.get(channel.sampler as usize));
        let numbers = samplers
            .flat_map(|own| [own.input, own.output])
            .map(|list| self.numbers(list))
            .fold(0, usize::saturating_add);
        if numbers > MOST_NUMBERS {
            return Err(fail!("the animation has too many poses for a USD file"));
        }
        for channel in &animation.channels {
            let (Some(node), Some(sampler)) = (
                channel.target.node,
                animation.samplers.get(channel.sampler as usize),
            ) else {
                continue;
            };
            let target = self.doc.nodes.get(node.get());
            let width = match channel.target.path.as_str() {
                "translation" | "scale" => 3,
                "rotation" => 4,
                "weights" => target
                    .and_then(|node| self.doc.meshes.get(node.mesh?.get()))
                    .and_then(|mesh| mesh.primitives.first())
                    .map_or(0, |primitive| primitive.targets.len()),
                _ => continue,
            };
            let inside = self
                .scene
                .worlds
                .get(node.get())
                .is_some_and(Option::is_some);
            if width == 0 || !inside {
                continue;
            }
            let times = self.asset.read_floats(sampler.input)?;
            let values = self.asset.read_floats(sampler.output)?;
            let kind = match sampler.interpolation.as_deref() {
                Some("STEP") => Kind::Step,
                Some("CUBICSPLINE") => Kind::Cubic,
                _ => Kind::Linear,
            };
            let parts = if kind == Kind::Cubic { 3 } else { 1 };
            let rising = times.is_sorted_by(|a, b| a < b) && times.iter().all(|t| t.is_finite());
            if times.is_empty() || !rising || values.len() < times.len() * width * parts {
                self.note("an animation has broken keyframes, which were left out");
                continue;
            }
            let track = Track {
                times: times.into_iter().map(f64::from).collect(),
                values,
                width,
                kind,
            };
            self.tracks
                .insert((node.get(), channel.target.path.as_str()), track);
        }
        Ok(())
    }

    /// Whether the mesh of a node neither bends nor changes its shape.
    fn is_still(&self, node: &Node) -> bool {
        let mesh = node.mesh.and_then(|mesh| self.doc.meshes.get(mesh.get()));
        node.skin.is_none()
            && mesh.is_none_or(|mesh| mesh.primitives.iter().all(|p| p.targets.is_empty()))
    }

    /// Joints are part of a skeleton. They only stay in the tree of nodes
    /// when something still hangs on them.
    fn hide(&mut self, roots: &[usize]) {
        let doc = self.doc;
        let mut joint = vec![false; doc.nodes.len()];
        for node in &doc.nodes {
            let skin = node.skin.and_then(|skin| doc.skins.get(skin.get()));
            for index in skin.iter().flat_map(|skin| &skin.joints) {
                if let Some(slot) = joint.get_mut(index.get()) {
                    *slot = true;
                }
            }
        }
        // Parents come before their children.
        let mut order: Vec<usize> = roots.to_vec();
        let mut at = 0;
        while let Some(index) = order.get(at).copied() {
            at += 1;
            for child in &doc.nodes[index].children {
                joint[child.get()] |= joint[index];
                order.push(child.get());
            }
        }
        let mut bones = joint.clone();
        let mut drawn = vec![false; doc.nodes.len()];
        for index in order.into_iter().rev() {
            let node = &doc.nodes[index];
            drawn[index] |= node.mesh.is_some() && self.is_still(node);
            self.hidden[index] = bones[index] && !drawn[index];
            if let Some(parent) = self.parents[index] {
                drawn[parent] |= drawn[index];
                bones[parent] |= bones[index];
            }
        }
    }

    fn name(&mut self, index: usize, taken: &mut Names) {
        if !self.hidden[index] {
            let name = self.doc.nodes[index].name.as_deref();
            self.names[index] = identifier(name, "Node", taken);
        }
    }

    fn node(&mut self, index: usize, depth: usize) -> Result<()> {
        let node = &self.doc.nodes[index];
        let label = node.name.as_deref();
        if self.hidden[index]
            || (node.mesh.is_some() && !self.is_still(node) && {
                // The skeletons bring these; only their children stay.
                node.children.iter().all(|child| self.hidden[child.get()])
            })
        {
            return Ok(());
        }
        if label.is_some_and(is_collision_shape) && !self.scene.draws.is_empty() {
            let drawn = self.scene.draws.iter().any(|draw| draw.node == index);
            if !drawn {
                self.note("collision shapes were left out, as they would be seen");
                return Ok(());
            }
        }
        if depth > DEEPEST {
            return Err(fail!("the nodes are nested more than {DEEPEST} deep"));
        }
        let own = self.names[index].clone();
        let copies = instances(self.asset, node)?;
        let still = node.mesh.filter(|_| self.is_still(node)).map(Index::get);
        let shared = still.and_then(|mesh| self.shared.get(&mesh).cloned());

        let line = format!("def Xform {}", quoted(&own));
        self.text.open(line, &shown(label, &own));
        self.place(index)?;
        let mut taken = Names::default();
        if let Some(mesh) = still {
            match (&copies, shared) {
                (Some(copies), Some(shared)) => {
                    for copy in copies {
                        let name = identifier(Some(&shared), "Mesh", &mut taken);
                        self.copy(&name, &shared, Some(copy));
                    }
                }
                (Some(copies), None) => {
                    for copy in copies {
                        let name = identifier(None, "Copy", &mut taken);
                        self.text
                            .open(format_args!("def Xform {}", quoted(&name)), &[]);
                        self.transform(copy);
                        self.mesh(mesh, None, &mut Names::default())?;
                        self.text.close();
                    }
                }
                (None, Some(shared)) => {
                    let name = identifier(Some(&shared), "Mesh", &mut taken);
                    self.copy(&name, &shared, None);
                }
                (None, None) => self.mesh(mesh, None, &mut taken)?,
            }
        }
        for child in &node.children {
            self.name(child.get(), &mut taken);
        }
        for child in &node.children {
            self.node(child.get(), depth + 1)?;
        }
        self.text.close();
        Ok(())
    }

    /// Shows a shared mesh once more.
    fn copy(&mut self, name: &str, shared: &str, place: Option<&DMat4>) {
        let header = [
            "instanceable = true".to_owned(),
            format!("prepend references = </{shared}>"),
        ];
        self.text
            .open(format_args!("def Xform {}", quoted(name)), &header);
        if let Some(place) = place {
            self.transform(place);
        }
        self.text.close();
    }

    fn transform(&mut self, place: &DMat4) {
        let value = matrix(place);
        self.text
            .line(format_args!("matrix4d xformOp:transform = {value}"));
        self.text
            .line("uniform token[] xformOpOrder = [\"xformOp:transform\"]");
    }

    /// Writes where a node is, and how it moves.
    fn place(&mut self, index: usize) -> Result<()> {
        for path in ["translation", "rotation", "scale"] {
            let count = self.tracks.get(&(index, path)).map_or(0, Track::count);
            self.pay(count)?;
        }
        let node = &self.doc.nodes[index];
        let paths = ["translation", "rotation", "scale"];
        let moves = paths.map(|path| self.tracks.contains_key(&(index, path)));
        if moves == [false; 3] {
            let matrix = DMat4::from_cols_array(&node.local_matrix());
            if node.matrix.is_some() && matrix != DMat4::IDENTITY {
                self.transform(&matrix);
                return Ok(());
            }
        }
        let given = [
            node.translation.is_some(),
            node.rotation.is_some(),
            node.scale.is_some(),
        ];
        let rest = self.rest(index);
        let mut order = Vec::new();
        for (at, path) in paths.into_iter().enumerate() {
            if !moves[at] && !given[at] {
                continue;
            }
            let (op, kind) = match path {
                "translation" => ("xformOp:translate", "double3"),
                "rotation" => ("xformOp:orient", "quatf"),
                _ => ("xformOp:scale", "float3"),
            };
            order.push(quoted(op));
            let value = match path {
                // The tree keeps its numbers in full.
                "translation" => tuple(&node.translation.unwrap_or([0.0; 3])),
                "rotation" => turn(rest.turn),
                _ => tuple(&node.scale.unwrap_or([1.0; 3])),
            };
            self.text.line(format_args!("{kind} {op} = {value}"));
            if let Some(track) = self.tracks.get(&(index, path)) {
                let mut moments = Vec::new();
                track.moments(&mut moments);
                self.text.line(format_args!("{kind} {op}.timeSamples = {{"));
                for time in moments {
                    let value = track.sample(time, path == "rotation");
                    let value = match <[f32; 4]>::try_from(&*value) {
                        Ok(value) => turn(value),
                        Err(_) => tuple(&value),
                    };
                    let time = Number(time * RATE);
                    self.text.line(format_args!("    {time}: {value},"));
                }
                self.text.line("}");
            }
        }
        if !order.is_empty() {
            let order = list(order);
            self.text
                .line(format_args!("uniform token[] xformOpOrder = {order}"));
        }
        Ok(())
    }

    fn rest(&self, index: usize) -> Pose {
        let node = &self.doc.nodes[index];
        if node.matrix.is_some() {
            return Pose::of(&DMat4::from_cols_array(&node.local_matrix()));
        }
        let turn = node.rotation.unwrap_or([0.0, 0.0, 0.0, 1.0]);
        Pose {
            place: node.translation.unwrap_or([0.0; 3]).map(|v| v as f32),
            turn: Quat::from_array(turn.map(|v| v as f32))
                .normalize()
                .to_array(),
            size: node.scale.unwrap_or([1.0; 3]).map(|v| v as f32),
        }
    }

    /// Where a node is at a time, relative to its parent.
    fn pose(&self, index: usize, time: Option<f64>) -> Pose {
        let mut pose = self.rest(index);
        let Some(time) = time else { return pose };
        let sample = |path: &'static str| {
            let track = self.tracks.get(&(index, path))?;
            Some(track.sample(time, path == "rotation"))
        };
        let three = |value: Option<Vec<f32>>| <[f32; 3]>::try_from(&*value?).ok();
        pose.place = three(sample("translation")).unwrap_or(pose.place);
        pose.size = three(sample("scale")).unwrap_or(pose.size);
        if let Some(value) = sample("rotation").and_then(|v| <[f32; 4]>::try_from(&*v).ok()) {
            pose.turn = Quat::from_array(value).normalize().to_array();
        }
        pose
    }

    /// Meshes that bend or change their shape, each group with one skeleton.
    fn skeletons(&mut self, taken: &mut Names) -> Result<()> {
        let mut groups: BTreeMap<(Option<usize>, usize), Vec<usize>> = BTreeMap::new();
        for (index, node) in self.doc.nodes.iter().enumerate() {
            if self.scene.worlds[index].is_none() || node.mesh.is_none() || self.is_still(node) {
                continue;
            }
            let skin = node.skin.map(Index::get);
            // Without a skin every node has a place of its own.
            let key = (skin, if skin.is_some() { 0 } else { index });
            groups.entry(key).or_default().push(index);
        }
        for ((skin, _), nodes) in groups {
            self.skeleton(skin, &nodes, taken)?;
        }
        Ok(())
    }

    fn skeleton(&mut self, skin: Option<usize>, nodes: &[usize], taken: &mut Names) -> Result<()> {
        let doc = self.doc;
        // The joints, or for a shape without any the node itself.
        let (joints, binds) = match skin {
            Some(skin) => {
                let Some(skin) = doc.skins.get(skin) else {
                    return Err(fail!("a node uses a skin that does not exist"));
                };
                let binds = match skin.inverse_bind_matrices {
                    Some(accessor) => self.asset.read_vectors::<16>(accessor)?,
                    None => Vec::new(),
                };
                let joints: Vec<usize> = skin.joints.iter().map(|joint| joint.get()).collect();
                (joints, binds)
            }
            None => (nodes.to_vec(), Vec::new()),
        };
        let slots: HashMap<usize, usize> = joints
            .iter()
            .enumerate()
            .map(|(slot, joint)| (*joint, slot))
            .collect();
        if joints.iter().any(|joint| *joint >= doc.nodes.len()) || slots.len() != joints.len() {
            return Err(fail!("a skin has a joint twice or one that does not exist"));
        }
        // From each joint the nodes up to the next joint above, that first.
        let mut chains: Vec<Vec<usize>> = Vec::with_capacity(joints.len());
        let mut above: Vec<Option<usize>> = Vec::with_capacity(joints.len());
        for joint in &joints {
            let mut chain = vec![*joint];
            let mut next = self.parents[*joint];
            // Nodes outside the scene could still form a loop.
            while let Some(node) = next.filter(|_| chain.len() <= doc.nodes.len()) {
                if slots.contains_key(&node) {
                    break;
                }
                chain.push(node);
                next = self.parents[node];
            }
            above.push(next.and_then(|node| slots.get(&node).copied()));
            chain.reverse();
            chains.push(chain);
        }
        // USD wants a joint after the one above it.
        let mut order: Vec<usize> = Vec::with_capacity(joints.len());
        let mut places: Vec<Option<usize>> = vec![None; joints.len()];
        for slot in 0..joints.len() {
            let mut line = Vec::new();
            let mut next = Some(slot);
            while let Some(slot) = next.filter(|slot| places[*slot].is_none()) {
                line.push(slot);
                if line.len() > joints.len() {
                    return Err(fail!(
                        "the joints of a skin stand below each other in a ring"
                    ));
                }
                next = above[slot];
            }
            for slot in line.into_iter().rev() {
                places[slot] = Some(order.len());
                order.push(slot);
            }
        }
        let above: Vec<Option<usize>> = order
            .iter()
            .map(|slot| above[*slot].and_then(|parent| places[parent]))
            .collect();
        let joints: Vec<usize> = order.iter().map(|slot| joints[*slot]).collect();
        let chains: Vec<Vec<usize>> = order
            .iter()
            .map(|slot| std::mem::take(&mut chains[*slot]))
            .collect();

        // Joints are named by their path.
        let mut own_names: Vec<String> = Vec::with_capacity(joints.len());
        let mut siblings: HashMap<Option<usize>, Names> = HashMap::new();
        for (joint, parent) in joints.iter().zip(&above) {
            let name = doc.nodes[*joint].name.as_deref();
            own_names.push(identifier(
                name,
                "Joint",
                siblings.entry(*parent).or_default(),
            ));
        }
        let mut paths = Vec::with_capacity(joints.len());
        for slot in 0..joints.len() {
            let mut path = own_names[slot].clone();
            let (mut next, mut depth) = (above[slot], 0);
            while let Some(parent) = next {
                path = format!("{}/{path}", own_names[parent]);
                next = above[parent];
                depth += 1;
                if depth > DEEPEST {
                    return Err(fail!("the joints are nested more than {DEEPEST} deep"));
                }
            }
            paths.push(quoted(&path));
        }

        let local = |writer: &Self, chain: &[usize], time: Option<f64>| match chain {
            [joint] => writer.pose(*joint, time),
            _ => {
                let poses = chain.iter().map(|node| match time {
                    Some(_) => writer.pose(*node, time).matrix(),
                    None => DMat4::from_cols_array(&doc.nodes[*node].local_matrix()),
                });
                Pose::of(&poses.fold(DMat4::IDENTITY, |all, own| all * own))
            }
        };
        let rests: Vec<DMat4> = chains
            .iter()
            .map(|chain| {
                let own = |node: &usize| DMat4::from_cols_array(&doc.nodes[*node].local_matrix());
                chain.iter().map(own).fold(DMat4::IDENTITY, |a, b| a * b)
            })
            .collect();
        let mut broken = false;
        let bind: Vec<DMat4> = order
            .iter()
            .map(|slot| {
                let bind = binds
                    .get(*slot)
                    .map(|bind| DMat4::from_cols_array(&bind.map(f64::from)).inverse());
                let bind = bind.unwrap_or(DMat4::IDENTITY);
                broken |= !bind.is_finite();
                if bind.is_finite() {
                    bind
                } else {
                    DMat4::IDENTITY
                }
            })
            .collect();
        if broken {
            self.note("joints without a size at rest were left as they are");
        }

        let mut names = Names::default();
        let root = skin.map(|skin| doc.skins[skin].name.as_deref().unwrap_or("Skin"));
        let root = root.or(doc.nodes[nodes[0]].name.as_deref());
        let own = identifier(root, "Shape", taken);
        self.text
            .open(format_args!("def SkelRoot {}", quoted(&own)), &[]);
        let skeleton = identifier(None, "Skeleton", &mut names);
        let motion = identifier(None, "Motion", &mut names);
        let place = format!("/Root/{own}");

        // Shapes of all meshes move in one animation.
        let mut shape_names = Names::default();
        let mut shapes: Vec<(usize, Vec<String>)> = Vec::new();
        for node in nodes {
            let mesh = doc.nodes[*node].mesh;
            let Some(mesh) = mesh.and_then(|mesh| doc.meshes.get(mesh.get())) else {
                continue;
            };
            let count = mesh.primitives.iter().map(|p| p.targets.len()).max();
            let given = mesh.extras.as_ref().and_then(|e| e.get("targetNames"));
            let own = (0..count.unwrap_or(0)).map(|at| {
                let name = given.and_then(|names| names.get(at)?.as_str());
                identifier(name, "Shape", &mut shape_names)
            });
            shapes.push((*node, own.collect()));
        }

        let header = ["prepend apiSchemas = [\"SkelBindingAPI\"]".to_owned()];
        self.text
            .open(format_args!("def Skeleton {}", quoted(&skeleton)), &header);
        let lines = [
            format!("uniform token[] joints = {}", list(&paths)),
            format!(
                "uniform matrix4d[] bindTransforms = {}",
                list(bind.iter().map(matrix))
            ),
            format!(
                "uniform matrix4d[] restTransforms = {}",
                list(rests.iter().map(matrix))
            ),
            format!("rel skel:animationSource = <{place}/{motion}>"),
        ];
        lines.iter().for_each(|line| self.text.line(line));
        self.text.close();

        self.text
            .open(format_args!("def SkelAnimation {}", quoted(&motion)), &[]);
        self.text
            .line(format_args!("uniform token[] joints = {}", list(&paths)));
        let moving = chains.iter().flatten().collect::<BTreeSet<_>>();
        let moments = self.moments(moving.into_iter().flat_map(|node| {
            let paths = ["translation", "rotation", "scale"];
            paths.map(|path| (*node, path))
        }))?;
        self.pay(moments.len().saturating_mul(chains.len()))?;
        let mut times: Vec<Option<f64>> = vec![None];
        times.extend(moments.into_iter().map(Some));
        let mut lines: [Vec<String>; 3] = Default::default();
        for time in &times {
            let poses = chains.iter().map(|chain| local(self, chain, *time));
            let poses: Vec<Pose> = poses.collect();
            let head = |kind: &str| match time {
                None => format!("{kind} = "),
                Some(time) => format!("    {}: ", Number(time * RATE)),
            };
            let end = if time.is_some() { "," } else { "" };
            lines[0].push(format!(
                "{}{}{end}",
                head("float3[] translations"),
                list(poses.iter().map(|pose| tuple(&pose.place)))
            ));
            lines[1].push(format!(
                "{}{}{end}",
                head("quatf[] rotations"),
                list(poses.iter().map(|pose| turn(pose.turn)))
            ));
            lines[2].push(format!(
                "{}{}{end}",
                head("half3[] scales"),
                list(poses.iter().map(|pose| tuple(&pose.size)))
            ));
        }
        for (name, lines) in [
            "float3[] translations",
            "quatf[] rotations",
            "half3[] scales",
        ]
        .into_iter()
        .zip(lines)
        {
            self.samples(name, lines);
        }
        if shapes.iter().any(|(_, names)| !names.is_empty()) {
            self.shape_weights(&shapes)?;
        }
        self.text.close();

        for (node, shapes) in shapes {
            let mesh = doc.nodes[node].mesh.map_or(0, Index::get);
            let bones = Bones {
                skeleton: format!("{place}/{skeleton}"),
                shapes,
                skinned: skin.is_some(),
                places: places.iter().map(|at| at.unwrap_or(0) as u32).collect(),
            };
            let mut inner = Names::default();
            let name = doc.nodes[node].name.as_deref();
            let own = identifier(name, "Mesh", &mut names);
            self.text.open(
                format_args!("def Xform {}", quoted(&own)),
                &shown(name, &own),
            );
            self.mesh(mesh, Some((&bones, &format!("{place}/{own}"))), &mut inner)?;
            self.text.close();
        }
        self.text.close();
        Ok(())
    }

    /// Writes the value of an attribute, and the ones over time.
    fn samples(&mut self, name: &str, mut lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        let first = lines.remove(0);
        self.text.line(first);
        if !lines.is_empty() {
            self.text.line(format_args!("{name}.timeSamples = {{"));
            lines.iter().for_each(|line| self.text.line(line));
            self.text.line("}");
        }
    }

    fn shape_weights(&mut self, shapes: &[(usize, Vec<String>)]) -> Result<()> {
        let names = shapes
            .iter()
            .flat_map(|(_, names)| names)
            .map(|n| quoted(n));
        let names = list(names);
        self.text
            .line(format_args!("uniform token[] blendShapes = {names}"));
        let moments = self.moments(shapes.iter().map(|(node, _)| (*node, "weights")))?;
        let count: usize = shapes.iter().map(|(_, names)| names.len()).sum();
        self.pay(moments.len().saturating_mul(count))?;
        let mut lines = Vec::new();
        for time in std::iter::once(None).chain(moments.into_iter().map(Some)) {
            let mut all: Vec<f32> = Vec::new();
            for (node, names) in shapes {
                let node_of = &self.doc.nodes[*node];
                let mesh = node_of
                    .mesh
                    .and_then(|mesh| self.doc.meshes.get(mesh.get()));
                let usual = match (node_of.weights.is_empty(), mesh) {
                    (true, Some(mesh)) => &mesh.weights,
                    _ => &node_of.weights,
                };
                let track = self.tracks.get(&(*node, "weights"));
                let now = track
                    .zip(time)
                    .map(|(track, time)| track.sample(time, false));
                all.extend((0..names.len()).map(|at| match &now {
                    Some(now) => now.get(at).copied().unwrap_or(0.0),
                    None => usual.get(at).map_or(0.0, |v| *v as f32),
                }));
            }
            lines.push(match time {
                None => format!("float[] blendShapeWeights = {}", numbers(all)),
                Some(time) => format!("    {}: {},", Number(time * RATE), numbers(all)),
            });
        }
        self.samples("float[] blendShapeWeights", lines);
        Ok(())
    }

    /// Writes the prims of a mesh. Parts with the same kinds of data are one.
    fn mesh(
        &mut self,
        index: usize,
        bones: Option<(&Bones, &str)>,
        taken: &mut Names,
    ) -> Result<()> {
        let Some(mesh) = self.doc.meshes.get(index) else {
            return Err(fail!("mesh {index} does not exist"));
        };
        let mut groups: Vec<(String, Group<'a>)> = Vec::new();
        for primitive in &mesh.primitives {
            let shown = matches!(
                primitive.topology(),
                Some(Topology::Triangles | Topology::TriangleStrip | Topology::TriangleFan)
            );
            if !shown {
                self.note("lines and points were left out");
                continue;
            }
            let mut kinds: Vec<&str> = primitive.attributes.keys().map(AsRef::as_ref).collect();
            kinds.sort_unstable();
            let material = primitive
                .material
                .and_then(|m| self.doc.materials.get(m.get()));
            let both = material.is_some_and(|material| material.double_sided == Some(true));
            let key = format!("{kinds:?} {both} {}", primitive.targets.len());
            match groups.iter_mut().find(|(own, _)| *own == key) {
                Some((_, group)) => group.push(primitive),
                None => groups.push((key, vec![primitive])),
            }
        }
        for (_, group) in groups {
            self.group(mesh, &group, bones, taken)?;
        }
        Ok(())
    }

    fn group(
        &mut self,
        mesh: &Mesh,
        group: &Group<'a>,
        bones: Option<(&Bones, &str)>,
        taken: &mut Names,
    ) -> Result<()> {
        let asset = self.asset;
        let mut points: Vec<[f32; 3]> = Vec::new();
        let mut normals: Vec<[f32; 3]> = Vec::new();
        let mut coordinates: BTreeMap<u32, Vec<[f32; 2]>> = BTreeMap::new();
        let mut colors: Vec<[f32; 4]> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let mut parts: Vec<(Option<String>, std::ops::Range<usize>)> = Vec::new();
        let mut pulls: Vec<Vec<(u32, f32)>> = Vec::new();
        let mut both = false;
        for primitive in group {
            let Some(position) = primitive.attributes.get("POSITION") else {
                self.note("parts without points were left out");
                continue;
            };
            let Some(triangles) = asset.read_triangles(primitive)? else {
                continue;
            };
            let first = points.len();
            let own = asset.read_vectors::<3>(*position)?;
            let count = own.len();
            points.extend(own);
            if triangles.iter().any(|corner| *corner as usize >= count) {
                return Err(fail!("a triangle uses a vertex that does not exist"));
            }
            let fit = |what: &str, own: usize| match own == count {
                true => Ok(()),
                false => Err(fail!("a mesh has {own} {what} for {count} vertices")),
            };
            if let Some(accessor) = primitive.attributes.get("NORMAL") {
                let own = asset.read_vectors::<3>(*accessor)?;
                fit("normals", own.len())?;
                normals.extend(own);
            }
            for set in 0..8 {
                let name = format!("TEXCOORD_{set}");
                if let Some(accessor) = primitive.attributes.get(&name) {
                    let own = asset.read_vectors::<2>(*accessor)?;
                    fit("texture coordinates", own.len())?;
                    let out = coordinates.entry(set).or_default();
                    out.extend(own.into_iter().map(|[u, v]| [u, 1.0 - v]));
                }
            }
            if let Some((bones, _)) = bones {
                if bones.skinned {
                    let sets = influences(asset, primitive)?;
                    pulls.extend((0..count).map(|vertex| {
                        let own = sets.iter().filter_map(|set| set.get(vertex)).flatten();
                        let mut own: Vec<(u32, f32)> =
                            own.copied().filter(|(_, weight)| *weight > 0.0).collect();
                        let all: f32 = own.iter().map(|(_, weight)| weight).sum();
                        for (joint, weight) in &mut own {
                            *joint = bones.places.get(*joint as usize).map_or(*joint, |at| *at);
                            *weight /= all;
                        }
                        own
                    }));
                } else {
                    // Its own node is the only joint.
                    pulls.resize(points.len(), vec![(0, 1.0)]);
                }
            }

            let material = primitive.material.map(Index::get);
            let known = material.and_then(|index| self.doc.materials.get(index));
            both = known.is_some_and(|material| material.double_sided == Some(true));
            let mut colored = [false; 2];
            if let Some(accessor) = primitive.attributes.get("COLOR_0") {
                let mut own = match asset.read_vectors::<4>(*accessor) {
                    Ok(own) => own,
                    Err(_) => {
                        let own = asset.read_vectors::<3>(*accessor)?;
                        own.into_iter().map(|[r, g, b]| [r, g, b, 1.0]).collect()
                    }
                };
                fit("colours", own.len())?;
                let pbr = known.and_then(|m| m.pbr_metallic_roughness.as_ref());
                let textured = pbr.is_some_and(|pbr| pbr.base_color_texture.is_some());
                let white = own.iter().flatten().all(|v| *v > 0.999);
                let fades = known
                    .is_some_and(|m| m.alpha_mode.as_deref().is_some_and(|mode| mode != "OPAQUE"));
                let fades = fades && own.iter().any(|color| color[3] < 0.999);
                if textured && !white {
                    self.note(
                        "colours at the vertices were left out where a texture has the colour: \
                         USD cannot multiply them",
                    );
                } else if !white {
                    // The colour of the material is part of these.
                    let factor = pbr.and_then(|pbr| pbr.base_color_factor);
                    let factor = factor.unwrap_or([1.0; 4]);
                    for color in &mut own {
                        for (value, factor) in color.iter_mut().zip(factor) {
                            *value *= factor as f32;
                        }
                    }
                    colored = [true, fades];
                }
                if colored[0] {
                    colors.resize(first, [1.0; 4]);
                    colors.append(&mut own);
                }
            }
            let start = indices.len() / 3;
            indices.extend(triangles.iter().map(|corner| corner + first as u32));
            let material = match material.filter(|_| known.is_some()) {
                Some(index) => Some(self.material(index, colored)),
                None if colored[0] => Some(self.material(usize::MAX, colored)),
                None => None,
            };
            parts.push((material, start..indices.len() / 3));
        }
        if indices.is_empty() {
            return Ok(());
        }
        if !colors.is_empty() {
            colors.resize(points.len(), [1.0; 4]);
        }

        let name = mesh.name.as_deref();
        let own = identifier(name, "Mesh", taken);
        let mut apis = vec!["\"MaterialBindingAPI\""];
        if bones.is_some() {
            apis.push("\"SkelBindingAPI\"");
        }
        let mut header = shown(name, &own);
        header.push(format!("prepend apiSchemas = [{}]", apis.join(", ")));
        self.text
            .open(format_args!("def Mesh {}", quoted(&own)), &header);
        if both {
            self.text.line("uniform bool doubleSided = 1");
        }
        let mut low = [f32::INFINITY; 3];
        let mut high = [f32::NEG_INFINITY; 3];
        for point in &points {
            for axis in 0..3 {
                low[axis] = low[axis].min(point[axis]);
                high[axis] = high[axis].max(point[axis]);
            }
        }
        let faces = list(std::iter::repeat_n(3, indices.len() / 3));
        let mut lines = vec![
            format!("float3[] extent = {}", tuples(&[low, high])),
            format!("int[] faceVertexCounts = {faces}"),
            format!("int[] faceVertexIndices = {}", list(&indices)),
        ];
        let vertex = "(\n        interpolation = \"vertex\"\n    )";
        let vertex = vertex.replace('\n', &format!("\n{}", "    ".repeat(self.text.depth - 1)));
        if !normals.is_empty() {
            lines.push(format!(
                "normal3f[] normals = {} {vertex}",
                tuples(&normals)
            ));
        }
        lines.push(format!("point3f[] points = {}", tuples(&points)));
        for (set, values) in &coordinates {
            let name = coordinate(*set);
            let values = tuples(values);
            lines.push(format!("texCoord2f[] primvars:{name} = {values} {vertex}"));
        }
        if !colors.is_empty() {
            let own: Vec<[f32; 3]> = colors.iter().map(|[r, g, b, _]| [*r, *g, *b]).collect();
            lines.push(format!(
                "color3f[] primvars:displayColor = {} {vertex}",
                tuples(&own)
            ));
            if colors.iter().any(|color| color[3] < 1.0) {
                lines.push(format!(
                    "float[] primvars:displayOpacity = {} {vertex}",
                    numbers(colors.iter().map(|color| color[3]))
                ));
            }
        }
        lines.push("uniform token subdivisionScheme = \"none\"".into());
        if let Some((bones, parent)) = bones {
            lines.push(format!("rel skel:skeleton = <{}>", bones.skeleton));
            let each = pulls.iter().map(Vec::len).max().unwrap_or(0).max(1);
            let spread = pulls.iter().flat_map(|own| {
                own.iter()
                    .copied()
                    .chain(std::iter::repeat((0, 0.0)))
                    .take(each)
            });
            let (slots, weights): (Vec<u32>, Vec<f32>) = spread.unzip();
            let head = vertex.replace(
                "interpolation",
                &format!(
                    "elementSize = {each}\n{}interpolation",
                    "    ".repeat(self.text.depth + 1)
                ),
            );
            lines.push(format!(
                "int[] primvars:skel:jointIndices = {} {head}",
                list(slots)
            ));
            lines.push(format!(
                "float[] primvars:skel:jointWeights = {} {head}",
                numbers(weights)
            ));
            let geometry = matrix(&DMat4::IDENTITY);
            lines.push(format!(
                "matrix4d primvars:skel:geomBindTransform = {geometry}"
            ));
            // Some parts may have fewer shapes than the mesh.
            let count = group.iter().map(|p| p.targets.len()).max().unwrap_or(0);
            let names = &bones.shapes[..count.min(bones.shapes.len())];
            if !names.is_empty() {
                lines.push(format!(
                    "uniform token[] skel:blendShapes = {}",
                    list(names.iter().map(|name| quoted(name)))
                ));
                let targets = names.iter();
                let targets = targets.map(|name| format!("<{parent}/{own}/{name}>"));
                lines.push(format!("rel skel:blendShapeTargets = {}", list(targets)));
            }
        }
        let one = parts.iter().all(|(material, _)| *material == parts[0].0);
        if let (true, Some(material)) = (one, &parts[0].0) {
            lines.push(binding(material));
        } else if !one {
            let family = "uniform token subsetFamily:materialBind:familyType = \"nonOverlapping\"";
            lines.push(family.into());
        }
        lines.iter().for_each(|line| self.text.line(line));

        let shapes = bones.map_or(&[][..], |(bones, _)| &bones.shapes);
        let mut inner = Names::with(shapes.iter().map(String::as_str));
        if let Some((bones, _)) = bones {
            self.shapes(group, bones, points.len())?;
        }
        if !one {
            for (material, range) in parts {
                let Some(material) = material else { continue };
                let name = identifier(Some(&material), "Part", &mut inner);
                let header = ["prepend apiSchemas = [\"MaterialBindingAPI\"]".to_owned()];
                self.text
                    .open(format_args!("def GeomSubset {}", quoted(&name)), &header);
                self.text.line("uniform token elementType = \"face\"");
                self.text
                    .line("uniform token familyName = \"materialBind\"");
                self.text
                    .line(format_args!("int[] indices = {}", list(range)));
                self.text.line(binding(&material));
                self.text.close();
            }
        }
        self.text.close();
        Ok(())
    }

    /// Writes what the shapes of a mesh move.
    fn shapes(&mut self, group: &Group<'a>, bones: &Bones, count: usize) -> Result<()> {
        let asset = self.asset;
        for (shape, name) in bones.shapes.iter().enumerate() {
            let read = |kind: &str| -> Result<Vec<[f32; 3]>> {
                let mut all: Vec<[f32; 3]> = Vec::with_capacity(count);
                for primitive in group {
                    let size = match primitive.attributes.get("POSITION") {
                        Some(position) => asset.read_vectors::<3>(*position)?.len(),
                        None => continue,
                    };
                    let target: Option<&Attributes> = primitive.targets.get(shape);
                    let mut own = match target.and_then(|target| target.get(kind)) {
                        Some(accessor) => asset.read_vectors::<3>(*accessor)?,
                        None => Vec::new(),
                    };
                    own.resize(size, [0.0; 3]);
                    all.append(&mut own);
                }
                Ok(all)
            };
            let (places, turns) = (read("POSITION")?, read("NORMAL")?);
            let moved: Vec<usize> = (0..places.len())
                .filter(|at| places[*at] != [0.0; 3] || turns[*at] != [0.0; 3])
                .collect();
            let pick = |from: &[[f32; 3]]| -> String {
                tuples(&moved.iter().map(|at| from[*at]).collect::<Vec<_>>())
            };
            let (offsets, normals) = (pick(&places), pick(&turns));
            self.text
                .open(format_args!("def BlendShape {}", quoted(name)), &[]);
            self.text
                .line(format_args!("uniform vector3f[] offsets = {offsets}"));
            self.text
                .line(format_args!("uniform vector3f[] normalOffsets = {normals}"));
            self.text
                .line(format_args!("uniform int[] pointIndices = {}", list(moved)));
            self.text.close();
        }
        Ok(())
    }

    /// The name of a material in the file.
    fn material(&mut self, index: usize, [colored, fades]: [bool; 2]) -> String {
        let key = (index, colored, fades);
        if let Some(known) = self.materials.get(&key) {
            return known.clone();
        }
        let name = self
            .doc
            .materials
            .get(index)
            .and_then(|m| m.name.as_deref());
        let own = identifier(name, "Material", &mut self.material_names);
        self.materials.insert(key, own.clone());
        own
    }

    fn write_materials(&mut self) -> Result<()> {
        // Shared meshes are written later, so their materials are named here.
        let shared: Vec<usize> = self.shared.keys().copied().collect();
        let content = std::mem::take(&mut self.text);
        for mesh in shared {
            self.mesh(mesh, None, &mut Names::default())?;
        }
        self.text = content;
        if self.materials.is_empty() {
            return Ok(());
        }
        self.text.open("def Scope \"Materials\"", &[]);
        for ((index, colored, fades), name) in self.materials.clone() {
            let usual = Material::default();
            let material = self.doc.materials.get(index).unwrap_or(&usual);
            self.write_material(material, &name, colored, fades)?;
        }
        self.text.close();
        Ok(())
    }

    fn write_material(
        &mut self,
        material: &Material,
        own: &str,
        colored: bool,
        fades: bool,
    ) -> Result<()> {
        let place = format!("/Root/Materials/{own}");
        let label = material.name.as_deref();
        for name in material.extensions.keys() {
            let known = [
                "KHR_materials_emissive_strength",
                "KHR_materials_ior",
                "KHR_materials_clearcoat",
            ];
            if known.contains(&name.as_str()) || name == "KHR_materials_variants" {
                continue;
            }
            let effect = name.rsplit("materials_").next().unwrap_or(name);
            self.note(format!("materials: {effect} was left out"));
        }
        let extension = |name: &str, field: &str, usual: f64| {
            let value = material.extensions.get(name).and_then(|e| e.get(field));
            value.and_then(Value::as_f64).unwrap_or(usual)
        };
        let usual = gltf_kit::PbrMetallicRoughness::default();
        let pbr = material.pbr_metallic_roughness.as_ref().unwrap_or(&usual);
        let [r, g, b, a] = pbr.base_color_factor.unwrap_or([1.0; 4]);
        let mask = material.alpha_mode.as_deref() == Some("MASK");
        let clear = mask || material.alpha_mode.as_deref() == Some("BLEND");

        let mut inputs: Vec<String> = Vec::new();
        let mut nodes: Vec<Vec<String>> = Vec::new();
        let mut texture = |writer: &mut Self,
                           info: &TextureInfo,
                           name: &str,
                           scale: [f64; 4],
                           bias: [f64; 4],
                           light: bool|
         -> Result<Option<bool>> {
            let Some((file, holes)) = writer.picture(info)? else {
                return Ok(None);
            };
            nodes.push(writer.texture_nodes(info, &place, name, &file, scale, bias, light));
            Ok(Some(holes))
        };

        let mut holes = None;
        if let Some(info) = &pbr.base_color_texture {
            holes = texture(self, info, "Color", [r, g, b, a], [0.0; 4], true)?;
        }
        inputs.push(if colored {
            format!("color3f inputs:diffuseColor.connect = <{place}/VertexColor.outputs:result>")
        } else if holes.is_some() {
            format!("color3f inputs:diffuseColor.connect = <{place}/Color.outputs:rgb>")
        } else {
            format!("color3f inputs:diffuseColor = {}", tuple(&[r, g, b]))
        });
        if clear {
            inputs.push(if fades {
                format!("float inputs:opacity.connect = <{place}/VertexOpacity.outputs:result>")
            } else if holes == Some(true) {
                format!("float inputs:opacity.connect = <{place}/Color.outputs:a>")
            } else {
                format!("float inputs:opacity = {}", Number(a))
            });
        }
        if mask {
            // Zero would mean a surface that fades.
            let limit = material.alpha_cutoff.unwrap_or(0.5).max(1e-3);
            inputs.push(format!("float inputs:opacityThreshold = {}", Number(limit)));
        }
        let metal = pbr.metallic_factor.unwrap_or(1.0);
        let rough = pbr.roughness_factor.unwrap_or(1.0);
        let packed = match &pbr.metallic_roughness_texture {
            Some(info) => {
                let scale = [1.0, rough, metal, 1.0];
                texture(self, info, "MetalRough", scale, [0.0; 4], false)?
            }
            None => None,
        };
        if packed.is_some() {
            inputs.push(format!(
                "float inputs:metallic.connect = <{place}/MetalRough.outputs:b>"
            ));
            inputs.push(format!(
                "float inputs:roughness.connect = <{place}/MetalRough.outputs:g>"
            ));
        } else {
            inputs.push(format!("float inputs:metallic = {}", Number(metal)));
            inputs.push(format!("float inputs:roughness = {}", Number(rough)));
        }
        if let Some(info) = &material.normal_texture {
            let s = info.scale.unwrap_or(1.0);
            let (scale, bias) = ([2.0 * s, 2.0 * s, 2.0, 1.0], [-s, -s, -1.0, 0.0]);
            if texture(self, info, "Normal", scale, bias, false)?.is_some() {
                inputs.push(format!(
                    "normal3f inputs:normal.connect = <{place}/Normal.outputs:rgb>"
                ));
            }
        }
        if let Some(info) = &material.occlusion_texture {
            let s = info.strength.unwrap_or(1.0);
            let (scale, bias) = ([s, s, s, 1.0], [1.0 - s, 1.0 - s, 1.0 - s, 0.0]);
            if texture(self, info, "Occlusion", scale, bias, false)?.is_some() {
                inputs.push(format!(
                    "float inputs:occlusion.connect = <{place}/Occlusion.outputs:r>"
                ));
            }
        }
        let strength = extension("KHR_materials_emissive_strength", "emissiveStrength", 1.0);
        let glow = material.emissive_factor.unwrap_or([0.0; 3]);
        let glow = glow.map(|value| value * strength);
        if glow.iter().any(|value| *value > 0.0) {
            let map = match &material.emissive_texture {
                Some(info) => {
                    let [r, g, b] = glow;
                    texture(self, info, "Glow", [r, g, b, 1.0], [0.0; 4], true)?
                }
                None => None,
            };
            inputs.push(match map {
                Some(_) => {
                    format!("color3f inputs:emissiveColor.connect = <{place}/Glow.outputs:rgb>")
                }
                None => format!("color3f inputs:emissiveColor = {}", tuple(&glow)),
            });
        }
        let ior = extension("KHR_materials_ior", "ior", 1.5);
        inputs.push(format!("float inputs:ior = {}", Number(ior)));
        let coat = extension("KHR_materials_clearcoat", "clearcoatFactor", 0.0);
        if coat > 0.0 {
            let rough = extension("KHR_materials_clearcoat", "clearcoatRoughnessFactor", 0.0);
            let coat_maps = material.extensions.get("KHR_materials_clearcoat");
            if coat_maps
                .and_then(Value::as_object)
                .is_some_and(|coat| coat.keys().any(|key| key.ends_with("Texture")))
            {
                self.note(
                    "textures of a clear coat were left out; the coat has one value all over",
                );
            }
            inputs.push(format!("float inputs:clearcoat = {}", Number(coat)));
            inputs.push(format!(
                "float inputs:clearcoatRoughness = {}",
                Number(rough)
            ));
        }
        for (wanted, name, kind, primvar) in [
            (colored, "VertexColor", "float3", "displayColor"),
            (fades, "VertexOpacity", "float", "displayOpacity"),
        ] {
            if wanted {
                nodes.push(vec![
                    format!("def Shader \"{name}\""),
                    format!("uniform token info:id = \"UsdPrimvarReader_{kind}\""),
                    format!("string inputs:varname = \"{primvar}\""),
                    format!("{kind} outputs:result"),
                ]);
            }
        }

        self.text.open(
            format_args!("def Material {}", quoted(own)),
            &shown(label, own),
        );
        self.text.line(format_args!(
            "token outputs:surface.connect = <{place}/Surface.outputs:surface>"
        ));
        self.text.open("def Shader \"Surface\"", &[]);
        self.text
            .line("uniform token info:id = \"UsdPreviewSurface\"");
        inputs.iter().for_each(|line| self.text.line(line));
        self.text.line("token outputs:surface");
        self.text.close();
        for node in nodes.iter().flat_map(|node| {
            node.split(|line| line.is_empty())
                .filter(|node| !node.is_empty())
        }) {
            self.text.open(&node[0], &[]);
            node[1..].iter().for_each(|line| self.text.line(line));
            self.text.close();
        }
        self.text.close();
        Ok(())
    }

    /// The shaders that read a texture: each its first line, then what is in
    /// it, with an empty line between them.
    #[allow(clippy::too_many_arguments)]
    fn texture_nodes(
        &mut self,
        info: &TextureInfo,
        place: &str,
        name: &str,
        file: &str,
        scale: [f64; 4],
        bias: [f64; 4],
        light: bool,
    ) -> Vec<String> {
        let texture = self.doc.textures.get(info.index.get());
        let sampler = texture.and_then(|texture| self.doc.samplers.get(texture.sampler?.get()));
        let wrap = |mode: Option<u32>| match mode {
            Some(33071) => "clamp",
            Some(33648) => "mirror",
            _ => "repeat",
        };
        let (s, t) = sampler.map_or((None, None), |s| (s.wrap_s, s.wrap_t));
        let moved = info.extensions.get("KHR_texture_transform");
        let set = moved.and_then(|moved| moved.get("texCoord")?.as_u64());
        let set = set.and_then(|set| u32::try_from(set).ok());
        let set = set.or(info.tex_coord).unwrap_or(0);
        let mut lines = vec![
            format!("def Shader \"{name}Coordinates\""),
            "uniform token info:id = \"UsdPrimvarReader_float2\"".into(),
            format!("string inputs:varname = \"{}\"", coordinate(set)),
            "float2 outputs:result".into(),
            String::new(),
        ];
        let mut from = format!("{place}/{name}Coordinates");
        if let Some(moved) = moved {
            let two = |field: &str, usual: f64| {
                let at = |at: usize| moved.get(field)?.get(at)?.as_f64();
                [0, 1].map(|index| at(index).unwrap_or(usual))
            };
            let turn = moved.get("rotation").and_then(Value::as_f64);
            let turn = turn.unwrap_or(0.0);
            let (offset, size) = (two("offset", 0.0), two("scale", 1.0));
            // The v of USD runs up, that of glTF runs down.
            let (sin, cos) = turn.sin_cos();
            let shift = [offset[0] + sin * size[1], 1.0 - cos * size[1] - offset[1]];
            lines.extend([
                format!("def Shader \"{name}Move\""),
                "uniform token info:id = \"UsdTransform2d\"".into(),
                format!("float2 inputs:in.connect = <{from}.outputs:result>"),
                format!("float inputs:rotation = {}", Number(turn.to_degrees())),
                format!("float2 inputs:scale = {}", tuple(&size)),
                format!("float2 inputs:translation = {}", tuple(&shift)),
                "float2 outputs:result".into(),
                String::new(),
            ]);
            from = format!("{place}/{name}Move");
        }
        let space = if light { "sRGB" } else { "raw" };
        lines.extend([
            format!("def Shader \"{name}\""),
            "uniform token info:id = \"UsdUVTexture\"".into(),
            format!("asset inputs:file = @{file}@"),
            format!("float4 inputs:bias = {}", tuple(&bias)),
            format!("float4 inputs:scale = {}", tuple(&scale)),
            format!("token inputs:sourceColorSpace = \"{space}\""),
            format!("float2 inputs:st.connect = <{from}.outputs:result>"),
            format!("token inputs:wrapS = \"{}\"", wrap(s)),
            format!("token inputs:wrapT = \"{}\"", wrap(t)),
            "float outputs:r".into(),
            "float outputs:g".into(),
            "float outputs:b".into(),
            "float outputs:a".into(),
            "float3 outputs:rgb".into(),
        ]);
        lines
    }

    /// Puts the picture of a texture into the package, as PNG or JPEG.
    fn picture(&mut self, info: &TextureInfo) -> Result<Option<(String, bool)>> {
        let Some(texture) = self.doc.textures.get(info.index.get()) else {
            return Err(fail!("a texture does not exist"));
        };
        let images: Vec<Index<Image>> = texture.images().collect();
        let Some(first) = images.first().map(|image| image.get()) else {
            self.note("textures without a picture were left out");
            return Ok(None);
        };
        if let Some(known) = self.pictures.get(&first) {
            return Ok(known.clone());
        }
        let known = |bytes: &[u8]| matches!(sniff_image(bytes), Some("image/png" | "image/jpeg"));
        let mut plain = None;
        let mut other = None;
        let mut problem = None;
        for image in &images {
            match self.asset.image_bytes(*image) {
                Ok(bytes) if known(&bytes) => {
                    plain.get_or_insert((*image, bytes.into_owned()));
                }
                Ok(bytes) => match texture::decode(&bytes) {
                    Ok(picture) => {
                        other.get_or_insert((*image, picture));
                    }
                    Err(error) => problem = Some(error.to_string()),
                },
                Err(error) => problem = Some(error.to_string()),
            }
        }
        let made = match (plain, other) {
            (Some((image, bytes)), _) => {
                let png = sniff_image(&bytes) == Some("image/png");
                // A picture that cannot be read is still passed on.
                let holes = png
                    && texture::decode(&bytes).is_ok_and(|picture| {
                        picture.color().has_alpha()
                            && picture.to_rgba8().pixels().any(|pixel| pixel[3] < 255)
                    });
                Some((image, bytes, holes, if png { "png" } else { "jpg" }))
            }
            (None, Some((image, picture))) => {
                let holes = picture.color().has_alpha()
                    && picture.to_rgba8().pixels().any(|pixel| pixel[3] < 255);
                let picture = if holes {
                    picture
                } else {
                    picture.to_rgb8().into()
                };
                Some((image, texture::png(&picture)?, holes, "png"))
            }
            (None, None) => None,
        };
        let entry = match made {
            Some((image, bytes, holes, kind)) => {
                let image = self.doc.images.get(image.get());
                let stem = image.and_then(|image| {
                    let name = image.name.as_deref().or(image.uri.as_deref());
                    let name = name.filter(|name| !name.starts_with("data:"))?;
                    let name = name.rsplit(['/', '\\']).next()?;
                    Some(name.rsplit_once('.').map_or(name, |(stem, _)| stem))
                });
                let stem = identifier(stem, "texture", &mut self.file_names);
                let path = format!("textures/{stem}.{kind}");
                self.files.push((path.clone(), bytes));
                Some((path, holes))
            }
            None => {
                let problem = problem.unwrap_or_default();
                self.note(format!("a texture was left out: {problem}"));
                None
            }
        };
        self.pictures.insert(first, entry.clone());
        Ok(entry)
    }
}

/// The checksum of ZIP files.
fn checksum(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut at = 0;
        while at < 256 {
            let mut value = at as u32;
            let mut bit = 0;
            while bit < 8 {
                value = (value >> 1) ^ (0xEDB8_8320 * (value & 1));
                bit += 1;
            }
            table[at] = value;
            at += 1;
        }
        table
    };
    let step = |sum: u32, byte: &u8| (sum >> 8) ^ TABLE[((sum ^ u32::from(*byte)) & 255) as usize];
    !bytes.iter().fold(!0, step)
}

/// A ZIP file without compression whose files start at multiples of 64
/// bytes, so that programs can use them in place.
fn zip(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    const HEADER: usize = 30;
    let small = |size: usize| {
        u32::try_from(size).map_err(|_| fail!("a USDZ file cannot be larger than 4 GB"))
    };
    let mut out: Vec<u8> = Vec::new();
    let mut directory: Vec<u8> = Vec::new();
    for (name, bytes) in files {
        let start = out.len();
        // The extra field fills the gap; it needs four bytes itself.
        let mut gap = (64 - (start + HEADER + name.len()) % 64) % 64;
        if gap > 0 && gap < 4 {
            gap += 64;
        }
        let mut common: Vec<u8> = Vec::new();
        // Version, flags, no compression, and midnight of 1 January 1980.
        for value in [10u16, 0, 0, 0, 33] {
            common.extend(value.to_le_bytes());
        }
        common.extend(checksum(bytes).to_le_bytes());
        common.extend(small(bytes.len())?.to_le_bytes());
        common.extend(small(bytes.len())?.to_le_bytes());
        common.extend((name.len() as u16).to_le_bytes());

        out.extend(b"PK\x03\x04");
        out.extend(&common);
        out.extend((gap as u16).to_le_bytes());
        out.extend(name.as_bytes());
        if gap > 0 {
            out.extend(0x1986u16.to_le_bytes());
            out.extend((gap as u16 - 4).to_le_bytes());
            out.resize(out.len() + gap - 4, 0);
        }
        out.extend(bytes);

        directory.extend(b"PK\x01\x02");
        directory.extend(10u16.to_le_bytes());
        directory.extend(&common);
        // No extra field, comment, disk or attributes.
        directory.extend([0; 12]);
        directory.extend(small(start)?.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let (start, size) = (small(out.len())?, small(directory.len())?);
    let count = u16::try_from(files.len()).map_err(|_| fail!("the model has too many textures"))?;
    out.extend(directory);
    out.extend(b"PK\x05\x06");
    out.extend([0; 4]);
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(size.to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0; 2]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_in_a_package_are_aligned() {
        assert_eq!(checksum(b"123456789"), 0xCBF4_3926);
        let files = ["model.usda", "textures/a.png", "textures/another.png"];
        let files = files.map(|name| (name.to_owned(), name.repeat(7).into_bytes()));
        let package = zip(&files).unwrap();
        for (name, bytes) in &files {
            let found = package.windows(bytes.len()).position(|part| part == bytes);
            assert_eq!(found.unwrap() % 64, 0, "{name}");
        }
    }
}
