//! Welding, simplifying and reordering triangle meshes.
//!
//! Vertices are only ever dropped, never moved or blended, so skins, morph
//! targets and custom attributes stay exact.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use glam::Vec3;
use gltf_kit::{Asset, Attributes, Format, Index, Primitive, ARRAY_BUFFER};
use mesh::{SimplifyOptions, SimplifySettings, VertexFlags, Workspace};
use meshoptimizer_rs as mesh;

use crate::error::{fail, Result};
use crate::scene::{largest_scale, Scene};
use crate::stats::pieces;
use crate::surface::{threads, Surface};

mod plates;

/// Where a vertex stream belongs in a primitive.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slot {
    Attribute(String),
    Target(usize, String),
}

#[derive(Debug, Clone)]
struct Stream {
    slot: Slot,
    format: Format,
    data: Vec<u8>,
}

/// A shape other triangles are compared with.
#[derive(Debug)]
struct Pose {
    positions: Vec<[f32; 3]>,
    /// The original triangles, once something is compared with them.
    surface: OnceLock<Surface>,
}

impl Pose {
    fn new(positions: Vec<[f32; 3]>) -> Self {
        Self {
            positions,
            surface: OnceLock::new(),
        }
    }

    fn surface(&self, indices: &[u32]) -> Surface {
        let corner = |index: u32| Vec3::from_array(self.positions[index as usize]);
        let triangles = indices.as_chunks::<3>().0.iter();
        Surface::new(triangles.map(|t| t.map(corner)).collect())
    }
}

/// The triangles of one or more identical primitives.
#[derive(Debug)]
struct Geometry {
    /// `(mesh, primitive)` pairs that share this geometry.
    uses: Vec<(usize, usize)>,
    /// How often the scene draws it.
    drawn: u64,
    /// Largest scale it is drawn at.
    scale: f64,
    /// Diagonal of its own bounds, before scaling.
    size: f64,
    /// The shape at rest and with its largest morph targets applied.
    poses: Vec<Pose>,
    streams: Vec<Stream>,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    /// Interleaved values the simplifier keeps close, with their weights.
    values: Vec<f32>,
    weights: Vec<f32>,
    flags: Vec<VertexFlags>,
    /// Vertices that hold the form of small round details.
    anchors: Vec<u32>,
    /// Whether it has texture coordinates or colours.
    pictured: bool,
    /// The number of the connected piece each vertex belongs to.
    pieces: Vec<u32>,
    /// One vertex of each piece.
    of_piece: Vec<u32>,
}

/// Triangles are only evened out below this share of the original ones.
const EVEN_SHARE: f64 = 0.2;

/// A mesh with this many triangles left has small ones anyway.
const EVEN_TRIANGLES: f64 = 5000.0;

/// How far simplification may go.
#[derive(Clone, Copy)]
struct Freedom {
    /// Small round details may lose their form.
    details: bool,
    /// Small separate pieces may go.
    pieces: bool,
    /// The share of the original's triangles that is wanted.
    share: f64,
}

/// One level of detail of the whole file.
#[derive(Debug, Clone, Default)]
pub struct Level {
    /// Triangles the scene draws at this level.
    pub triangles: u64,
    /// The largest distance of a mesh to its original, in metres.
    pub deviation: f64,
    /// The same as a share of the mesh's own size.
    pub deviation_share: f64,
    /// Triangles on thin parts that lie on the other side, though they were
    /// apart.
    pub touching: usize,
    /// Triangles that keep thin parts apart, beyond those asked for.
    pub extra: u64,
    /// Indices per geometry.
    indices: Vec<Vec<u32>>,
}

/// Every triangle primitive of a file.
#[derive(Debug)]
pub struct Geometries {
    list: Vec<Geometry>,
}

/// How far simplification may go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    /// Triangles to reach, as the scene draws them.
    pub triangles: u64,
    /// Largest distance of a mesh to its original, as a share of the mesh's
    /// own size.
    pub max_deviation: f64,
}

impl Target {
    /// Whether a number of triangles is as small as asked; a few more are
    /// rounding.
    pub fn is_reached(&self, triangles: u64) -> bool {
        triangles as f64 <= self.triangles as f64 * 1.02 + 2.0
    }
}

impl Geometries {
    /// Reads all triangle primitives and welds equal vertices. Points and
    /// lines are left alone.
    pub fn new(asset: &Asset, scene: &Scene) -> Result<Self> {
        let doc = &asset.document;
        let mut drawn: BTreeMap<usize, (u64, f64)> = BTreeMap::new();
        for draw in &scene.draws {
            let scale = match doc.nodes[draw.node].skin {
                // A skinned mesh follows its joints, not its node.
                Some(skin) => scene
                    .joints(asset, skin.get())?
                    .iter()
                    .map(largest_scale)
                    .fold(0.0, f64::max),
                None => largest_scale(&draw.world),
            };
            let entry = drawn.entry(draw.mesh).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 = entry.1.max(scale);
        }

        // Parts can share vertices, so together they can be far larger than
        // the file.
        let mut room = asset.limits.max_decoded_bytes.saturating_mul(2);
        let mut list: Vec<Geometry> = Vec::new();
        let mut known: HashMap<Vec<u8>, usize> = HashMap::new();
        for (m, mesh) in doc.meshes.iter().enumerate() {
            let (copies, scale) = drawn.get(&m).copied().unwrap_or((0, 0.0));
            for (p, primitive) in mesh.primitives.iter().enumerate() {
                if !primitive.attributes.contains_key("POSITION") {
                    continue;
                }
                let key = serde_json::to_vec(&(
                    &primitive.attributes,
                    &primitive.targets,
                    primitive.indices,
                    primitive.mode,
                ))?;
                if let Some(index) = known.get(&key) {
                    let geometry = &mut list[*index];
                    geometry.uses.push((m, p));
                    geometry.drawn += copies;
                    geometry.scale = geometry.scale.max(scale);
                    continue;
                }
                let Some(indices) = asset.read_triangles(primitive)? else {
                    continue;
                };
                if indices.is_empty() {
                    continue;
                }
                known.insert(key, list.len());
                let mut geometry = read(asset, primitive, indices)?;
                room = room
                    .checked_sub(geometry.bytes())
                    .ok_or_else(|| fail!("the meshes are too large to work on together"))?;
                geometry.uses.push((m, p));
                (geometry.drawn, geometry.scale) = (copies, scale);
                list.push(geometry);
            }
        }
        let mut geometries = Self { list };
        geometries.lock_seams(asset);
        Ok(geometries)
    }

    /// Keeps vertices that touch another primitive of the same mesh or skin,
    /// so that no gap opens between materials or body parts.
    fn lock_seams(&mut self, asset: &Asset) {
        let doc = &asset.document;
        let mut skins: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for node in &doc.nodes {
            if let (Some(mesh), Some(skin)) = (node.mesh, node.skin) {
                skins.entry(mesh.get()).or_default().insert(skin.get());
            }
        }
        // One geometry can be part of several meshes, with other neighbours
        // in each.
        let groups = |geometry: &Geometry| {
            let mut groups: BTreeSet<(bool, usize)> = BTreeSet::new();
            for (mesh, _) in &geometry.uses {
                groups.insert((false, *mesh));
                groups.extend(skins.get(mesh).into_iter().flatten().map(|s| (true, *s)));
            }
            groups
        };
        type Place = ((bool, usize), [u32; 3]);
        let mut owners: HashMap<Place, (usize, bool)> = HashMap::new();
        let bits = |p: &[f32; 3]| p.map(|v| (v + 0.0).to_bits());
        for (g, geometry) in self.list.iter().enumerate() {
            // Primitives often share one list of vertices; only those with
            // triangles in both touch.
            for group in groups(geometry) {
                for index in &geometry.indices {
                    owners
                        .entry((group, bits(&geometry.positions[*index as usize])))
                        .and_modify(|(owner, shared)| *shared |= *owner != g)
                        .or_insert((g, false));
                }
            }
        }
        for geometry in &mut self.list {
            let groups = groups(geometry);
            for (position, flags) in geometry.positions.iter().zip(&mut geometry.flags) {
                let shared = |group: &(bool, usize)| owners.get(&(*group, bits(position)));
                if groups.iter().filter_map(shared).any(|owner| owner.1) {
                    *flags |= VertexFlags::LOCK;
                }
            }
        }
    }

    /// Triangles drawn, or stored when the scene draws nothing.
    pub fn triangles(&self) -> u64 {
        let full: Vec<usize> = self.list.iter().map(|g| g.indices.len()).collect();
        self.total(&full)
    }

    fn total(&self, lengths: &[usize]) -> u64 {
        let unused = self.list.iter().all(|geometry| geometry.drawn == 0);
        self.list
            .iter()
            .zip(lengths)
            .map(|(g, length)| (*length as u64 / 3) * if unused { 1 } else { g.drawn })
            .sum()
    }

    /// The meshes as they are.
    pub fn full(&self) -> Level {
        Level {
            triangles: self.triangles(),
            deviation: 0.0,
            deviation_share: 0.0,
            touching: 0,
            extra: 0,
            indices: self.list.iter().map(|g| g.indices.clone()).collect(),
        }
    }

    /// Simplifies `from` until the file has as many triangles as asked, or
    /// every mesh is as far from its original as allowed. The result only
    /// uses vertices of `from`.
    ///
    /// The simplifier estimates its error from the slopes it changes and
    /// misses thin parts that get shorter. So distances are measured, and the
    /// limit of the estimate is searched for each mesh that is off too far.
    fn reduce_all(&self, from: &Level, target: Target) -> Result<Level> {
        if from.triangles <= target.triangles {
            return Ok(from.clone());
        }
        let limit = target.max_deviation;
        let mut best = self.each(|index, geometry| {
            let indices = from.indices[index].clone();
            let share = geometry.deviation(&indices);
            Ok((indices, share))
        })?;
        let lengths = |parts: &[(Vec<u32>, f64)]| -> Vec<usize> {
            parts.iter().map(|part| part.0.len()).collect()
        };
        for freedom in self.freedoms(target) {
            let mut caps: Vec<f64> = self.list.iter().map(|g| g.world_size() * limit).collect();
            let mut ranges = vec![(0.0f64, f64::INFINITY); self.list.len()];
            for _ in 0..6 {
                let results = self.simplify(from, target.triangles, &caps, freedom)?;
                let shares =
                    self.each(|index, geometry| Ok(geometry.deviation(&results[index].0)))?;
                let mut parts = Vec::with_capacity(results.len());
                let mut searching = false;
                for (index, (indices, estimate)) in results.into_iter().enumerate() {
                    let share = shares[index];
                    let (low, high) = &mut ranges[index];
                    if share <= limit {
                        *low = caps[index];
                        if indices.len() < best[index].0.len() {
                            best[index] = (indices.clone(), share);
                        }
                        parts.push((indices, share));
                    } else {
                        *high = estimate.min(caps[index]);
                        parts.push(best[index].clone());
                    }
                    if !high.is_finite() {
                        continue;
                    }
                    if *high <= *low * 1.1 {
                        caps[index] = *low;
                        continue;
                    }
                    caps[index] = if *low > 0.0 {
                        (*low * *high).sqrt()
                    } else {
                        *high * (limit / share).clamp(0.1, 0.9)
                    };
                    searching = true;
                }
                if target.is_reached(self.total(&lengths(&parts))) {
                    return Ok(self.level(parts));
                }
                if !searching {
                    break;
                }
            }
        }
        Ok(self.level(best))
    }

    /// What simplification tries one after the other. Small round details keep
    /// their form, and small separate pieces, such as lamps and screws, only
    /// go when the triangles cannot be saved elsewhere.
    fn freedoms(&self, target: Target) -> Vec<Freedom> {
        // Every anchor takes about two triangles.
        let anchors: Vec<usize> = self.list.iter().map(|g| g.anchors.len() * 3).collect();
        let anchors = self.total(&anchors);
        let keep_details = anchors > 0 && anchors <= target.triangles / 8;
        let steps = [(false, false), (true, false), (true, true)];
        let steps = steps.into_iter().skip(usize::from(!keep_details));
        let freedom = |(details, pieces)| Freedom {
            details,
            pieces,
            share: target.triangles as f64 / self.triangles().max(1) as f64,
        };
        steps.map(freedom).collect()
    }

    /// Simplifies all meshes with one error limit, so that detail goes where
    /// it is seen and not the same share to each. `caps` limits each mesh, in
    /// world units. Returns indices and estimated errors.
    fn simplify(
        &self,
        from: &Level,
        triangles: u64,
        caps: &[f64],
        freedom: Freedom,
    ) -> Result<Vec<(Vec<u32>, f64)>> {
        let run = |index: usize, count: usize, error: f64| {
            let error = error.min(caps[index]);
            let (indices, geometry) = (&from.indices[index], &self.list[index]);
            geometry.simplify(indices, &geometry.flags, count, error, freedom)
        };
        let count = |results: &[(Vec<u32>, f64)]| {
            self.total(&results.iter().map(|r| r.0.len()).collect::<Vec<_>>())
        };
        if let [geometry] = self.list.as_slice() {
            let copies = geometry.drawn.max(1);
            return Ok(vec![run(0, (triangles / copies) as usize * 3, f64::MAX)?]);
        }
        // Find the error at which the total fits.
        let most = caps.iter().copied().fold(0.0, f64::max).max(1e-30).ln();
        let results = self.each(|index, _| run(index, 0, f64::MAX))?;
        if count(&results) >= triangles {
            // Even the largest error leaves as many or more.
            return Ok(results);
        }
        let (mut low, mut high) = (most - 14.0, most);
        let mut fitting = (f64::MAX, results);
        for _ in 0..11 {
            let middle = (low + high) / 2.0;
            let results = self.each(|index, _| run(index, 0, middle.exp()))?;
            let total = count(&results);
            if total <= triangles {
                high = middle;
                fitting = (middle.exp(), results);
                if total as f64 >= triangles as f64 * 0.98 {
                    break;
                }
            } else {
                low = middle;
            }
        }
        // Give the triangles that are left to spare back in proportion.
        let (error, results) = fitting;
        let total = count(&results);
        if total >= triangles || total == 0 {
            return Ok(results);
        }
        let share = triangles as f64 / total as f64;
        self.each(|index, _| {
            let count = (results[index].0.len() as f64 / 3.0 * share) as usize * 3;
            run(index, count, error)
        })
    }

    /// Puts indices and their measured deviations together.
    fn level(&self, parts: Vec<(Vec<u32>, f64)>) -> Level {
        let lengths: Vec<usize> = parts.iter().map(|part| part.0.len()).collect();
        let shares = parts.iter().map(|part| part.1);
        let metres = self.list.iter().zip(&parts);
        let metres = metres.map(|(geometry, part)| geometry.world_size() * part.1);
        Level {
            triangles: self.total(&lengths),
            deviation: metres.fold(0.0, f64::max),
            deviation_share: shares.fold(0.0, f64::max),
            touching: 0,
            extra: 0,
            indices: parts.into_iter().map(|part| part.0).collect(),
        }
    }

    /// Runs `work` for every geometry on several threads, largest first.
    fn each<T: Send>(&self, work: impl Fn(usize, &Geometry) -> Result<T> + Sync) -> Result<Vec<T>> {
        let mut order: Vec<usize> = (0..self.list.len()).collect();
        order.sort_by_key(|index| std::cmp::Reverse(self.list[*index].indices.len()));
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(order.len()));
        std::thread::scope(|scope| {
            for _ in 0..threads().min(order.len()) {
                scope.spawn(|| {
                    while let Some(index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let result = work(*index, &self.list[*index]);
                        if let Ok(mut results) = results.lock() {
                            results.push((*index, result));
                        }
                    }
                });
            }
        });
        let mut results = results
            .into_inner()
            .map_err(|_| fail!("a worker thread failed"))?;
        results.sort_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    }

    /// Writes the levels into the asset: the first replaces the meshes, and
    /// the others share its vertices. Returns, per further level, the index
    /// accessor of each `(mesh, primitive)`.
    pub fn write(&self, asset: &mut Asset, levels: &[Level]) -> Result<Vec<LevelIndices>> {
        let Some(first) = levels.first() else {
            return Ok(Vec::new());
        };
        let prepared = self.each(|index, geometry| {
            let more: Vec<&[u32]> = levels[1..]
                .iter()
                .map(|level| level.indices[index].as_slice())
                .collect();
            geometry.reorder(&first.indices[index], &more)
        })?;
        let mut further = vec![LevelIndices::new(); levels.len() - 1];
        for (geometry, (streams, lists)) in self.list.iter().zip(prepared) {
            let mut attributes = Attributes::new();
            let mut targets: Vec<Attributes> = Vec::new();
            // Streams with equal content are stored once.
            let mut stored: HashMap<(Format, Vec<u8>), Index<gltf_kit::Accessor>> = HashMap::new();
            for stream in streams {
                let bounds = matches!(&stream.slot,
                    Slot::Attribute(name) | Slot::Target(_, name) if name == "POSITION");
                let key = (stream.format, stream.data);
                let accessor = match stored.get(&key) {
                    Some(accessor) => *accessor,
                    None => {
                        let accessor =
                            asset.add_accessor(key.0, &key.1, Some(ARRAY_BUFFER), bounds)?;
                        stored.insert(key, accessor);
                        accessor
                    }
                };
                if bounds && asset.document[accessor].min.is_empty() {
                    asset.update_bounds(accessor)?;
                }
                match stream.slot {
                    Slot::Attribute(name) => {
                        attributes.insert(name, accessor);
                    }
                    Slot::Target(target, name) => {
                        targets.resize_with(targets.len().max(target + 1), Attributes::new);
                        targets[target].insert(name, accessor);
                    }
                }
            }
            let mut lists = lists.into_iter();
            let Some(list) = lists.next() else { continue };
            let indices = asset.add_indices(&list)?;
            let further_indices = lists
                .map(|list| asset.add_indices(&list))
                .collect::<Result<Vec<_>, _>>()?;
            for (mesh, primitive) in &geometry.uses {
                let primitive = &mut asset.document.meshes[*mesh].primitives[*primitive];
                let count = primitive.targets.len();
                primitive.attributes = attributes.clone();
                primitive.targets = targets.clone();
                primitive.targets.resize_with(count, Attributes::new);
                primitive.indices = Some(indices);
                primitive.mode = None;
                // These describe the triangles that were there before.
                primitive
                    .extensions
                    .shift_remove("CESIUM_primitive_outline");
                primitive.extensions.shift_remove("EXT_mesh_manifold");
            }
            for (level, indices) in further.iter_mut().zip(further_indices) {
                for place in &geometry.uses {
                    level.insert(*place, indices);
                }
            }
        }
        Ok(further)
    }
}

/// The index accessor of a level per `(mesh, primitive)`.
pub type LevelIndices = BTreeMap<(usize, usize), Index<gltf_kit::Accessor>>;

type Reordered = (Vec<Stream>, Vec<Vec<u32>>);

impl Geometry {
    /// Bytes of its vertices and indices.
    fn bytes(&self) -> usize {
        let vertices: usize = self.streams.iter().map(|stream| stream.data.len()).sum();
        vertices + self.indices.len() * size_of::<u32>()
    }

    /// Diagonal of its bounds as drawn.
    fn world_size(&self) -> f64 {
        self.size * if self.scale > 0.0 { self.scale } else { 1.0 }
    }

    /// The largest distance between the original and other triangles of the
    /// same vertices, as a share of the size.
    fn deviation(&self, indices: &[u32]) -> f64 {
        if indices.len() == self.indices.len() || self.size <= 0.0 {
            return 0.0;
        }
        let count = (self.indices.len() + 300).min(30_000);
        // The points that are measured can miss a small piece altogether.
        let gone = self.gone(indices);
        let distances = self.poses.iter().map(|pose| {
            let original = pose.surface.get_or_init(|| pose.surface(&self.indices));
            let other = pose.surface(indices);
            let distance = original.separation(&other, count);
            let distance = distance.map_or(0.0, |(largest, _)| largest);
            let point = |vertex: &u32| Vec3::from_array(pose.positions[*vertex as usize]);
            let points: Vec<Vec3> = gone.iter().map(point).collect();
            let all = other.distances(&points).into_iter();
            f64::from(all.filter(|d| d.is_finite()).fold(distance, f32::max))
        });
        distances.fold(0.0, f64::max) / self.size
    }

    /// Simplifies to `count` indices or until `error` in world units.
    fn simplify(
        &self,
        indices: &[u32],
        flags: &[VertexFlags],
        count: usize,
        error: f64,
        freedom: Freedom,
    ) -> Result<(Vec<u32>, f64)> {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let mut workspace = Workspace::default();
        let mut flags = Cow::Borrowed(flags);
        if !freedom.details && !self.anchors.is_empty() {
            for vertex in &self.anchors {
                flags.to_mut()[*vertex as usize] |= VertexFlags::LOCK;
            }
        }
        let mut run = |count: usize, error: f64, options: SimplifyOptions| {
            mesh::simplify_with_attributes(
                indices,
                mesh::Positions::from_packed(&self.positions),
                self.attributes()?,
                &self.weights,
                Some(&flags),
                SimplifySettings {
                    target_index_count: count.min(indices.len()),
                    target_error: (error / scale).min(1e30) as f32,
                    options: options | SimplifyOptions::ERROR_ABSOLUTE,
                },
                &mut workspace,
            )
        };
        let mut options = SimplifyOptions::PERMISSIVE;
        let even = self.even(freedom.share);
        options |= even;
        if freedom.pieces {
            options |= SimplifyOptions::PRUNE;
        }
        let mut result = run(count, error, options)?;
        // Even triangles come at the price of small pieces, whose triangles
        // are the smallest.
        let gone = self.gone(&result.indices).len();
        let evened = even != SimplifyOptions::EMPTY && !freedom.pieces;
        if evened && gone > self.gone(indices).len() {
            let plain = run(count, error, SimplifyOptions::PERMISSIVE)?;
            if self.gone(&plain.indices).len() < gone {
                result = plain;
            }
        }
        if !result.indices.is_empty() {
            return Ok((result.indices, f64::from(result.error) * scale));
        }
        // A small part must not vanish: keep a coarse shape of it.
        let coarse = run(12 * 3, f64::MAX, SimplifyOptions::PERMISSIVE)?;
        if !coarse.indices.is_empty() {
            return Ok((coarse.indices, f64::from(coarse.error) * scale));
        }
        Ok((indices[..3].to_vec(), f64::MAX))
    }

    /// Asks for triangles of even size where pictures would shift on uneven
    /// ones: when `share` leaves few and large triangles. Elsewhere the shape
    /// would only get less exact.
    fn even(&self, share: f64) -> SimplifyOptions {
        let left = (self.indices.len() / 3) as f64 * share;
        if self.pictured && share < EVEN_SHARE && left < EVEN_TRIANGLES {
            SimplifyOptions::REGULARIZE
        } else {
            SimplifyOptions::EMPTY
        }
    }

    /// A vertex of each separate piece that has none of these triangles.
    fn gone(&self, indices: &[u32]) -> Vec<u32> {
        let mut here = vec![false; self.of_piece.len()];
        for index in indices {
            here[self.pieces[*index as usize] as usize] = true;
        }
        let pieces = self.of_piece.iter().zip(here);
        let gone = pieces.filter(|(_, here)| !here);
        gone.map(|(vertex, _)| *vertex).collect()
    }

    fn attributes(&self) -> Result<mesh::Attributes<'_>, mesh::Error> {
        let components = self.weights.len();
        mesh::Attributes::from_interleaved(
            &self.values,
            self.positions.len(),
            components,
            components,
            0,
        )
    }

    /// Orders triangles for the vertex cache and vertices by first use, and
    /// drops the vertices `first` does not use.
    fn reorder(&self, first: &[u32], more: &[&[u32]]) -> Result<Reordered> {
        let mut workspace = Workspace::default();
        let count = self.positions.len();
        let positions = mesh::Positions::from_packed(&self.positions);
        let first = mesh::optimize_vertex_cache(first, count, &mut workspace)?;
        let first = mesh::optimize_overdraw(&first, positions, 1.05, &mut workspace)?;
        let mut order: Vec<u32> = vec![u32::MAX; count];
        let mut used: Vec<u32> = Vec::new();
        let mut renumber = |indices: &[u32]| -> Vec<u32> {
            indices
                .iter()
                .map(|index| {
                    let slot = &mut order[*index as usize];
                    if *slot == u32::MAX {
                        *slot = used.len() as u32;
                        used.push(*index);
                    }
                    *slot
                })
                .collect()
        };
        let mut lists = vec![renumber(&first)];
        for list in more {
            let list = mesh::optimize_vertex_cache(list, count, &mut workspace)?;
            lists.push(renumber(&list));
        }
        let streams = self
            .streams
            .iter()
            .map(|stream| {
                let size = stream.format.size();
                let mut data = Vec::with_capacity(used.len() * size);
                for vertex in &used {
                    let start = *vertex as usize * size;
                    data.extend_from_slice(&stream.data[start..start + size]);
                }
                Stream {
                    slot: stream.slot.clone(),
                    format: stream.format,
                    data,
                }
            })
            .collect();
        Ok((streams, lists))
    }
}

/// Reads a primitive, welds equal vertices and prepares simplification.
fn read(asset: &Asset, primitive: &Primitive, mut indices: Vec<u32>) -> Result<Geometry> {
    let mut slots: Vec<(Slot, Index<gltf_kit::Accessor>)> = primitive
        .attributes
        .iter()
        .map(|(name, accessor)| (Slot::Attribute(name.clone()), *accessor))
        .collect();
    for (target, attributes) in primitive.targets.iter().enumerate() {
        slots.extend(
            attributes
                .iter()
                .map(|(name, accessor)| (Slot::Target(target, name.clone()), *accessor)),
        );
    }
    let position = primitive.attributes["POSITION"];
    let count = asset.document.get(position)?.count as usize;
    if let Some(index) = indices.iter().find(|index| **index as usize >= count) {
        return Err(fail!("a mesh uses vertex {index} of {count}"));
    }
    // Parts of a mesh often share one long list of vertices; each reads its own.
    let mut own = indices.clone();
    own.sort_unstable();
    own.dedup();
    if own.len() < count {
        for index in &mut indices {
            *index = own.partition_point(|vertex| vertex < index) as u32;
        }
    }
    let mut streams = Vec::with_capacity(slots.len());
    for (slot, accessor) in slots {
        let format = asset.format(accessor)?;
        let data = asset.packed(accessor)?;
        if data.len() != count * format.size() {
            return Err(fail!("the attributes of a mesh have different counts"));
        }
        let data = pick(&data, format.size(), &own);
        streams.push(Stream { slot, format, data });
    }
    let count = own.len();

    // Weld vertices that are equal in every stream.
    let record: usize = streams.iter().map(|stream| stream.format.size()).sum();
    let mut records = vec![0; record * count];
    let mut offset = 0;
    for stream in &streams {
        let size = stream.format.size();
        for (vertex, element) in stream.data.chunks_exact(size).enumerate() {
            let start = vertex * record + offset;
            records[start..start + size].copy_from_slice(element);
        }
        offset += size;
    }
    let mut first: HashMap<&[u8], u32> = HashMap::with_capacity(count.min(indices.len()));
    for index in &mut indices {
        let start = *index as usize * record;
        *index = *first
            .entry(&records[start..start + record])
            .or_insert(*index);
    }

    // Triangles without area hide the topology from the simplifier.
    let positions = pick(&asset.read_vectors::<3>(position)?, 1, &own);
    if positions.iter().flatten().any(|value| !value.is_finite()) {
        return Err(fail!("a mesh has positions that are not finite"));
    }
    let same = |a: u32, b: u32| positions[a as usize] == positions[b as usize];
    let solid: Vec<u32> = indices
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|t| !same(t[0], t[1]) && !same(t[1], t[2]) && !same(t[2], t[0]))
        .flatten()
        .copied()
        .collect();
    if !solid.is_empty() {
        indices = solid;
    }

    let used = indices
        .iter()
        .map(|index| Vec3::from_array(positions[*index as usize]));
    let size = crate::scene::bounds(used).map_or(0.0, |(low, high)| f64::from(low.distance(high)));
    let (values, weights) = attribute_values(asset, primitive, &positions, &own)?;
    let (flags, anchors) = seams(asset, primitive, &positions, &indices, &own)?;
    let mut used = indices.clone();
    used.sort_unstable();
    used.dedup();
    let mut places = vec![0; count];
    for (place, vertex) in used.iter().enumerate() {
        places[*vertex as usize] = place as u32;
    }
    for index in &mut indices {
        *index = places[*index as usize];
    }
    for stream in &mut streams {
        stream.data = pick(&stream.data, stream.format.size(), &used);
    }
    let positions = pick(&positions, 1, &used);
    let values = pick(&values, weights.len(), &used);
    let flags = pick(&flags, 1, &used);
    let anchors = anchors.iter().map(|v| places[*v as usize]).collect();
    let mut first: HashMap<[u32; 3], u32> = HashMap::new();
    let points = positions.iter().zip(0..);
    let points = points.map(|(p, vertex)| {
        // Adding zero makes -0 and 0 the same.
        *first
            .entry(p.map(|v| (v + 0.0).to_bits()))
            .or_insert(vertex)
    });
    let points: Vec<u32> = points.collect();
    let corner = |index: u32| points[index as usize];
    let triangles = indices.as_chunks::<3>().0.iter().map(|t| t.map(corner));
    let labels = pieces(points.len(), triangles);
    let mut of_piece = Vec::new();
    let mut numbers: HashMap<u32, u32> = HashMap::new();
    let pieces = points.iter().zip(0..).map(|(point, vertex)| {
        *numbers.entry(labels[*point as usize]).or_insert_with(|| {
            of_piece.push(vertex);
            of_piece.len() as u32 - 1
        })
    });
    let pieces = pieces.collect();

    let mut poses = vec![Pose::new(positions.clone())];
    for (deltas, _) in morphs(asset, primitive, &own)?.into_iter().take(4) {
        let deltas = pick(deltas.as_chunks::<3>().0, 1, &used);
        let moved = positions.iter().zip(&deltas);
        let moved = moved.map(|(p, d)| [p[0] + d[0], p[1] + d[1], p[2] + d[2]]);
        poses.push(Pose::new(moved.collect()));
    }
    Ok(Geometry {
        uses: Vec::new(),
        drawn: 0,
        scale: 1.0,
        size,
        poses,
        streams,
        positions,
        indices,
        values,
        weights,
        flags,
        anchors,
        pictured: ["TEXCOORD_0", "COLOR_0"]
            .iter()
            .any(|name| primitive.attributes.contains_key(*name)),
        pieces,
        of_piece,
    })
}

/// The values of some vertices that have `size` values each.
fn pick<T: Copy>(values: &[T], size: usize, vertices: &[u32]) -> Vec<T> {
    let mut picked = Vec::with_capacity(vertices.len() * size);
    for vertex in vertices {
        picked.extend_from_slice(&values[*vertex as usize * size..][..size]);
    }
    picked
}

/// The offsets of each morph target that moves something, largest first, for
/// the listed vertices.
fn morphs(asset: &Asset, primitive: &Primitive, own: &[u32]) -> Result<Vec<(Vec<f32>, f32)>> {
    let mut morphs: Vec<(Vec<f32>, f32)> = Vec::new();
    for target in &primitive.targets {
        if let Some(accessor) = target.get("POSITION") {
            let deltas = pick(&asset.read_vectors::<3>(*accessor)?, 1, own).into_flattened();
            let largest = deltas.iter().fold(0.0, |most: f32, v| most.max(v.abs()));
            if largest > 0.0 {
                morphs.push((deltas, largest));
            }
        }
    }
    morphs.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(morphs)
}

/// Normals, colours, texture coordinates and the largest morph targets as
/// the simplifier weighs them against a position error of the mesh's size,
/// for the listed vertices, which are at `positions`.
fn attribute_values(
    asset: &Asset,
    primitive: &Primitive,
    positions: &[[f32; 3]],
    own: &[u32],
) -> Result<(Vec<f32>, Vec<f32>)> {
    /// The most the simplifier takes.
    const MOST: usize = 32;
    let count = positions.len();
    let extent = |values: &[f32], components: usize| {
        (0..components)
            .map(|component| {
                let of = values.iter().skip(component).step_by(components);
                let (low, high) = of.fold((f32::MAX, f32::MIN), |(low, high), v| {
                    (low.min(*v), high.max(*v))
                });
                high - low
            })
            .fold(0.0, f32::max)
    };
    let mut parts: Vec<(Vec<f32>, usize, f32)> = Vec::new();
    let floats = |name: &str| -> Result<Option<(Vec<f32>, usize)>> {
        let Some(accessor) = primitive.attributes.get(name) else {
            return Ok(None);
        };
        let components = asset.format(*accessor)?.element.components();
        let values = pick(&asset.read_floats(*accessor)?, components, own);
        Ok(Some((values, components)))
    };
    if let Some((normals, components)) = floats("NORMAL")? {
        parts.push((normals, components, 0.5));
    }
    if let Some((colors, components)) = floats("COLOR_0")? {
        parts.push((colors, components, 0.5));
    }
    if let Some((coordinates, components)) = floats("TEXCOORD_0")? {
        // Tiled coordinates span many units over the same surface.
        let weight = 0.5 / extent(&coordinates, components).max(1.0);
        parts.push((coordinates, components, weight));
    }
    let size = extent(positions.as_flattened(), 3);
    if size > 0.0 {
        let morphs = morphs(asset, primitive, own)?.into_iter();
        parts.extend(morphs.map(|(deltas, _)| (deltas, 3, 1.0 / size)));
    }

    let mut weights = Vec::new();
    let mut kept = Vec::new();
    for (values, components, weight) in parts {
        if weights.len() + components <= MOST && values.iter().all(|v| v.is_finite()) {
            weights.resize(weights.len() + components, weight);
            kept.push((values, components));
        }
    }
    let mut interleaved = Vec::with_capacity(count * weights.len());
    for vertex in 0..count {
        for (values, components) in &kept {
            interleaved.extend_from_slice(&values[vertex * components..(vertex + 1) * components]);
        }
    }
    Ok((interleaved, weights))
}

/// Protects the places where texture coordinates or colours are cut, and finds
/// the anchors of the small details between them. Edges that are hard only in
/// their normals may still collapse.
fn seams(
    asset: &Asset,
    primitive: &Primitive,
    positions: &[[f32; 3]],
    indices: &[u32],
    own: &[u32],
) -> Result<(Vec<VertexFlags>, Vec<u32>)> {
    let mut cuts: Vec<(Vec<u8>, usize)> = Vec::new();
    for (name, accessor) in &primitive.attributes {
        if name.starts_with("TEXCOORD_") || name.starts_with("COLOR_") {
            let size = asset.format(*accessor)?.size();
            cuts.push((pick(&asset.packed(*accessor)?, size, own), size));
        }
    }
    let mut flags = vec![VertexFlags::EMPTY; positions.len()];
    if cuts.is_empty() {
        return Ok((flags, Vec::new()));
    }
    let cut = |a: u32, b: u32| {
        let of = |v: u32, size: usize| v as usize * size..(v as usize + 1) * size;
        cuts.iter()
            .any(|(data, size)| data[of(a, *size)] != data[of(b, *size)])
    };
    let mut first: HashMap<[u32; 3], u32> = HashMap::new();
    let mut seams: Vec<u32> = Vec::new();
    for index in indices {
        let place = positions[*index as usize].map(|v| (v + 0.0).to_bits());
        let known = *first.entry(place).or_insert(*index);
        if known != *index && cut(known, *index) {
            seams.extend([known, *index]);
        }
    }
    for vertex in &seams {
        flags[*vertex as usize] |= VertexFlags::PROTECT;
    }
    if seams.is_empty() {
        return Ok((flags, Vec::new()));
    }
    // One number for the vertices of a place that are not cut apart.
    let mut places: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut joined = Vec::with_capacity(indices.len());
    for index in indices {
        let vertex = *index as usize;
        let place = positions[vertex]
            .iter()
            .flat_map(|v| (v + 0.0).to_le_bytes());
        let mut key: Vec<u8> = place.collect();
        for (data, size) in &cuts {
            key.extend(&data[vertex * size..(vertex + 1) * size]);
        }
        joined.push(*places.entry(key).or_insert(*index));
    }
    let anchors = anchors(positions, joined.as_chunks::<3>().0);
    Ok((flags, anchors))
}

/// Eight points on the outline of every round detail: an area that is cut out
/// of the texture, such as the lens of a lamp. Without them it would lose its
/// form long before the shape around it changes.
fn anchors(positions: &[[f32; 3]], triangles: &[[u32; 3]]) -> Vec<u32> {
    const POINTS: usize = 8;
    /// The area as a share of a circle with the same outline: 0.79 for a
    /// square, 0.95 for eight corners.
    const ROUND: f32 = 0.88;
    let place = |v: u32| Vec3::from_array(positions[v as usize]);
    let labels = pieces(positions.len(), triangles.iter().copied());
    let mut edges: HashMap<(u32, u32), bool> = HashMap::new();
    let mut areas: HashMap<u32, f32> = HashMap::new();
    for triangle in triangles {
        let [a, b, c] = *triangle;
        let area = (place(b) - place(a)).cross(place(c) - place(a)).length() / 2.0;
        *areas.entry(labels[a as usize]).or_default() += area;
        for edge in [(a, b), (b, c), (c, a)] {
            edges.insert(edge, true);
        }
    }
    // The outline: edges with a triangle on one side only.
    let mut next: BTreeMap<u32, u32> = BTreeMap::new();
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for (a, b) in edges.keys() {
        if !edges.contains_key(&(*b, *a)) {
            next.insert(*a, *b);
            *counts.entry(labels[*a as usize]).or_default() += 1;
        }
    }
    let mut result = Vec::new();
    let mut done: HashSet<u32> = HashSet::new();
    for start in next.keys() {
        let label = labels[*start as usize];
        if !done.insert(label) {
            continue;
        }
        let mut outline = vec![*start];
        while let Some(point) = outline.last().and_then(|last| next.get(last)) {
            if point == start || outline.len() > counts[&label] {
                break;
            }
            outline.push(*point);
        }
        // Areas with holes, and those whose outline touches itself.
        if outline.len() != counts[&label] || outline.len() < POINTS {
            continue;
        }
        let mut lengths = vec![0.0f32];
        for (index, point) in outline.iter().enumerate() {
            let after = outline[(index + 1) % outline.len()];
            lengths.push(lengths[index] + place(*point).distance(place(after)));
        }
        let around = lengths[outline.len()];
        let round = 4.0 * std::f32::consts::PI * areas[&label] / (around * around);
        if round.is_nan() || round < ROUND {
            continue;
        }
        for step in 0..POINTS {
            let at = around * step as f32 / POINTS as f32;
            let index = lengths.partition_point(|length| *length < at);
            result.push(outline[index.min(outline.len() - 1)]);
        }
    }
    result
}
