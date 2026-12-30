//! `repair`: closes and tidies surfaces.
//!
//! Triangles are compared by place, so that a texture seam or a hard edge,
//! where vertices lie on top of each other, is no gap. The primitives of a
//! mesh are looked at together: their materials meet there. A mesh with
//! nothing to repair is not touched.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;

use clap::Args;
use glam::{DVec2, DVec3, Vec3};
use gltf_kit::{Asset, Index, Material};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::commands::{notes, Access, Cost, Reading};
use crate::edit::{is_flat, mesh_scales, places, Opened, Part, Slot};
use crate::error::{fail, Result};
use crate::scene::{bounds, Scene};
use crate::stats::Stats;
use patch::Patch;
use tree::{around, Bounds, Tree};

mod patch;
mod tree;

/// Unless a number of edges is given, only holes narrower than this share of
/// the connected part they are in are filled.
const SMALL: f64 = 0.05;

/// The surface around such a hole faces the way the hole does at least this
/// much, as a mean cosine. At the end of a pipe or the mouth of a cup it is
/// 0, in a nozzle or a funnel more.
const FACING: f64 = 0.8;

/// From here on the surface around a hole is flat, within a tenth of a degree.
/// In such a surface a window looks like a gap, so only a single missing
/// triangle counts as one.
const LEVEL: f64 = 1.0 - 1e-6;

/// A border whose surface faces the other way this much is the rim of a sheet.
const RIM: f64 = -0.3;

/// Holes with more edges get points inside.
const FLAT: usize = 12;

/// Points of open edges this close are joined unless asked otherwise, as a
/// share of the mesh's size: the last digits of 32-bit coordinates.
const JOIN: f64 = 1e-6;

/// Options of `repair`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Repair {
    /// The model to read.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf with separate data, or .usdz.
    pub output: PathBuf,
    /// Fill all holes with up to this many edges; 0 fills none. Unless given,
    /// only gaps in a surface are filled that are narrower than a twentieth of
    /// the part they are in. What may be an opening, such as a window or the
    /// end of a pipe, stays open and is reported.
    #[arg(long, value_name = "EDGES")]
    #[serde(default)]
    pub max_hole: Option<usize>,
    /// Join points of open edges that are at most this far apart, in metres.
    /// A millionth of the mesh's size unless given; other points only join
    /// when they are at the same place.
    #[arg(long, value_name = "METRES")]
    #[serde(default)]
    pub join: Option<f64>,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `repair`.
#[derive(Debug, Clone, Serialize)]
pub struct Repaired {
    /// The file written.
    pub output: PathBuf,
    /// The input.
    pub before: Cost,
    /// The output.
    pub after: Cost,
    /// Open edges the scene draws, before.
    pub open_edges_before: u64,
    /// Open edges the scene draws, after.
    pub open_edges_after: u64,
    /// What was done.
    pub done: Done,
    /// What could not be repaired.
    pub left: Left,
    /// Remarks.
    pub notes: Vec<String>,
}

/// What `repair` did, counted once for each mesh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Done {
    /// Vertices that were equal to another one, or not used.
    pub vertices_removed: u64,
    /// Points of open edges that were moved onto their neighbour.
    pub points_joined: u64,
    /// Triangles without area that were removed.
    pub flat_removed: u64,
    /// Triangles removed because another one covers the same place.
    pub duplicates_removed: u64,
    /// Triangles that were turned around.
    pub triangles_turned: u64,
    /// Holes that were filled.
    pub holes_filled: u64,
    /// The distance between the farthest points of the widest of them, in
    /// metres.
    pub widest_filled: f64,
    /// Triangles that fill them.
    pub triangles_added: u64,
    /// Edges of more than two triangles that turned out to be parts touching
    /// each other, or that ended with the removal of a triangle.
    pub shared_edges_resolved: u64,
}

/// What `repair` found but left as it is, counted once for each mesh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Left {
    /// Holes with more edges than allowed or, when no number was given, those
    /// that may be openings.
    pub large_holes: u64,
    /// Edges of the largest of them; `--max-hole` with this number fills all.
    pub largest_hole: u64,
    /// The distance between its farthest points, in metres.
    pub largest_hole_width: f64,
    /// Borders where a sheet ends; closing them would double the sheet.
    pub borders: u64,
    /// Holes that could not be filled: a surface over them would cross the
    /// rest of the mesh, they are the two rims of a wall, they have no area, or
    /// they lie between materials whose vertices hold different things.
    pub odd_holes: u64,
    /// Edges of more than two triangles.
    pub shared_edges: u64,
    /// Parts whose triangles cannot agree on one side, like a Moebius strip.
    pub one_sided_parts: u64,
    /// Triangles without area that close the gap between their neighbours.
    pub flat_triangles: u64,
}

impl Repair {
    /// Repairs a model.
    pub fn run(&self, access: &Access) -> Result<Repaired> {
        if self
            .join
            .is_some_and(|join| !(join.is_finite() && join >= 0.0))
        {
            return Err(fail!("the distance to join points must be 0 or more"));
        }
        let mut opened = Opened::new(access, &self.reading, &self.input, &self.output)?;
        let open_edges_before = Stats::new(&opened.asset)?.open_edges;
        let (done, left) = repair(&mut opened.asset, self.max_hole, self.join)?;
        let open_edges_after = Stats::new(&opened.asset)?.open_edges;
        let (output, before, after, mut notes) = opened.save(access)?;
        if left.large_holes > 0 {
            notes.push(format!(
                "the largest hole left open has {0} edges and is {1:.3} m wide; \
                 use --max-hole {0} to fill it",
                left.largest_hole, left.largest_hole_width
            ));
        }
        Ok(Repaired {
            output,
            before,
            after,
            open_edges_before,
            open_edges_after,
            done,
            left,
            notes,
        })
    }
}

impl fmt::Display for Repaired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "wrote {}", self.output.display())?;
        let (a, b) = (&self.before, &self.after);
        writeln!(f, "triangles   {} -> {}", a.triangles, b.triangles)?;
        writeln!(f, "vertices    {} -> {}", a.vertices, b.vertices)?;
        let (from, to) = (self.open_edges_before, self.open_edges_after);
        writeln!(f, "open edges  {from} -> {to}")?;
        let (done, left) = (&self.done, &self.left);
        if *done == Done::default() {
            writeln!(f, "repaired    nothing, the model was not changed")?;
        }
        let holes = if done.holes_filled > 0 {
            format!("holes, the widest {:.4} m wide", done.widest_filled)
        } else {
            String::new()
        };
        let lines = [
            ("repaired", done.vertices_removed, "vertices without use"),
            ("repaired", done.points_joined, "points beside an open edge"),
            ("repaired", done.flat_removed, "triangles without area"),
            ("repaired", done.duplicates_removed, "doubled triangles"),
            ("repaired", done.triangles_turned, "turned triangles"),
            ("repaired", done.holes_filled, holes.as_str()),
            (
                "repaired",
                done.shared_edges_resolved,
                "edges of more than two triangles",
            ),
            ("left", left.large_holes, "holes left open"),
            ("left", left.borders, "borders of open sheets"),
            ("left", left.odd_holes, "holes that cannot be filled"),
            (
                "left",
                left.shared_edges,
                "edges of more than two triangles",
            ),
            (
                "left",
                left.one_sided_parts,
                "parts whose triangles cannot agree on a side",
            ),
            (
                "left",
                left.flat_triangles,
                "triangles without area that close a gap",
            ),
        ];
        for (label, count, what) in lines.into_iter().filter(|line| line.1 > 0) {
            writeln!(f, "{label:<11} {count} {what}")?;
        }
        notes(f, &self.notes)
    }
}

/// Repairs every mesh of an asset. `join` is in metres.
pub(crate) fn repair(
    asset: &mut Asset,
    max_hole: Option<usize>,
    join: Option<f64>,
) -> Result<(Done, Left)> {
    let scene = Scene::new(asset)?;
    let scales = mesh_scales(asset, &scene)?;
    let (mut done, mut left) = (Done::default(), Left::default());
    for (index, scale) in scales.into_iter().enumerate() {
        let Some(mut mesh) = Solid::read(asset, index)? else {
            continue;
        };
        let join = match join {
            Some(join) => join / scale,
            None => mesh.size() * JOIN,
        };
        mesh.join_open_edges(join);
        mesh.remove_flat();
        mesh.remove_duplicates();
        mesh.agree();
        mesh.fill_holes(max_hole);
        mesh.face_outwards();
        mesh.left.largest_hole_width *= scale;
        mesh.done.widest_filled *= scale;
        mesh.write(asset, index)?;
        add(&mut done, &mesh.done);
        add_left(&mut left, &mesh.left);
    }
    Ok((done, left))
}

fn add(sum: &mut Done, more: &Done) {
    sum.vertices_removed += more.vertices_removed;
    sum.points_joined += more.points_joined;
    sum.flat_removed += more.flat_removed;
    sum.duplicates_removed += more.duplicates_removed;
    sum.triangles_turned += more.triangles_turned;
    sum.holes_filled += more.holes_filled;
    sum.widest_filled = sum.widest_filled.max(more.widest_filled);
    sum.triangles_added += more.triangles_added;
    sum.shared_edges_resolved += more.shared_edges_resolved;
}

fn add_left(sum: &mut Left, more: &Left) {
    sum.large_holes += more.large_holes;
    sum.add_large_hole(more.largest_hole, more.largest_hole_width);
    sum.borders += more.borders;
    sum.odd_holes += more.odd_holes;
    sum.shared_edges += more.shared_edges;
    sum.one_sided_parts += more.one_sided_parts;
    sum.flat_triangles += more.flat_triangles;
}

impl Left {
    /// Keeps the hole with the most edges, of equal ones the widest.
    fn add_large_hole(&mut self, edges: u64, width: f64) {
        let known = (self.largest_hole, self.largest_hole_width);
        if (edges, width) > known {
            (self.largest_hole, self.largest_hole_width) = (edges, width);
        }
    }
}

/// What a corner of a triangle takes for its normal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Normal {
    /// That of its vertex.
    #[default]
    Kept,
    /// The opposite.
    Turned,
    /// This one, as bits.
    Own([u32; 3]),
}

#[derive(Debug, Clone, Copy)]
struct Triangle {
    part: usize,
    /// Vertices of its part.
    corners: [u32; 3],
    /// The same as places of the mesh.
    places: [u32; 3],
    normals: [Normal; 3],
    turned: bool,
}

impl Triangle {
    fn turn(&mut self) {
        self.corners.swap(1, 2);
        self.places.swap(1, 2);
        self.normals.swap(1, 2);
        self.turned = !self.turned;
    }

    /// Whether two corners are at one place.
    fn is_collapsed(&self) -> bool {
        let [a, b, c] = self.places;
        a == b || b == c || c == a
    }

    /// The edge from corner `slot` to the next one, as places.
    fn edge(&self, slot: usize) -> (u32, u32) {
        (self.places[slot], self.places[(slot + 1) % 3])
    }
}

/// What moves the vertices of a part: its morph targets and joints.
struct Motion {
    /// The change of each vertex in each target that has one.
    targets: Vec<Vec<[f32; 3]>>,
    /// Four joints and weights for each vertex, in each set.
    sets: Vec<[Vec<[f32; 4]>; 2]>,
}

impl Motion {
    fn new(part: &Part) -> Self {
        let targets = part.streams.iter().map(|stream| &stream.slot);
        let targets = targets.filter(|slot| slot.target.is_some() && slot.name == "POSITION");
        let sets = (0..).map_while(|set: usize| {
            let read = |name: &str| part.floats(&Slot::attribute(&format!("{name}_{set}")));
            let (joints, weights) = (read("JOINTS"), read("WEIGHTS"));
            (!joints.is_empty() && !weights.is_empty()).then_some([joints, weights])
        });
        Self {
            targets: targets.map(|slot| part.floats(slot)).collect(),
            sets: sets.collect(),
        }
    }

    /// The change of a vertex in each target, as bits.
    fn changes(&self, vertex: u32) -> Vec<[u32; 3]> {
        let targets = self.targets.iter();
        let change = targets.map(|list| list[vertex as usize].map(|v| (v + 0.0).to_bits()));
        change.collect()
    }

    /// The joints a vertex follows, with their weights as bits.
    fn joints(&self, vertex: u32) -> Vec<(u32, u32)> {
        let sets = self.sets.iter();
        let pairs = sets.flat_map(|[joints, weights]| {
            let vertex = vertex as usize;
            joints[vertex].into_iter().zip(weights[vertex])
        });
        let pairs = pairs.filter(|(_, weight)| *weight != 0.0);
        let mut pairs: Vec<_> = pairs.map(|(j, w)| (j as u32, w.to_bits())).collect();
        pairs.sort_unstable();
        pairs
    }
}

/// What lies across an edge of a triangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// Nothing.
    Open,
    /// Several triangles, none of which is the clear neighbour.
    Shared,
    /// This edge of this triangle.
    To(u32, u8),
}

/// The triangles of a mesh, across its primitives.
struct Solid {
    /// The primitives with triangles.
    parts: Vec<Part>,
    primitives: Vec<usize>,
    materials: Vec<Option<Index<Material>>>,
    /// Vertices of each part some primitive uses that has the same ones.
    unused: Vec<u64>,
    /// Point of each place.
    points: Vec<Vec3>,
    /// Vertices that move to the point of their place.
    moved: Vec<HashSet<u32>>,
    triangles: Vec<Triangle>,
    /// Parts that lost, gained or changed triangles.
    changed: Vec<bool>,
    done: Done,
    left: Left,
}

type Edge = (u32, u32);

/// An edge of a triangle, as the triangle and the corner it starts at.
type Side = (u32, u8);

fn sorted((a, b): Edge) -> Edge {
    (a.min(b), a.max(b))
}

impl Solid {
    fn read(asset: &Asset, mesh: usize) -> Result<Option<Self>> {
        let (mut parts, mut primitives, mut materials) = (Vec::new(), Vec::new(), Vec::new());
        let mut users: BTreeMap<u32, HashSet<u32>> = BTreeMap::new();
        for (index, primitive) in asset.document.meshes[mesh].primitives.iter().enumerate() {
            if let Some(part) = Part::read(asset, primitive)? {
                let list = primitive.attributes["POSITION"].raw();
                users.entry(list).or_default().extend(&part.indices);
                parts.push(part);
                primitives.push(index);
                materials.push(primitive.material);
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let unused = primitives.iter().zip(&parts).map(|(primitive, part)| {
            let primitive = &asset.document.meshes[mesh].primitives[*primitive];
            let used = &users[&primitive.attributes["POSITION"].raw()];
            (part.positions.len() - used.len()) as u64
        });
        let unused = unused.collect();

        let all: Vec<[f32; 3]> = parts.iter().flat_map(|p| p.positions.clone()).collect();
        let first = places(&all);
        let mut triangles = Vec::new();
        let mut start = 0;
        for (index, part) in parts.iter().enumerate() {
            triangles.extend(
                part.indices
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|corners| Triangle {
                        part: index,
                        corners: *corners,
                        places: corners.map(|corner| first[start + corner as usize]),
                        normals: [Normal::Kept; 3],
                        turned: false,
                    }),
            );
            start += part.positions.len();
        }
        Ok(Some(Self {
            unused,
            points: all.into_iter().map(Vec3::from_array).collect(),
            moved: vec![HashSet::new(); parts.len()],
            changed: vec![false; parts.len()],
            parts,
            primitives,
            materials,
            triangles,
            done: Done::default(),
            left: Left::default(),
        }))
    }

    fn size(&self) -> f64 {
        let used = self.triangles.iter().flat_map(|t| t.places);
        let points = used.map(|place| self.points[place as usize]);
        let corners = bounds(points.filter(|point| point.is_finite()));
        corners.map_or(0.0, |(low, high)| low.as_dvec3().distance(high.as_dvec3()))
    }

    fn corners(&self, triangle: &Triangle) -> [Vec3; 3] {
        triangle.places.map(|place| self.points[place as usize])
    }

    /// Twice the area, along the normal.
    fn cross(&self, triangle: &Triangle) -> DVec3 {
        let [a, b, c] = self.corners(triangle).map(|corner| corner.as_dvec3());
        (b - a).cross(c - a)
    }

    /// Whether a triangle without area never gets any: not in a morph target,
    /// and not because its corners follow different joints.
    fn stays_flat(&self, triangle: &Triangle, motions: &[Motion]) -> bool {
        let corners = self.corners(triangle);
        if !corners.iter().all(|corner| corner.is_finite()) {
            return true;
        }
        let motion = &motions[triangle.part];
        let changes = triangle.corners.map(|vertex| motion.changes(vertex));
        let joints = triangle.corners.map(|vertex| motion.joints(vertex));
        let pairs = [(0, 1), (1, 2), (2, 0)];
        let one = |(a, b): (usize, usize)| {
            corners[a] == corners[b] && changes[a] == changes[b] && joints[a] == joints[b]
        };
        if pairs.into_iter().any(one) {
            return true;
        }
        pairs.into_iter().all(|(a, b)| joints[a] == joints[b])
            && (0..motion.targets.len()).all(|target| {
                [0.5, 1.0].into_iter().all(|weight| {
                    is_flat([0, 1, 2].map(|slot| {
                        let change = changes[slot][target].map(f32::from_bits);
                        corners[slot] + Vec3::from_array(change) * weight
                    }))
                })
            })
    }

    fn motions(&self) -> Vec<Motion> {
        self.parts.iter().map(Motion::new).collect()
    }

    /// The triangles at each edge, in order. Those with two corners at one
    /// place, which only open when the mesh moves, are not among them.
    fn edges(&self) -> HashMap<Edge, Vec<(u32, u8)>> {
        let mut edges: HashMap<Edge, Vec<(u32, u8)>> =
            HashMap::with_capacity(self.triangles.len() * 3 / 2);
        let triangles = self.triangles.iter().enumerate();
        for (index, triangle) in triangles.filter(|(_, t)| !t.is_collapsed()) {
            for slot in 0..3 {
                let users = edges.entry(sorted(triangle.edge(slot))).or_default();
                users.push((index as u32, slot as u8));
            }
        }
        edges
    }

    /// Moves points of open edges onto the first one at most `distance` away.
    fn join_open_edges(&mut self, distance: f64) {
        if distance <= 0.0 {
            return;
        }
        let edges = self.edges();
        let mut open: Vec<u32> = edges
            .iter()
            .filter(|(_, users)| users.len() == 1)
            .flat_map(|(edge, _)| [edge.0, edge.1])
            .filter(|place| self.points[*place as usize].is_finite())
            .collect();
        open.sort_unstable();
        open.dedup();
        // Cells as small as the distance, but so large that 64 bits count them.
        let far = open.iter().map(|place| self.points[*place as usize].abs());
        let far = far.fold(0.0, |far, point| point.max_element().max(far));
        let size = distance.max(f64::from(far) / (1u64 << 60) as f64);
        let mut cells: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        let mut targets: HashMap<u32, u32> = HashMap::new();
        for place in open {
            let point = self.points[place as usize].as_dvec3();
            let cell = (point / size).floor().to_array().map(|v| v as i64);
            let near = (0..27).filter_map(|i| {
                let offsets = [i % 3 - 1, i / 3 % 3 - 1, i / 9 - 1];
                let cell: [i64; 3] =
                    std::array::from_fn(|axis| cell[axis].saturating_add(offsets[axis]));
                cells.get(&cell)
            });
            let close = near.flatten().copied().filter(|other| {
                let other = self.points[*other as usize].as_dvec3();
                other.distance(point) <= distance
            });
            match close.min() {
                Some(other) => {
                    targets.insert(place, other);
                }
                None => cells.entry(cell).or_default().push(place),
            }
        }
        if targets.is_empty() {
            return;
        }
        for triangle in &mut self.triangles {
            for (place, corner) in triangle.places.iter_mut().zip(triangle.corners) {
                if let Some(target) = targets.get(place) {
                    *place = *target;
                    self.moved[triangle.part].insert(corner);
                    self.changed[triangle.part] = true;
                }
            }
        }
        self.done.points_joined += targets.len() as u64;
    }

    /// Removes the marked triangles and returns how many there were.
    fn remove(&mut self, gone: &HashSet<u32>) -> u64 {
        for index in gone {
            let part = self.triangles[*index as usize].part;
            self.changed[part] = true;
        }
        let mut index = 0;
        self.triangles.retain(|_| {
            index += 1;
            !gone.contains(&(index - 1))
        });
        gone.len() as u64
    }

    /// Removes triangles without area. One whose corners lie on a line fills
    /// the gap between a long edge and two short ones; there the neighbour at
    /// the long edge is split instead, so that nothing opens.
    fn remove_flat(&mut self) {
        let flat = |t: &Triangle| is_flat(self.corners(t));
        if !self.triangles.iter().any(flat) {
            return;
        }
        let motions = self.motions();
        let collapsed = |t: &Triangle| {
            let finite = self.corners(t).iter().all(|corner| corner.is_finite());
            (t.is_collapsed() || !finite) && self.stays_flat(t, &motions)
        };
        let triangles = self.triangles.iter().enumerate();
        let gone: HashSet<u32> = triangles
            .filter(|(_, triangle)| collapsed(triangle))
            .map(|(index, _)| index as u32)
            .collect();
        self.done.flat_removed += self.remove(&gone);

        // Splitting one can lay bare the next; a few rounds do.
        for _ in 0..16 {
            let flat: Vec<u32> = (0..self.triangles.len() as u32)
                .filter(|index| {
                    let triangle = &self.triangles[*index as usize];
                    !triangle.is_collapsed()
                        && is_flat(self.corners(triangle))
                        && self.stays_flat(triangle, &motions)
                })
                .collect();
            self.left.flat_triangles = flat.len() as u64;
            if flat.is_empty() {
                return;
            }
            let edges = self.edges();
            let (mut gone, mut touched) = (HashSet::new(), HashSet::new());
            for index in flat {
                if touched.contains(&index) {
                    continue;
                }
                let triangle = self.triangles[index as usize];
                let corners = self.corners(&triangle);
                let length = |slot: usize| corners[slot].distance_squared(corners[(slot + 1) % 3]);
                let long = (0..3).max_by(|a, b| length(*a).total_cmp(&length(*b)));
                let long = long.unwrap_or(0);
                let users = &edges[&sorted(triangle.edge(long))];
                let other = match users.as_slice() {
                    [_] => {
                        touched.insert(index);
                        gone.insert(index);
                        continue;
                    }
                    [a, b] => {
                        if a.0 == index {
                            *b
                        } else {
                            *a
                        }
                    }
                    _ => continue,
                };
                if touched.contains(&other.0) {
                    continue;
                }
                let neighbour = self.triangles[other.0 as usize];
                let (from, to) = (other.1 as usize, (other.1 as usize + 1) % 3);
                // Between other vertices there is a seam, and the place in the
                // texture on its far side is not known.
                let ends = [triangle.corners[long], triangle.corners[(long + 1) % 3]];
                let same = [neighbour.corners[to], neighbour.corners[from]];
                if neighbour.part != triangle.part || (ends != same && ends != [same[1], same[0]]) {
                    continue;
                }
                let middle = (long + 2) % 3;
                let split = [from, to].map(|slot| {
                    let mut half = neighbour;
                    half.corners[slot] = triangle.corners[middle];
                    half.places[slot] = triangle.places[middle];
                    half
                });
                if split.iter().any(|half| is_flat(self.corners(half))) {
                    continue;
                }
                touched.extend([index, other.0]);
                self.changed[triangle.part] = true;
                self.triangles[other.0 as usize] = split[0];
                self.triangles[index as usize] = split[1];
                self.done.flat_removed += 1;
            }
            if touched.is_empty() {
                return;
            }
            self.done.flat_removed += self.remove(&gone);
        }
    }

    /// Removes triangles that cover another one of the same material, unless
    /// they part when the mesh moves or show the other side of a sheet.
    fn remove_duplicates(&mut self) {
        let mut groups: HashMap<[u32; 3], Vec<u32>> = HashMap::with_capacity(self.triangles.len());
        let triangles = self.triangles.iter().enumerate();
        for (index, triangle) in triangles.filter(|(_, t)| !t.is_collapsed()) {
            let mut key = triangle.places;
            key.sort_unstable();
            groups.entry(key).or_default().push(index as u32);
        }
        let mut groups: Vec<Vec<u32>> = groups.into_values().filter(|g| g.len() > 1).collect();
        groups.sort_unstable();
        if groups.is_empty() {
            return;
        }
        let motions = self.motions();
        let edges = self.edges();
        let mut gone = HashSet::new();
        // Rotated so that the smallest place comes first: equal when both
        // face the same way.
        let turn = |places: [u32; 3]| {
            let least = (0..3).min_by_key(|slot| places[*slot]).unwrap_or(0);
            [0, 1, 2].map(|i| places[(least + i) % 3])
        };
        let moves = |t: &Triangle| {
            let mut corners = [0, 1, 2];
            corners.sort_unstable_by_key(|slot| t.places[*slot]);
            let motion = &motions[t.part];
            corners.map(|slot| {
                let vertex = t.corners[slot];
                (motion.changes(vertex), motion.joints(vertex))
            })
        };
        for group in groups {
            let mut kept: Vec<u32> = Vec::new();
            for index in group {
                let triangle = &self.triangles[index as usize];
                let same = |other: &&u32| {
                    let other = &self.triangles[**other as usize];
                    self.materials[other.part] == self.materials[triangle.part]
                        && moves(other) == moves(triangle)
                };
                let facing = kept.iter().filter(same).find(|other| {
                    turn(self.triangles[**other as usize].places) == turn(triangle.places)
                });
                if facing.is_some() {
                    gone.insert(index);
                    continue;
                }
                let Some(twin) = kept.iter().copied().find(|other| same(&other)) else {
                    kept.push(index);
                    continue;
                };
                // Two that face away from each other are a sheet seen from
                // both sides, unless each edge has just one more neighbour:
                // then one of them is too much, and the neighbours tell which.
                let mut votes = 0;
                let clear = (0..3).all(|slot| {
                    let edge = triangle.edge(slot);
                    let mut others = edges[&sorted(edge)].iter().filter(|user| {
                        user.0 != index && user.0 != twin && !gone.contains(&user.0)
                    });
                    let (Some(other), None) = (others.next(), others.next()) else {
                        return false;
                    };
                    let across = self.triangles[other.0 as usize].edge(other.1 as usize);
                    votes += if across == edge { -1 } else { 1 };
                    true
                });
                if clear && votes != 0 {
                    gone.insert(if votes > 0 { twin } else { index });
                    if votes > 0 {
                        kept.retain(|other| *other != twin);
                        kept.push(index);
                    }
                } else {
                    kept.push(index);
                }
            }
        }
        let shared = |solid: &Self| solid.edges().values().filter(|u| u.len() > 2).count() as u64;
        let before = shared(self);
        self.done.duplicates_removed += self.remove(&gone);
        self.done.shared_edges_resolved += before.saturating_sub(shared(self));
    }

    /// What lies across each edge. Also the number of edges with more than
    /// two triangles that were sorted out, and of those that were not.
    fn links(&self) -> (Vec<[Link; 3]>, u64, u64) {
        // Triangles that only open when the mesh moves have no neighbours.
        let start = |t: &Triangle| match t.is_collapsed() {
            true => [Link::Shared; 3],
            false => [Link::Open; 3],
        };
        let mut links: Vec<[Link; 3]> = self.triangles.iter().map(start).collect();
        let (mut resolved, mut unclear) = (0, 0);
        for (edge, users) in &self.edges() {
            let pairs = match users.as_slice() {
                [_] => continue,
                [a, b] => vec![(*a, *b)],
                more => {
                    let own = self.pairs_by_vertex(more);
                    let pairs = own.or_else(|| {
                        let pairs = self.pairs_by_angle(*edge, more)?;
                        resolved += 1;
                        Some(pairs)
                    });
                    pairs.unwrap_or_else(|| {
                        unclear += 1;
                        for (triangle, slot) in more {
                            links[*triangle as usize][*slot as usize] = Link::Shared;
                        }
                        Vec::new()
                    })
                }
            };
            for (a, b) in pairs {
                links[a.0 as usize][a.1 as usize] = Link::To(b.0, b.1);
                links[b.0 as usize][b.1 as usize] = Link::To(a.0, a.1);
            }
        }
        (links, resolved, unclear)
    }

    /// Pairs the triangles at an edge that use the same two vertices.
    fn pairs_by_vertex(&self, users: &[(u32, u8)]) -> Option<Vec<(Side, Side)>> {
        let mut groups: BTreeMap<(usize, Edge), Vec<(u32, u8)>> = BTreeMap::new();
        for user in users {
            let triangle = &self.triangles[user.0 as usize];
            let slot = user.1 as usize;
            let ends = (triangle.corners[slot], triangle.corners[(slot + 1) % 3]);
            groups
                .entry((triangle.part, sorted(ends)))
                .or_default()
                .push(*user);
        }
        let pairs = groups.into_values().map(|group| match group.as_slice() {
            [a, b] => Some((*a, *b)),
            _ => None,
        });
        pairs.collect()
    }

    /// Pairs the triangles at an edge where solid parts touch: going around
    /// the edge, inside and outside take turns, and two triangles belong
    /// together when the inside is between them.
    fn pairs_by_angle(&self, edge: Edge, users: &[(u32, u8)]) -> Option<Vec<(Side, Side)>> {
        let [low, high] = [edge.0, edge.1].map(|place| self.points[place as usize].as_dvec3());
        let axis = (high - low).try_normalize()?;
        let side = axis.any_orthonormal_vector();
        let up = axis.cross(side);
        let mut around = Vec::with_capacity(users.len());
        for user in users {
            let triangle = &self.triangles[user.0 as usize];
            let slot = user.1 as usize;
            let tip = self.points[triangle.places[(slot + 2) % 3] as usize].as_dvec3() - low;
            let angle = tip.dot(up).atan2(tip.dot(side));
            around.push((angle, triangle.places[slot] == edge.0, *user));
        }
        around.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.2.cmp(&b.2)));
        // Along the edge from its lower end, the inside is at smaller angles.
        if !around[0].1 {
            around.rotate_left(1);
        }
        let (pairs, rest) = around.as_chunks::<2>();
        let clear = rest.is_empty()
            && (0..around.len()).all(|i| {
                let (one, next) = (&around[i], &around[(i + 1) % around.len()]);
                let gap = (next.0 - one.0).rem_euclid(std::f64::consts::TAU);
                one.1 != next.1 && gap > 1e-4 && gap < std::f64::consts::TAU - 1e-4
            });
        // The list starts with a triangle whose inside is before it.
        clear.then(|| {
            let count = pairs.len();
            (0..count)
                .map(|i| (pairs[i][1].2, pairs[(i + 1) % count][0].2))
                .collect()
        })
    }

    /// The connected parts, each as triangles with whether they must turn to
    /// agree with the first one; `None` for a part that cannot agree.
    fn pieces(&self, links: &[[Link; 3]]) -> Vec<(Vec<(u32, bool)>, bool)> {
        let mut seen: Vec<Option<bool>> = vec![None; links.len()];
        let mut pieces = Vec::new();
        for start in 0..links.len() {
            if seen[start].is_some() {
                continue;
            }
            seen[start] = Some(false);
            let mut open = VecDeque::from([start as u32]);
            let (mut piece, mut agrees) = (Vec::new(), true);
            while let Some(index) = open.pop_front() {
                let turned = seen[index as usize] == Some(true);
                piece.push((index, turned));
                for (slot, link) in links[index as usize].iter().enumerate() {
                    let Link::To(other, across) = link else {
                        continue;
                    };
                    let edge = self.triangles[index as usize].edge(slot);
                    let same = self.triangles[*other as usize].edge(*across as usize) == edge;
                    let wanted = turned != same;
                    match seen[*other as usize] {
                        None => {
                            seen[*other as usize] = Some(wanted);
                            open.push_back(*other);
                        }
                        Some(turned) => agrees &= turned == wanted,
                    }
                }
            }
            pieces.push((piece, agrees));
        }
        pieces
    }

    fn turn(&mut self, index: u32) {
        let triangle = &mut self.triangles[index as usize];
        triangle.turn();
        self.changed[triangle.part] = true;
    }

    /// The normals of the vertices of each part, empty where it has none.
    fn normals(&self) -> Vec<Vec<[f32; 3]>> {
        let parts = self.parts.iter();
        let normals = parts.map(|part| part.floats(&Slot::attribute("NORMAL")));
        normals.collect()
    }

    /// Whether a triangle faces the way its normals do; `None` without
    /// normals or when they contradict each other.
    fn is_front(&self, triangle: &Triangle, normals: &[Vec<[f32; 3]>]) -> Option<bool> {
        // Those of new triangles come from the triangles around.
        if matches!(triangle.normals[0], Normal::Own(_)) {
            return None;
        }
        let normals = &normals[triangle.part];
        let face = self.cross(triangle);
        let mut sides = [0.0; 3];
        for (side, vertex) in sides.iter_mut().zip(triangle.corners) {
            let normal = Vec3::from_array(*normals.get(vertex as usize)?);
            *side = normal.as_dvec3().dot(face);
        }
        if sides.iter().all(|side| *side > 0.0) {
            Some(true)
        } else if sides.iter().all(|side| *side < 0.0) {
            Some(false)
        } else {
            None
        }
    }

    /// Turns the triangles that face against others. Those that go with their
    /// normals never turn; without normals most of the area decides.
    fn agree(&mut self) {
        let normals = self.normals();
        let triangles = self.triangles.iter();
        let mut fronts: Vec<Option<bool>> = triangles.map(|t| self.is_front(t, &normals)).collect();
        // The other side of a sheet may have the normals of the first.
        if fronts.contains(&Some(false)) {
            let key = |triangle: &Triangle| {
                let mut key = triangle.places;
                key.sort_unstable();
                key
            };
            let mut counts: HashMap<[u32; 3], u32> = HashMap::new();
            for triangle in &self.triangles {
                *counts.entry(key(triangle)).or_default() += 1;
            }
            for (front, triangle) in fronts.iter_mut().zip(&self.triangles) {
                if *front == Some(false) && counts[&key(triangle)] > 1 {
                    *front = Some(true);
                }
            }
        }

        let (links, resolved, _) = self.links();
        self.done.shared_edges_resolved += resolved;
        let fronts = &fronts;
        let mut seen = vec![false; links.len()];
        for (piece, agrees) in self.pieces(&links) {
            self.left.one_sided_parts += u64::from(!agrees);
            let area = |index: u32| self.cross(&self.triangles[index as usize]).length();
            let facing = |front: bool| {
                let all = piece.iter().map(|(index, _)| *index);
                all.filter(move |index| fronts[*index as usize] == Some(front))
            };
            // A few against their normals between others that go with theirs
            // are slivers or creases, unless they face against those too.
            let mut open: VecDeque<(u32, bool)> = facing(true).map(|i| (i, false)).collect();
            if open.is_empty() {
                let whole: f64 = piece.iter().map(|(index, _)| area(*index)).sum();
                if 2.0 * facing(false).map(area).sum::<f64>() > whole {
                    open.extend(facing(false).map(|index| (index, true)));
                }
            }
            if open.is_empty() {
                if !agrees {
                    continue;
                }
                let mut areas = [0.0; 2];
                for (index, turned) in &piece {
                    areas[usize::from(*turned)] += area(*index);
                }
                let minority = areas[0] >= areas[1];
                for (index, _) in piece.iter().filter(|(_, turned)| *turned == minority) {
                    self.turn(*index);
                }
                continue;
            }
            // Those that need not turn go first, so that few do.
            let mut wrong = Vec::new();
            while let Some((index, turned)) = open.pop_front() {
                if std::mem::replace(&mut seen[index as usize], true) {
                    continue;
                }
                if turned {
                    wrong.push(index);
                }
                for (slot, link) in links[index as usize].iter().enumerate() {
                    let Link::To(other, across) = link else {
                        continue;
                    };
                    if seen[*other as usize] {
                        continue;
                    }
                    let edge = self.triangles[index as usize].edge(slot);
                    let same = self.triangles[*other as usize].edge(*across as usize) == edge;
                    if turned != same {
                        open.push_back((*other, true));
                    } else {
                        open.push_front((*other, false));
                    }
                }
            }
            for index in wrong {
                self.turn(index);
            }
        }
    }

    /// The borders of the surface: edges in a row, each as the triangle and
    /// the slot it belongs to, running against the direction of the triangle.
    fn borders(&self, links: &[[Link; 3]]) -> Vec<Vec<(u32, u8)>> {
        let mut open: BTreeMap<u32, Vec<(u32, u8)>> = BTreeMap::new();
        for (index, triangle) in self.triangles.iter().enumerate() {
            for (slot, link) in links[index].iter().enumerate() {
                if *link == Link::Open {
                    let from = triangle.edge(slot).1;
                    open.entry(from)
                        .or_default()
                        .push((index as u32, slot as u8));
                }
            }
        }
        let to = |edge: &(u32, u8)| self.triangles[edge.0 as usize].edge(edge.1 as usize).0;
        let mut loops = Vec::new();
        while let Some((start, mut edges)) = open.pop_first() {
            let Some(first) = edges.pop() else { continue };
            if !edges.is_empty() {
                open.insert(start, edges);
            }
            let mut walk = vec![first];
            let mut starts = vec![start];
            let mut passed = HashMap::from([(start, 0)]);
            while let Some(last) = walk.last() {
                let place = to(last);
                // A place passed twice ends a loop of its own.
                if let Some(at) = passed.get(&place).copied() {
                    loops.push(walk.split_off(at));
                    for start in starts.drain(at..) {
                        passed.remove(&start);
                    }
                    continue;
                }
                let next = open.get_mut(&place).and_then(Vec::pop);
                if open.get(&place).is_some_and(Vec::is_empty) {
                    open.remove(&place);
                }
                // It ends at an edge of several triangles: no loop.
                let Some(next) = next else { break };
                passed.insert(place, starts.len());
                starts.push(place);
                walk.push(next);
            }
        }
        loops
    }

    /// The size of the connected part each triangle belongs to, and whether
    /// it has a border.
    fn piece_widths(&self, links: &[[Link; 3]]) -> Vec<(f64, bool)> {
        let mut widths = vec![(0.0, false); links.len()];
        for (piece, _) in self.pieces(links) {
            let corners = piece.iter().map(|(index, _)| *index as usize);
            let is_open = corners
                .clone()
                .any(|index| links[index].contains(&Link::Open));
            let corners = corners.flat_map(|index| self.corners(&self.triangles[index]));
            let points: Vec<DVec3> = corners.map(|corner| corner.as_dvec3()).collect();
            let width = width(&points);
            for (index, _) in piece {
                widths[index as usize] = (width, is_open);
            }
        }
        widths
    }

    /// Fills holes with up to `max_hole` edges, or those that are gaps and
    /// not openings.
    fn fill_holes(&mut self, max_hole: Option<usize>) {
        let (links, ..) = self.links();
        let holes = self.borders(&links).into_iter();
        let holes: Vec<Hole> = holes.map(|border| Hole::new(self, border)).collect();
        if holes.is_empty() {
            return;
        }
        let widths = self.piece_widths(&links);
        let walls = match max_hole {
            Some(limit) => walls(&holes, limit),
            None => vec![false; holes.len()],
        };
        // Edges the surface has, which must not come a second time.
        let mut edges: Option<HashSet<Edge>> = None;
        let mut surface: Option<Surface> = None;
        for (hole, is_wall) in holes.iter().zip(walls) {
            let count = hole.points.len();
            // Closing the border of a sheet would fold it back onto itself.
            if count < 3 || hole.facing < RIM {
                self.left.borders += 1;
                continue;
            }
            if hole.normal == DVec3::ZERO || is_wall {
                self.left.odd_holes += 1;
                continue;
            }
            let is_wanted = match max_hole {
                Some(limit) => count <= limit,
                None => {
                    hole.width < SMALL * widths[hole.border[0].0 as usize].0
                        && hole.facing > FACING
                        && (hole.facing < LEVEL || count == 3)
                }
            };
            if !is_wanted {
                self.left.large_holes += 1;
                self.left.add_large_hole(count as u64, hole.width);
                continue;
            }
            let edges = edges.get_or_insert_with(|| {
                let triangles = self.triangles.iter();
                triangles
                    .flat_map(|t| [0, 1, 2].map(|slot| sorted(t.edge(slot))))
                    .collect()
            });
            let taken =
                |a: usize, b: usize| edges.contains(&sorted((hole.places[a], hole.places[b])));
            let flat = (count <= FLAT).then(|| triangulate(&hole.points, hole.normal, taken));
            let patch = match flat.flatten() {
                Some(triangles) => Some(Patch {
                    points: Vec::new(),
                    triangles,
                }),
                None => {
                    let own = hole.border.iter().map(|side| side.0 as usize);
                    let slopes = own.map(|own| self.cross(&self.triangles[own]));
                    let slopes: Vec<DVec3> = slopes.collect();
                    patch::cover(&hole.points, &slopes, hole.normal, taken)
                }
            };
            let surface = surface.get_or_insert_with(|| Surface::new(self));
            let patch = patch.filter(|patch| !surface.is_crossed(self, hole, patch, &widths));
            let first = self.triangles.len();
            let Some(added) = patch.and_then(|patch| self.fill(hole, &patch)) else {
                self.left.odd_holes += 1;
                continue;
            };
            self.done.holes_filled += 1;
            self.done.triangles_added += added;
            self.done.widest_filled = self.done.widest_filled.max(hole.width);
            for triangle in &self.triangles[first..] {
                edges.extend([0, 1, 2].map(|slot| sorted(triangle.edge(slot))));
            }
            surface.add(self, first);
        }
    }

    /// Adds triangles over the corners of a border and points inside, with
    /// vertices like those around it.
    fn fill(&mut self, hole: &Hole, patch: &Patch) -> Option<u64> {
        let Hole {
            border,
            places,
            points,
            normal,
            ..
        } = hole;
        let normal = *normal;
        let mut votes: BTreeMap<usize, usize> = BTreeMap::new();
        for (triangle, _) in border {
            *votes
                .entry(self.triangles[*triangle as usize].part)
                .or_default() += 1;
        }
        let (part, _) = votes
            .into_iter()
            .max_by_key(|(part, votes)| (*votes, usize::MAX - part))?;
        let count = border.len();
        // The vertex at each corner: that of an edge that starts or ends
        // there in this part, else a copy from another one.
        let mut corners = Vec::with_capacity(count);
        for i in 0..count {
            let (after, before) = (border[i], border[(i + count - 1) % count]);
            let ends = [(after, 1), (before, 0)].map(|((triangle, slot), end)| {
                let triangle = &self.triangles[triangle as usize];
                (triangle.part, triangle.corners[(slot as usize + end) % 3])
            });
            let own = ends.iter().find(|(owner, _)| *owner == part);
            let (owner, vertex) = own.copied().unwrap_or(ends[0]);
            if owner != part && !self.parts[part].is_like(&self.parts[owner]) {
                return None;
            }
            corners.push((owner, vertex));
        }
        let mut corners: Vec<u32> = corners
            .into_iter()
            .zip(places)
            .map(|((owner, vertex), place)| {
                if owner == part {
                    return vertex;
                }
                let Ok([own, other]) = self.parts.get_disjoint_mut([part, owner]) else {
                    return vertex;
                };
                let copy = own.copy_vertex(other, vertex);
                self.parts[part].positions[copy as usize] = self.points[*place as usize].into();
                self.moved[part].insert(copy);
                copy
            })
            .collect();
        // Without points inside it is flat, else round.
        let mut normals = vec![normal; count + patch.points.len()];
        if !patch.points.is_empty() {
            normals.fill(DVec3::ZERO);
            let all: Vec<DVec3> = points
                .iter()
                .copied()
                .chain(patch.points.iter().map(|(point, _)| *point))
                .collect();
            for triangle in &patch.triangles {
                let [a, b, c] = triangle.map(|i| all[i]);
                for i in triangle {
                    normals[*i] += (b - a).cross(c - a);
                }
            }
        }
        let normals: Vec<Vec3> = normals
            .into_iter()
            .map(|n| n.try_normalize().unwrap_or(normal).as_vec3())
            .collect();
        let mut places = places.clone();
        for ((point, shares), normal) in patch.points.iter().zip(&normals[count..]) {
            let shares = shares
                .iter()
                .map(|(i, share)| (corners[*i as usize], *share));
            let shares: Vec<(u32, f64)> = shares.collect();
            let point = point.as_vec3();
            let vertex = self.parts[part].blend_vertex(&shares, point.into(), (*normal).into());
            self.moved[part].insert(vertex);
            corners.push(vertex);
            places.push(self.points.len() as u32);
            self.points.push(point);
        }
        self.triangles
            .extend(patch.triangles.iter().map(|t| Triangle {
                part,
                corners: t.map(|i| corners[i]),
                places: t.map(|i| places[i]),
                // Kept where it suits the new triangle, see `write`.
                normals: t.map(|i| Normal::Own(normals[i].to_array().map(f32::to_bits))),
                turned: false,
            }));
        self.changed[part] = true;
        Some(patch.triangles.len() as u64)
    }

    /// Turns closed parts whose inside is out, but not the walls of a cavity
    /// in another part, nor those whose normals tell the side.
    fn face_outwards(&mut self) {
        let (links, _, unclear) = self.links();
        self.left.shared_edges += unclear;
        let normals = self.normals();
        let mut shells: Vec<Shell> = Vec::new();
        let mut triangles: Vec<(u32, [DVec3; 3])> = Vec::new();
        for (piece, agrees) in self.pieces(&links) {
            let whole = |(index, turned): &(u32, bool)| {
                let links = &links[*index as usize];
                !turned && links.iter().all(|link| matches!(link, Link::To(..)))
            };
            if !agrees || !piece.iter().all(whole) {
                continue;
            }
            let own = piece.iter().map(|(index, _)| {
                let corners = self.corners(&self.triangles[*index as usize]);
                corners.map(|corner| corner.as_dvec3())
            });
            let first = triangles.len();
            triangles.extend(own.map(|corners| (shells.len() as u32, corners)));
            let own = &triangles[first..];
            let bounds = around(own.iter().flat_map(|(_, corners)| *corners));
            let (low, high) = bounds;
            let center = (low + high) / 2.0;
            let volume: f64 = own
                .iter()
                .map(|(_, corners)| corners.map(|corner| corner - center))
                .map(|[a, b, c]| a.dot(b.cross(c)) / 6.0)
                .sum();
            let is_known = |(index, _): &(u32, bool)| {
                let triangle = &self.triangles[*index as usize];
                self.is_front(triangle, &normals).is_some()
            };
            let is_inverted = volume < -1e-9 * (high - low).length().powi(3);
            shells.push(Shell {
                may_turn: is_inverted && !piece.iter().any(is_known),
                first,
                bounds,
                top: top(own),
                piece,
            });
        }
        for index in inside_out(&shells, &triangles) {
            for (triangle, _) in &shells[index].piece {
                self.turn(*triangle);
            }
        }
    }

    /// Writes the primitives that changed or whose vertices can be fewer.
    fn write(&mut self, asset: &mut Asset, mesh: usize) -> Result<()> {
        let filling = |t: &Triangle| matches!(t.normals[0], Normal::Own(_));
        let turned = self.triangles.iter().filter(|t| t.turned && !filling(t));
        self.done.triangles_turned += turned.count() as u64;
        let mut empty = Vec::new();
        let mut parts = std::mem::take(&mut self.parts);
        for (index, part) in parts.iter_mut().enumerate() {
            let old_count = part.positions.len();
            let mut keys: HashMap<(u32, Normal), u32> = HashMap::new();
            let (mut vertices, mut normals) = (Vec::new(), Vec::new());
            let mut faces: Vec<Vec3> = Vec::new();
            let known: Vec<[f32; 3]> = part.floats(&Slot::attribute("NORMAL"));
            let mut indices = Vec::with_capacity(part.indices.len());
            for triangle in self.triangles.iter().filter(|t| t.part == index) {
                let face = self.cross(triangle).normalize_or_zero().as_vec3();
                for slot in 0..3 {
                    let vertex = triangle.corners[slot];
                    let old = known.get(vertex as usize).map(|n| Vec3::from_array(*n));
                    let normal = match (triangle.normals[slot], old) {
                        (_, None) => Normal::Kept,
                        // Up to 60 degrees from the new triangle.
                        (Normal::Own(_), Some(old)) if old.dot(face) > 0.5 => Normal::Kept,
                        (Normal::Own(own), _) if triangle.turned => {
                            Normal::Own(own.map(|bits| (-f32::from_bits(bits)).to_bits()))
                        }
                        (Normal::Own(own), _) => Normal::Own(own),
                        _ if triangle.turned && old.is_some_and(|n| n.dot(face) < 0.0) => {
                            Normal::Turned
                        }
                        _ => Normal::Kept,
                    };
                    let next = vertices.len() as u32;
                    let key = *keys.entry((vertex, normal)).or_insert(next);
                    if key == next {
                        vertices.push(vertex);
                        normals.push(normal);
                        faces.push(face);
                    }
                    indices.push(key);
                }
            }
            if indices.is_empty() {
                empty.push(index);
                continue;
            }

            let changes = normals.iter().any(|normal| *normal != Normal::Kept);
            let turned = changes.then(|| turned_streams(part, &vertices, &normals));
            let positions: Vec<[f32; 3]> = vertices
                .iter()
                .map(|v| part.positions[*v as usize])
                .collect();
            let moved = &self.moved[index];
            let place = self.places_of(index);
            part.pick(&vertices);
            if vertices.iter().any(|vertex| moved.contains(vertex)) {
                let moved = vertices.iter().zip(positions).map(|(vertex, position)| {
                    place
                        .get(vertex)
                        .map_or(position, |place| self.points[*place as usize].into())
                });
                part.set(
                    Slot::attribute("POSITION"),
                    &moved.collect::<Vec<[f32; 3]>>(),
                );
            }
            for (slot, values) in turned.into_iter().flatten() {
                match values {
                    Values::Three(values) => part.set(slot, &values),
                    Values::Four(values) => part.set(slot, &values),
                }
            }
            let equal = part.equal_vertices();
            let mut used = equal.clone();
            used.sort_unstable();
            used.dedup();
            let doubled = (equal.len() - used.len()) as u64;
            if !self.changed[index] && doubled == 0 && self.unused[index] == 0 {
                continue;
            }
            self.done.vertices_removed += if self.changed[index] {
                (old_count as u64).saturating_sub(used.len() as u64)
            } else {
                doubled + self.unused[index]
            };
            let mut place = vec![0; equal.len()];
            for (slot, vertex) in used.iter().enumerate() {
                place[*vertex as usize] = slot as u32;
            }
            part.pick(&used);
            part.indices = indices
                .into_iter()
                .map(|index| place[equal[index as usize] as usize])
                .collect();
            part.write(asset, mesh, self.primitives[index])?;
        }
        if empty.len() == parts.len() {
            // Nothing but triangles without area: a mesh cannot be empty.
            self.left.flat_triangles += std::mem::take(&mut self.done.flat_removed);
        } else {
            for index in empty.into_iter().rev() {
                let primitives = &mut asset.document.meshes[mesh].primitives;
                primitives.remove(self.primitives[index]);
            }
        }
        Ok(())
    }

    /// The place of each vertex of a part that a triangle uses.
    fn places_of(&self, part: usize) -> HashMap<u32, u32> {
        if self.moved[part].is_empty() {
            return HashMap::new();
        }
        let own = self.triangles.iter().filter(|t| t.part == part);
        own.flat_map(|t| t.corners.into_iter().zip(t.places))
            .collect()
    }
}

enum Values {
    Three(Vec<[f32; 3]>),
    Four(Vec<[f32; 4]>),
}

/// The normals and tangents of vertices of which some take other normals.
fn turned_streams(part: &Part, vertices: &[u32], normals: &[Normal]) -> Vec<(Slot, Values)> {
    let mut changed = Vec::new();
    for stream in &part.streams {
        let slot = &stream.slot;
        let value = if slot.name == "NORMAL" {
            let old = part.floats::<3>(slot);
            let new = vertices.iter().zip(normals).map(|(vertex, normal)| {
                let old = old.get(*vertex as usize).copied().unwrap_or_default();
                match normal {
                    Normal::Turned => old.map(|v| -v),
                    // The change of a normal that is no longer there.
                    Normal::Own(_) if slot.target.is_some() => [0.0; 3],
                    Normal::Own(bits) => bits.map(f32::from_bits),
                    Normal::Kept => old,
                }
            });
            Values::Three(new.collect())
        } else if slot.name == "TANGENT" && slot.target.is_none() {
            let old = part.floats::<4>(slot);
            let new = vertices.iter().zip(normals).map(|(vertex, normal)| {
                let old = old
                    .get(*vertex as usize)
                    .copied()
                    .unwrap_or([1.0, 0.0, 0.0, 1.0]);
                match normal {
                    // The side is the product of both, and stays.
                    Normal::Turned => [old[0], old[1], old[2], -old[3]],
                    Normal::Own(bits) => {
                        let normal = Vec3::from_array(bits.map(f32::from_bits));
                        let [x, y, z] = normal.any_orthonormal_vector().to_array();
                        [x, y, z, 1.0]
                    }
                    Normal::Kept => old,
                }
            });
            Values::Four(new.collect())
        } else {
            continue;
        };
        changed.push((slot.clone(), value));
    }
    changed
}

/// A border of the surface that runs in a circle.
struct Hole {
    /// The triangles around with their open edges.
    border: Vec<Side>,
    places: Vec<u32>,
    points: Vec<DVec3>,
    /// The side the surface over it would have; zero without area.
    normal: DVec3,
    /// How far the surface around faces the same way, as a mean cosine.
    facing: f64,
    width: f64,
}

impl Hole {
    fn new(solid: &Solid, border: Vec<Side>) -> Self {
        let corners = border.iter();
        let corners = corners.map(|(t, slot)| solid.triangles[*t as usize].edge(*slot as usize).1);
        let places: Vec<u32> = corners.collect();
        let points = places.iter();
        let points: Vec<DVec3> = points
            .map(|place| solid.points[*place as usize].as_dvec3())
            .collect();
        let count = points.len();
        let center = points.iter().sum::<DVec3>() / count as f64;
        let ahead = |i: usize| (i + 1) % count;
        let normal: DVec3 = (0..count)
            .map(|i| (points[i] - center).cross(points[ahead(i)] - center))
            .sum();
        let normal = normal.normalize_or_zero();
        let (mut agreement, mut length) = (0.0, 0.0);
        for (i, (triangle, _)) in border.iter().enumerate() {
            let own = solid.cross(&solid.triangles[*triangle as usize]);
            let share = points[i].distance(points[ahead(i)]);
            agreement += own.normalize_or_zero().dot(normal) * share;
            length += share;
        }
        Self {
            width: width(&points),
            facing: agreement / length.max(f64::MIN_POSITIVE),
            border,
            places,
            points,
            normal,
        }
    }

    /// Whether a point is in the hole, seen along its normal.
    fn holds(&self, point: DVec3) -> bool {
        let side = self.normal.any_orthonormal_vector();
        let up = self.normal.cross(side);
        let flat = |p: DVec3| DVec2::new((p - point).dot(side), (p - point).dot(up));
        let count = self.points.len();
        let crossed = (0..count).filter(|i| {
            let (a, b) = (flat(self.points[*i]), flat(self.points[(*i + 1) % count]));
            (a.y > 0.0) != (b.y > 0.0) && a.x + (b.x - a.x) * a.y / (a.y - b.y) > 0.0
        });
        crossed.count() % 2 == 1
    }
}

/// For each hole whether it is a rim of a wall, such as that of a pipe whose
/// end is missing: in about the same plane lies the rim of the other side, and
/// two lids would cover each other. Only holes with up to `limit` edges count.
fn walls(holes: &[Hole], limit: usize) -> Vec<bool> {
    let is_rim = |hole: &Hole| {
        hole.points.len() >= 3 && hole.facing.abs() < 0.5 && hole.normal != DVec3::ZERO
    };
    let rims: Vec<usize> = (0..holes.len()).filter(|i| is_rim(&holes[*i])).collect();
    let boxes: Vec<Bounds> = rims
        .iter()
        .map(|i| around(holes[*i].points.iter().copied()))
        .collect();
    let tree = Tree::new(&boxes);
    let mut walls = vec![false; holes.len()];
    for (outer, bounds) in rims.iter().zip(&boxes) {
        let hole = &holes[*outer];
        tree.any(*bounds, |rim| {
            let inner = rims[rim as usize];
            let other = &holes[inner];
            let to = (other.points[0] - hole.points[0]).dot(hole.normal);
            let small = hole.points.len().min(other.points.len()) <= limit;
            if inner != *outer
                && small
                && !(walls[*outer] && walls[inner])
                && other.width < 0.99 * hole.width
                && other.normal.dot(hole.normal) < -0.8
                && to.abs() < 0.1 * hole.width
                && other.points.iter().all(|point| hole.holds(*point))
            {
                (walls[*outer], walls[inner]) = (true, true);
            }
            false
        });
    }
    walls
}

/// The triangles of a mesh, to see what new ones would cross.
struct Surface {
    /// Each with the number of its first triangle: the mesh, then the filled
    /// holes, from larger to smaller ones.
    trees: Vec<(u32, u32, Tree)>,
}

impl Surface {
    fn new(solid: &Solid) -> Self {
        let mut surface = Self { trees: Vec::new() };
        surface.add(solid, 0);
        surface
    }

    /// Adds the triangles from the given one on.
    fn add(&mut self, solid: &Solid, first: usize) {
        let mut first = first as u32;
        let end = solid.triangles.len() as u32;
        // Those of about the same size become one, so that there are few.
        while let Some((start, count, _)) = self.trees.last() {
            if *count > 2 * (end - first) {
                break;
            }
            first = *start;
            self.trees.pop();
        }
        let triangles = solid.triangles[first as usize..].iter();
        let corners = triangles.map(|t| solid.corners(t).map(|corner| corner.as_dvec3()));
        let boxes: Vec<Bounds> = corners.map(around).collect();
        self.trees.push((first, end - first, Tree::new(&boxes)));
    }

    /// Whether the surface over a hole would cut through the mesh. Loose
    /// scraps within the hole do not count.
    fn is_crossed(
        &self,
        solid: &Solid,
        hole: &Hole,
        patch: &Patch,
        widths: &[(f64, bool)],
    ) -> bool {
        let count = hole.points.len();
        let point = |i: usize| match i.checked_sub(count) {
            None => hole.points[i],
            Some(i) => patch.points[i].0,
        };
        patch.triangles.iter().any(|new| {
            let corners = new.map(point);
            let bounds = around(corners);
            self.trees.iter().any(|(first, _, tree)| {
                tree.any(bounds, |item| {
                    let index = (first + item) as usize;
                    let scrap = widths.get(index);
                    if scrap.is_some_and(|(width, is_open)| *is_open && *width < hole.width) {
                        return false;
                    }
                    let old = &solid.triangles[index];
                    let places = new.iter().filter_map(|i| hole.places.get(*i));
                    // Beside an edge it has too, it goes on from there.
                    places.filter(|place| old.places.contains(place)).count() < 2
                        && cross_each_other(
                            &corners,
                            &solid.corners(old).map(|corner| corner.as_dvec3()),
                        )
                })
            })
        })
    }
}

/// Whether an edge of one triangle goes through the other one. Touching, and
/// lying in one plane, does not count.
fn cross_each_other(one: &[DVec3; 3], two: &[DVec3; 3]) -> bool {
    let far = one.iter().chain(two).map(|p| p.abs().max_element());
    let close = far.fold(0.0, f64::max) * 4e-7;
    let goes_through = |triangle: &[DVec3; 3], from: DVec3, to: DVec3| {
        let [a, b, c] = *triangle;
        let normal = (b - a).cross(c - a);
        let area = normal.length_squared();
        let above = [from, to].map(|p| (p - a).dot(normal));
        let limit = close * area.sqrt();
        if (above[0] > 0.0) == (above[1] > 0.0) || above.iter().any(|way| way.abs() <= limit) {
            return false;
        }
        let at = from.lerp(to, above[0] / (above[0] - above[1]));
        [(a, b), (b, c), (c, a)]
            .into_iter()
            .all(|(a, b)| (b - a).cross(at - a).dot(normal) > 1e-6 * area)
    };
    let through = |triangle, [a, b, c]: &[DVec3; 3]| {
        [(a, b), (b, c), (c, a)]
            .into_iter()
            .any(|(from, to)| goes_through(triangle, *from, *to))
    };
    through(one, two) || through(two, one)
}

/// A closed part.
struct Shell {
    piece: Vec<(u32, bool)>,
    /// Where its triangles start in the list of all.
    first: usize,
    bounds: Bounds,
    /// Whether its inside is out and no normals say that it should be.
    may_turn: bool,
    /// A point just within its end along `ASKEW`.
    top: DVec3,
}

/// A direction in which a line hardly ever meets an edge.
const ASKEW: DVec3 = DVec3::new(0.571, 0.307, 0.761);

fn top(triangles: &[(u32, [DVec3; 3])]) -> DVec3 {
    let corners = triangles.iter().flat_map(|(_, corners)| *corners);
    let top = corners.clone();
    let top = top.max_by(|a, b| a.dot(ASKEW).total_cmp(&b.dot(ASKEW)));
    let middle = corners.sum::<DVec3>() / (3 * triangles.len()).max(1) as f64;
    top.unwrap_or(middle).lerp(middle, 1e-3)
}

/// The shells that must turn: those whose inside is out and that lie in an
/// even number of others. `triangles` come with the shell they belong to.
fn inside_out(shells: &[Shell], triangles: &[(u32, [DVec3; 3])]) -> Vec<usize> {
    /// Shells and triangles looked at before the tree.
    const FEW: usize = 64;
    if !shells.iter().any(|shell| shell.may_turn) {
        return Vec::new();
    }
    // The largest first: what lies around a shell comes before it.
    let size = |index: &usize| shells[*index].bounds.0.distance(shells[*index].bounds.1);
    let mut order: Vec<usize> = (0..shells.len()).collect();
    order.sort_by(|a, b| size(b).total_cmp(&size(a)));
    let boxes: Vec<Bounds> = triangles.iter().map(|(_, t)| around(*t)).collect();
    let tree = Tree::new(&boxes);
    let mut depths: Vec<Option<usize>> = vec![None; shells.len()];
    let mut wrong = Vec::new();
    for (place, index) in order.iter().copied().enumerate() {
        let shell = &shells[index];
        let may_hold = |other: usize| {
            let ((low, high), (l, h)) = (shell.bounds, shells[other].bounds);
            other != index && l.cmple(low).all() && h.cmpge(high).all()
        };
        // The next larger one around it tells the depth. In shells within
        // shells, whose boxes all overlap, the tree would look at each.
        let larger = order[place.saturating_sub(FEW)..place].iter().rev();
        let next = larger
            .copied()
            .filter(|other| may_hold(*other))
            .find_map(|index| {
                let other = &shells[index];
                if other.piece.len() > FEW {
                    return Some(None);
                }
                let own = &triangles[other.first..other.first + other.piece.len()];
                let met = own.iter().filter(|(_, t)| is_met(shell.top, t));
                (met.count() % 2 == 1).then_some(depths[index])
            });
        let depth = next.flatten().map(|depth| depth + 1);
        let depth = depth.unwrap_or_else(|| {
            // Those the line passes an odd number of times are around.
            let mut passed: HashSet<u32> = HashSet::new();
            tree.along(shell.top, ASKEW, |item| {
                let (other, corners) = &triangles[item as usize];
                if may_hold(*other as usize) && is_met(shell.top, corners) && !passed.insert(*other)
                {
                    passed.remove(other);
                }
            });
            passed.len()
        });
        depths[index] = Some(depth);
        if shell.may_turn && depth.is_multiple_of(2) {
            wrong.push(index);
        }
    }
    wrong
}

/// Whether a line along `ASKEW` from a point meets a triangle.
fn is_met(point: DVec3, [a, b, c]: &[DVec3; 3]) -> bool {
    let (ab, ac) = (*b - *a, *c - *a);
    let p = ASKEW.cross(ac);
    let determinant = ab.dot(p);
    if determinant == 0.0 {
        return false;
    }
    let to = point - *a;
    let u = to.dot(p) / determinant;
    let q = to.cross(ab);
    let v = ASKEW.dot(q) / determinant;
    u >= 0.0 && v >= 0.0 && u + v <= 1.0 && ac.dot(q) / determinant > 0.0
}

/// About the largest distance between two points: from the first to the
/// farthest, and from there to the farthest again.
fn width(points: &[DVec3]) -> f64 {
    let farthest = |from: DVec3| {
        points
            .iter()
            .copied()
            .max_by(|a, b| {
                from.distance_squared(*a)
                    .total_cmp(&from.distance_squared(*b))
            })
            .unwrap_or(from)
    };
    let one = farthest(points.first().copied().unwrap_or_default());
    one.distance(farthest(one))
}

/// Covers a closed line of points with triangles by cutting off corners, the
/// best shaped first. `taken` tells which corners an edge connects already.
fn triangulate(
    points: &[DVec3],
    normal: DVec3,
    taken: impl Fn(usize, usize) -> bool,
) -> Option<Vec<[usize; 3]>> {
    let side = normal.try_normalize()?.any_orthonormal_vector();
    let up = normal.cross(side);
    let flat: Vec<DVec2> = points
        .iter()
        .map(|point| DVec2::new(point.dot(side), point.dot(up)))
        .collect();
    let mut left: Vec<usize> = (0..points.len()).collect();
    let mut triangles = Vec::with_capacity(points.len().saturating_sub(2));
    let turn = |a: usize, b: usize, c: usize| (flat[b] - flat[a]).perp_dot(flat[c] - flat[a]);
    while left.len() > 3 {
        let count = left.len();
        let mut best: Option<(f64, usize)> = None;
        for i in 0..count {
            let [a, b, c] = [
                left[(i + count - 1) % count],
                left[i],
                left[(i + 1) % count],
            ];
            if turn(a, b, c) <= 0.0
                || taken(a, c)
                || is_flat([a, b, c].map(|p| points[p].as_vec3()))
            {
                continue;
            }
            let inside = |p: &usize| {
                ![a, b, c].contains(p)
                    && turn(a, b, *p) >= 0.0
                    && turn(b, c, *p) >= 0.0
                    && turn(c, a, *p) >= 0.0
            };
            // The angle at the corner that goes, the sharpest first.
            let sharp = (points[a] - points[b])
                .normalize_or_zero()
                .dot((points[c] - points[b]).normalize_or_zero());
            if best.is_none_or(|(known, _)| sharp > known) && !left.iter().any(inside) {
                best = Some((sharp, i));
            }
        }
        let (_, i) = best?;
        triangles.push([
            left[(i + count - 1) % count],
            left[i],
            left[(i + 1) % count],
        ]);
        left.remove(i);
    }
    let last = <[usize; 3]>::try_from(left).ok()?;
    if is_flat(last.map(|p| points[p].as_vec3())) {
        return None;
    }
    triangles.push(last);
    Some(triangles)
}
