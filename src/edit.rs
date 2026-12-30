//! What `repair`, `unwrap` and `bake` share: opening and saving files, and
//! the vertices of a primitive as streams that can be picked and replaced.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use glam::{DMat3, DMat4, Mat3, Vec3};
use gltf_kit::{Asset, Attributes, Component, Element, Format, Primitive, Severity, ARRAY_BUFFER};

use crate::commands::{error_codes, note_errors, save, total_bytes, Access, Cost, Reading};
use crate::error::{fail, Result};
use crate::import::Loaded;
use crate::scene::{largest_scale, Draw, Scene};

/// A model that was read to be changed and written elsewhere.
pub(crate) struct Opened {
    pub asset: Asset,
    pub notes: Vec<String>,
    pub before: Cost,
    output: PathBuf,
    /// The files the input consists of.
    read: Vec<PathBuf>,
    known_errors: Vec<&'static str>,
}

impl Opened {
    pub fn new(access: &Access, reading: &Reading, input: &Path, output: &Path) -> Result<Self> {
        let input = access.input(input)?;
        let output = access.output(output, &[&input])?;
        let Loaded {
            mut asset,
            notes,
            files,
        } = reading.load(access, &input)?;
        let known_errors = error_codes(&asset);
        let bytes = total_bytes(&input, &asset)?;
        let unknown = asset.document.unknown_index_extensions();
        if !unknown.is_empty() {
            return Err(fail!(
                "the file uses {}, which may refer to parts that would be renumbered; \
                 remove it first with optimize --drop-extension",
                unknown.join(", ")
            ));
        }
        asset.decompress()?;
        let before = Cost::new(&asset, bytes)?;
        Ok(Self {
            asset,
            notes,
            before,
            output,
            read: files,
            known_errors,
        })
    }

    /// Goes on with another model, such as the light one of `bake`: the result
    /// will hold its content, and must not replace its files either.
    pub fn replace(&mut self, other: Self) {
        self.asset = other.asset;
        self.notes.extend(other.notes);
        self.known_errors = other.known_errors;
        self.read.extend(other.read);
    }

    /// Removes what is unused and writes the file, unless it has errors the
    /// input did not have.
    pub fn save(mut self, access: &Access) -> Result<(PathBuf, Cost, Cost, Vec<String>)> {
        self.asset.dedup()?;
        self.asset.prune()?;
        let report = self.asset.validate();
        let mut errors = report
            .issues
            .iter()
            .filter(|issue| issue.severity == Severity::Error);
        if let Some(issue) = errors.find(|issue| !self.known_errors.contains(&issue.code)) {
            return Err(fail!(
                "the result would be invalid, nothing was written: {issue}"
            ));
        }
        note_errors(&self.asset, &mut self.notes);
        access.prepare(&mut self.asset, &self.output, &self.read)?;
        save(&self.asset, &self.output, &mut self.notes)?;
        let bytes = total_bytes(&self.output, &self.asset)?;
        let after = Cost::new(&self.asset, bytes)?;
        Ok((self.output, self.before, after, self.notes))
    }
}

/// Where a stream belongs: an attribute, or one of a morph target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub target: Option<usize>,
    pub name: String,
}

impl Slot {
    pub fn attribute(name: &str) -> Self {
        Self {
            target: None,
            name: name.to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Stream {
    pub slot: Slot,
    format: Format,
    data: Vec<u8>,
}

/// The triangles of a primitive with everything its vertices hold.
#[derive(Debug, Clone)]
pub(crate) struct Part {
    pub positions: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub streams: Vec<Stream>,
}

impl Part {
    /// Reads a primitive with all vertices it names, those without triangles
    /// too; `None` for points, lines and empty ones.
    pub fn read(asset: &Asset, primitive: &Primitive) -> Result<Option<Self>> {
        Self::load(asset, primitive, false)
    }

    /// [`Part::read`] with only the vertices of its triangles: the primitives
    /// of a mesh often share one long list.
    pub fn read_used(asset: &Asset, primitive: &Primitive) -> Result<Option<Self>> {
        Self::load(asset, primitive, true)
    }

    fn load(asset: &Asset, primitive: &Primitive, compact: bool) -> Result<Option<Self>> {
        let Some(position) = primitive.attributes.get("POSITION") else {
            return Ok(None);
        };
        let mut indices = match asset.read_triangles(primitive)? {
            Some(indices) if !indices.is_empty() => indices,
            _ => return Ok(None),
        };
        let mut positions = asset.read_vectors::<3>(*position)?;
        let count = positions.len();
        if let Some(index) = indices.iter().find(|index| **index as usize >= count) {
            return Err(fail!("a mesh uses vertex {index} of {count}"));
        }
        let used = if compact {
            compacted(&mut indices, count)
        } else {
            None
        };
        if let Some(used) = &used {
            positions = used.iter().map(|v| positions[*v as usize]).collect();
        }
        let own = primitive.attributes.iter().map(|entry| (None, entry));
        let targets = primitive.targets.iter().enumerate();
        let morphs = targets.flat_map(|(target, list)| list.iter().map(move |e| (Some(target), e)));
        let mut streams = Vec::new();
        for (target, (name, accessor)) in own.chain(morphs) {
            let format = asset.format(*accessor)?;
            let data = asset.packed(*accessor)?;
            if data.len() != count * format.size() {
                return Err(fail!("the attributes of a mesh have different counts"));
            }
            let data = match &used {
                Some(used) => picked(&data, format.size(), used),
                None => data.into_owned(),
            };
            streams.push(Stream {
                slot: Slot {
                    target,
                    name: name.clone(),
                },
                format,
                data,
            });
        }
        Ok(Some(Self {
            positions,
            indices,
            streams,
        }))
    }

    /// Keeps only the listed vertices, which may repeat. The indices are left
    /// for the caller to replace.
    pub fn pick(&mut self, vertices: &[u32]) {
        for stream in &mut self.streams {
            stream.data = picked(&stream.data, stream.format.size(), vertices);
        }
        self.positions = vertices
            .iter()
            .map(|vertex| self.positions[*vertex as usize])
            .collect();
    }

    /// An attribute as numbers; empty when there is none, or when it has
    /// fewer than `N` of them for each vertex.
    pub fn floats<const N: usize>(&self, slot: &Slot) -> Vec<[f32; N]> {
        let Some(stream) = self.streams.iter().find(|stream| stream.slot == *slot) else {
            return Vec::new();
        };
        let width = width(stream.format);
        if stream.format.size() < N * width {
            return Vec::new();
        }
        let value = |bytes: &[u8]| number(stream.format, bytes);
        let elements = stream.data.chunks_exact(stream.format.size());
        elements
            .map(|bytes| std::array::from_fn(|i| value(&bytes[i * width..])))
            .collect()
    }

    /// Replaces or adds an attribute: one value for each vertex.
    pub fn set<const N: usize>(&mut self, slot: Slot, values: &[[f32; N]]) {
        let element = match N {
            2 => Element::Vec2,
            3 => Element::Vec3,
            _ => Element::Vec4,
        };
        let format = Format {
            component: Component::F32,
            element,
            normalized: false,
        };
        let bytes = values.iter().flatten().flat_map(|v| v.to_le_bytes());
        let data: Vec<u8> = bytes.collect();
        match self.streams.iter_mut().find(|stream| stream.slot == slot) {
            Some(stream) => (stream.format, stream.data) = (format, data),
            None => self.streams.push(Stream { slot, format, data }),
        }
    }

    /// Removes an attribute.
    pub fn remove(&mut self, name: &str) {
        self.streams.retain(|stream| stream.slot.name != name);
    }

    /// Whether another primitive's vertices can be put among these.
    pub fn is_like(&self, other: &Self) -> bool {
        self.streams.len() == other.streams.len()
            && self
                .streams
                .iter()
                .zip(&other.streams)
                .all(|(a, b)| a.slot == b.slot && a.format == b.format)
    }

    /// Adds a vertex of a primitive this one [is like](Self::is_like).
    pub fn copy_vertex(&mut self, other: &Self, vertex: u32) -> u32 {
        for (stream, from) in self.streams.iter_mut().zip(&other.streams) {
            let size = stream.format.size();
            let start = vertex as usize * size;
            stream
                .data
                .extend_from_slice(&from.data[start..start + size]);
        }
        self.positions.push(other.positions[vertex as usize]);
        self.positions.len() as u32 - 1
    }

    /// Adds a vertex between others, given with their shares.
    pub fn blend_vertex(
        &mut self,
        shares: &[(u32, f64)],
        position: [f32; 3],
        normal: [f32; 3],
    ) -> u32 {
        let first = shares
            .iter()
            .copied()
            .reduce(|a, b| if b.1 > a.1 { b } else { a });
        let first = first.map_or(0, |(vertex, _)| vertex);
        let sum: f64 = shares.iter().map(|(_, share)| share).sum();
        let skin = self.blend_skin(shares);
        for stream in &mut self.streams {
            let format = stream.format;
            let (size, width) = (format.size(), width(format));
            let name = stream.slot.name.as_str();
            let own = stream.slot.target.is_none();
            let nearest = first as usize * size;
            let whole = !format.normalized && format.component != Component::F32;
            if let Some(set) = name.strip_prefix("JOINTS_").filter(|_| own) {
                for (joint, _) in skin.get(set).into_iter().flatten() {
                    push_number(format, *joint as f32, &mut stream.data);
                }
                // Not a set of four with weights.
                if stream.data.len() < (self.positions.len() + 1) * size {
                    stream.data.extend_from_within(nearest..nearest + size);
                }
                continue;
            }
            if let Some(set) = name.strip_prefix("WEIGHTS_").filter(|_| own) {
                for (_, weight) in skin.get(set).into_iter().flatten() {
                    push_number(format, *weight, &mut stream.data);
                }
                if stream.data.len() < (self.positions.len() + 1) * size {
                    stream.data.extend_from_within(nearest..nearest + size);
                }
                continue;
            }
            // Numbers of things cannot be mixed.
            if name.starts_with('_') && whole {
                stream.data.extend_from_within(nearest..nearest + size);
                continue;
            }
            let mut values = vec![0.0; size / width];
            for (vertex, share) in shares {
                let start = *vertex as usize * size;
                let numbers = stream.data[start..start + size].chunks_exact(width);
                for (value, bytes) in values.iter_mut().zip(numbers) {
                    *value += f64::from(number(format, bytes)) * share / sum;
                }
            }
            let mut values: Vec<f32> = values.into_iter().map(|value| value as f32).collect();
            match (name, values.as_mut_slice()) {
                ("POSITION", values) if own => values.copy_from_slice(&position),
                ("NORMAL", values) if own => values.copy_from_slice(&normal),
                ("TANGENT", [x, y, z, side]) => {
                    // Along the surface, and the side is one or the other.
                    let normal = Vec3::from_array(normal);
                    let along = Vec3::new(*x, *y, *z).reject_from_normalized(normal);
                    let along = along.try_normalize();
                    let along = along.unwrap_or_else(|| normal.any_orthonormal_vector());
                    [*x, *y, *z] = along.to_array();
                    *side = if *side < 0.0 { -1.0 } else { 1.0 };
                }
                _ => {}
            }
            for value in values {
                push_number(format, value, &mut stream.data);
            }
        }
        self.positions.push(position);
        self.positions.len() as u32 - 1
    }

    /// The joints with the largest shares and their weights, by the number of
    /// the set.
    fn blend_skin(&self, shares: &[(u32, f64)]) -> HashMap<String, Vec<(u32, f32)>> {
        let find = |name: String| {
            let slot = Slot::attribute(&name);
            let stream = self.streams.iter().find(|stream| stream.slot == slot)?;
            (stream.format.size() == 4 * width(stream.format)).then_some(stream)
        };
        let sets: Vec<(String, &Stream, &Stream)> = (0..)
            .map_while(|set: usize| {
                let joints = find(format!("JOINTS_{set}"))?;
                Some((set.to_string(), joints, find(format!("WEIGHTS_{set}"))?))
            })
            .collect();
        let mut all: BTreeMap<u32, f64> = BTreeMap::new();
        for (_, joints, weights) in &sets {
            for (vertex, share) in shares {
                let value = |stream: &Stream, slot: usize| {
                    let start = *vertex as usize * stream.format.size();
                    let start = start + slot * width(stream.format);
                    number(stream.format, &stream.data[start..])
                };
                for slot in 0..4 {
                    let weight = f64::from(value(weights, slot));
                    if weight > 0.0 {
                        *all.entry(value(joints, slot) as u32).or_default() += weight * share;
                    }
                }
            }
        }
        let mut all: Vec<(u32, f64)> = all.into_iter().collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1));
        all.truncate(sets.len() * 4);
        let sum: f64 = all.iter().map(|(_, weight)| weight).sum();
        let Some((_, _, weights)) = sets.first().filter(|_| sum > 0.0) else {
            return HashMap::new();
        };
        // Rounded they must still add up to one: the largest takes the rest.
        let steps = f64::from(most(weights.format));
        let round = |weight: f64| {
            if weights.format.component == Component::F32 {
                weight
            } else {
                (weight * steps).round() / steps
            }
        };
        for (_, weight) in &mut all {
            *weight = round(*weight / sum);
        }
        let rest: f64 = all.iter().skip(1).map(|(_, weight)| weight).sum();
        if let Some((_, weight)) = all.first_mut() {
            *weight = 1.0 - rest;
        }
        for (joint, weight) in &mut all {
            if *weight <= 0.0 {
                (*joint, *weight) = (0, 0.0);
            }
        }
        all.resize(sets.len() * 4, (0, 0.0));
        let four = all.chunks(4);
        sets.into_iter()
            .zip(four)
            .map(|((set, ..), four)| {
                let four = four.iter().map(|(joint, weight)| (*joint, *weight as f32));
                (set, four.collect())
            })
            .collect()
    }

    /// Adds the triangles of a primitive this one [is like](Self::is_like).
    pub fn append(&mut self, other: &Self) -> Result<()> {
        let start = self.positions.len();
        if u32::try_from(start + other.positions.len()).is_err() {
            return Err(fail!("a mesh has more vertices than indices can count"));
        }
        for (stream, from) in self.streams.iter_mut().zip(&other.streams) {
            stream.data.extend_from_slice(&from.data);
        }
        self.positions.extend_from_slice(&other.positions);
        let indices = other.indices.iter().map(|index| index + start as u32);
        self.indices.extend(indices);
        Ok(())
    }

    /// Makes one of equal vertices and drops those without triangles.
    pub fn weld(&mut self) {
        let first = self.equal_vertices();
        let mut numbers = vec![u32::MAX; first.len()];
        let mut vertices = Vec::new();
        for index in &mut self.indices {
            let vertex = first[*index as usize];
            let number = &mut numbers[vertex as usize];
            if *number == u32::MAX {
                *number = vertices.len() as u32;
                vertices.push(vertex);
            }
            *index = *number;
        }
        self.pick(&vertices);
    }

    /// For each vertex the first one that is equal in every stream.
    pub fn equal_vertices(&self) -> Vec<u32> {
        let count = self.positions.len();
        let record: usize = self.streams.iter().map(|s| s.format.size()).sum();
        let mut records = vec![0; record * count];
        let mut offset = 0;
        for stream in &self.streams {
            let size = stream.format.size();
            for (vertex, element) in stream.data.chunks_exact(size).enumerate() {
                let start = vertex * record + offset;
                let place = &mut records[start..start + size];
                place.copy_from_slice(element);
                if stream.format.component == Component::F32 {
                    // Minus zero is zero.
                    for value in place.as_chunks_mut::<4>().0 {
                        if *value == (-0.0f32).to_le_bytes() {
                            *value = [0; 4];
                        }
                    }
                }
            }
            offset += size;
        }
        let mut first: HashMap<&[u8], u32> = HashMap::with_capacity(count);
        records
            .chunks_exact(record.max(1))
            .enumerate()
            .map(|(vertex, bytes)| *first.entry(bytes).or_insert(vertex as u32))
            .collect()
    }

    /// Moves the vertices as its morph targets do at these weights.
    pub fn morph(&mut self, weights: &[f64]) {
        for (target, weight) in weights.iter().enumerate().filter(|(_, w)| **w != 0.0) {
            for name in ["POSITION", "NORMAL"] {
                let slot = Slot {
                    target: Some(target),
                    name: name.to_owned(),
                };
                let base = Slot::attribute(name);
                let mut values = self.floats::<3>(&base);
                let changes = self.floats::<3>(&slot);
                if values.is_empty() || changes.is_empty() {
                    continue;
                }
                for (value, change) in values.iter_mut().zip(changes) {
                    *value = std::array::from_fn(|i| {
                        (f64::from(value[i]) + f64::from(change[i]) * weight) as f32
                    });
                }
                self.set(base, &values);
                if name == "POSITION" {
                    self.positions = values;
                }
            }
        }
    }

    /// Replaces the vertices and triangles of a primitive with these.
    pub fn write(&self, asset: &mut Asset, mesh: usize, primitive: usize) -> Result<()> {
        let mut attributes = Attributes::new();
        let mut targets: Vec<Attributes> = Vec::new();
        for stream in &self.streams {
            let bounds = stream.slot.name == "POSITION";
            let accessor =
                asset.add_accessor(stream.format, &stream.data, Some(ARRAY_BUFFER), bounds)?;
            match stream.slot.target {
                None => {
                    attributes.insert(stream.slot.name.clone(), accessor);
                }
                Some(target) => {
                    targets.resize_with(targets.len().max(target + 1), Attributes::new);
                    targets[target].insert(stream.slot.name.clone(), accessor);
                }
            }
        }
        let indices = asset.add_indices(&self.indices)?;
        let primitive = &mut asset.document.meshes[mesh].primitives[primitive];
        targets.resize_with(primitive.targets.len(), Attributes::new);
        primitive.attributes = attributes;
        primitive.targets = targets;
        primitive.indices = Some(indices);
        primitive.mode = None;
        // These describe the triangles that were there before.
        for name in ["CESIUM_primitive_outline", "EXT_mesh_manifold"] {
            primitive.extensions.shift_remove(name);
        }
        Ok(())
    }
}

/// The vertices in use, when they are not all, with the indices changed to
/// count only these.
fn compacted(indices: &mut [u32], count: usize) -> Option<Vec<u32>> {
    let mut used = indices.to_vec();
    used.sort_unstable();
    used.dedup();
    if used.len() == count {
        return None;
    }
    for index in indices {
        *index = used.partition_point(|vertex| vertex < index) as u32;
    }
    Some(used)
}

/// The bytes of some vertices that have `size` each.
fn picked(data: &[u8], size: usize, vertices: &[u32]) -> Vec<u8> {
    let mut picked = Vec::with_capacity(vertices.len() * size);
    for vertex in vertices {
        let start = *vertex as usize * size;
        picked.extend_from_slice(&data[start..start + size]);
    }
    picked
}

/// The bytes of one number.
fn width(format: Format) -> usize {
    match format.component {
        Component::I8 | Component::U8 => 1,
        Component::I16 | Component::U16 => 2,
        Component::U32 | Component::F32 => 4,
    }
}

/// What the integers of a format are divided by when it is normalized.
fn most(format: Format) -> f32 {
    match format.component {
        Component::I8 => 127.0,
        Component::U8 => 255.0,
        Component::I16 => 32767.0,
        Component::U16 => 65535.0,
        Component::U32 | Component::F32 => 1.0,
    }
}

/// The number the bytes start with.
fn number(format: Format, bytes: &[u8]) -> f32 {
    let width = width(format);
    let mut padded = [0; 4];
    padded[..width].copy_from_slice(&bytes[..width]);
    let word = u32::from_le_bytes(padded);
    let value = match format.component {
        Component::I8 => f32::from(word as u8 as i8),
        Component::I16 => f32::from(word as u16 as i16),
        Component::F32 => f32::from_bits(word),
        _ => word as f32,
    };
    if format.normalized {
        (value / most(format)).max(-1.0)
    } else {
        value
    }
}

/// Appends a number, the nearest one the format has.
fn push_number(format: Format, value: f32, data: &mut Vec<u8>) {
    let scale = if format.normalized { most(format) } else { 1.0 };
    let whole = (value * scale).round();
    match format.component {
        Component::I8 => data.extend((whole as i8).to_le_bytes()),
        Component::U8 => data.extend((whole as u8).to_le_bytes()),
        Component::I16 => data.extend((whole as i16).to_le_bytes()),
        Component::U16 => data.extend((whole as u16).to_le_bytes()),
        Component::U32 => data.extend((whole as u32).to_le_bytes()),
        Component::F32 => data.extend(value.to_le_bytes()),
    }
}

/// For each point the first one at the same place.
pub(crate) fn places(positions: &[[f32; 3]]) -> Vec<u32> {
    let mut first: HashMap<[u32; 3], u32> = HashMap::with_capacity(positions.len());
    let places = positions.iter().enumerate();
    places
        .map(|(vertex, position)| {
            // Adding zero turns minus zero into zero.
            let key = position.map(|v| (v + 0.0).to_bits());
            *first.entry(key).or_insert(vertex as u32)
        })
        .collect()
}

/// How a draw places the vertices of its mesh while no animation plays.
pub(crate) struct Pose {
    /// Of a mesh without a skeleton.
    world: DMat4,
    /// Bind pose to world, empty without a skeleton.
    joints: Vec<DMat4>,
    /// Of the morph targets.
    weights: Vec<f64>,
}

impl Pose {
    pub fn new(asset: &Asset, scene: &Scene, draw: &Draw) -> Result<Self> {
        let node = &asset.document.nodes[draw.node];
        let joints = match node.skin {
            Some(skin) => scene.joints(asset, skin.get())?,
            None => Vec::new(),
        };
        let weights = if node.weights.is_empty() {
            let mesh = asset.document.meshes.get(draw.mesh);
            mesh.map_or(Vec::new(), |mesh| mesh.weights.clone())
        } else {
            node.weights.clone()
        };
        Ok(Self {
            world: draw.world,
            joints,
            weights,
        })
    }

    /// Whether vertices of this part move on their own.
    pub fn bends(&self, part: &Part) -> bool {
        let named = |target, name: &str| {
            let mut slots = part.streams.iter().map(|stream| &stream.slot);
            slots.any(|slot| slot.target == target && slot.name == name)
        };
        let mut weights = self.weights.iter().enumerate();
        !self.joints.is_empty() && named(None, "JOINTS_0")
            || weights.any(|(target, weight)| {
                *weight != 0.0 && (named(Some(target), "POSITION") || named(Some(target), "NORMAL"))
            })
    }

    /// The part with its morph targets applied, and [`Pose::matrices`].
    pub fn bent(&self, part: &Part) -> Result<(Part, Vec<DMat4>)> {
        let mut part = part.clone();
        part.morph(&self.weights);
        let matrices = self.matrices(&part)?;
        Ok((part, matrices))
    }

    /// Mesh to world: one for all vertices, or one for each that follows
    /// joints. A transform without volume, which has no way back, counts as
    /// none.
    pub fn matrices(&self, part: &Part) -> Result<Vec<DMat4>> {
        let usable = |matrix: DMat4| {
            let usable = matrix.is_finite() && matrix.determinant() != 0.0;
            if usable {
                matrix
            } else {
                DMat4::IDENTITY
            }
        };
        let sets = (0..).map_while(|set: usize| {
            let joints = part.floats::<4>(&Slot::attribute(&format!("JOINTS_{set}")));
            let weights = part.floats::<4>(&Slot::attribute(&format!("WEIGHTS_{set}")));
            (!joints.is_empty() && !weights.is_empty()).then_some((joints, weights))
        });
        let sets: Vec<_> = match self.joints.is_empty() {
            true => Vec::new(),
            false => sets.collect(),
        };
        if sets.is_empty() {
            return Ok(vec![usable(self.world)]);
        }
        let of_vertex = |vertex: usize| {
            let (mut sum, mut total) = (DMat4::ZERO, 0.0);
            for (joints, weights) in &sets {
                for (joint, weight) in joints[vertex].iter().zip(weights[vertex]) {
                    if weight == 0.0 {
                        continue;
                    }
                    let matrix = self.joints.get(*joint as usize).ok_or_else(|| {
                        fail!("a vertex uses joint {joint}, which does not exist")
                    })?;
                    sum += *matrix * f64::from(weight);
                    total += f64::from(weight);
                }
            }
            Ok(usable(if total > 0.0 {
                sum * (1.0 / total)
            } else {
                self.world
            }))
        };
        (0..part.positions.len()).map(of_vertex).collect()
    }
}

/// The matrix of a vertex among [`Pose::matrices`].
pub(crate) fn matrix_of(matrices: &[DMat4], vertex: u32) -> &DMat4 {
    matrices.get(vertex as usize).unwrap_or(&matrices[0])
}

/// Whether [`Pose::matrices`] show a triangle as in a mirror, which turns its
/// corners the other way round.
pub(crate) fn is_mirrored(matrices: &[DMat4], corners: [u32; 3]) -> bool {
    let turned = corners.map(|vertex| matrix_of(matrices, vertex).determinant() < 0.0);
    turned.into_iter().filter(|turned| *turned).count() >= 2
}

/// Metres in a unit of the mesh under [`Pose::matrices`].
pub(crate) fn unit(matrices: &[DMat4]) -> f32 {
    let sum: f64 = matrices.iter().map(|m| m.determinant().abs().cbrt()).sum();
    (sum / matrices.len() as f64) as f32
}

/// Turns normals of a mesh to world.
pub(crate) fn normal_matrix(matrix: &DMat4) -> Mat3 {
    DMat3::from_mat4(*matrix).inverse().transpose().as_mat3()
}

/// The largest scale at which the scene draws each mesh, 1 when it does not.
pub(crate) fn mesh_scales(asset: &Asset, scene: &Scene) -> Result<Vec<f64>> {
    let mut scales = vec![0.0f64; asset.document.meshes.len()];
    for draw in &scene.draws {
        if let Some(scale) = scales.get_mut(draw.mesh) {
            let joints = match asset.document.nodes[draw.node].skin {
                Some(skin) => scene.joints(asset, skin.get())?,
                None => Vec::new(),
            };
            let matrices = if joints.is_empty() {
                &[draw.world][..]
            } else {
                &joints
            };
            let usable = matrices.iter().map(largest_scale);
            *scale = usable.filter(|v| v.is_finite()).fold(*scale, f64::max);
        }
    }
    for scale in &mut scales {
        if !(scale.is_normal() && *scale > 0.0) {
            *scale = 1.0;
        }
    }
    Ok(scales)
}

/// Whether three corners have no area: as `inspect` counts them.
pub(crate) fn is_flat(corners: [Vec3; 3]) -> bool {
    let [a, b, c] = corners.map(|corner| corner.as_dvec3());
    let longest = (b - a).length().max((c - b).length()).max((a - c).length());
    // Not finite counts as flat.
    let area = (b - a).cross(c - a).length();
    !area.is_finite() || area <= longest * longest * 1e-7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_of_a_long_list_reads_only_its_own_vertices() {
        let mut asset = Asset::new("test");
        let list: Vec<[f32; 3]> = (0..1000).map(|v| [v as f32, 0.0, 1.0]).collect();
        let list = asset.add_vectors(&list, None, true).unwrap();
        let indices = asset.add_indices(&[900, 7, 30, 30, 7, 8]).unwrap();
        let mut primitive = Primitive {
            indices: Some(indices),
            ..Primitive::default()
        };
        for name in ["POSITION", "NORMAL"] {
            primitive.attributes.insert(name.into(), list);
        }
        let part = Part::read_used(&asset, &primitive).unwrap().unwrap();
        assert_eq!(part.indices, [3, 0, 2, 2, 0, 1]);
        let wanted = [7.0, 8.0, 30.0, 900.0].map(|x| [x, 0.0, 1.0]);
        assert_eq!(part.positions, wanted);
        for stream in &part.streams {
            assert_eq!(part.floats::<3>(&stream.slot), wanted);
        }
        let all = Part::read(&asset, &primitive).unwrap().unwrap();
        assert_eq!(all.positions.len(), 1000);
    }
}
