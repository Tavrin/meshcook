//! Keeps the two sides of thin plates apart.
//!
//! The simplifier only knows how far a surface moves. A pane thinner than
//! that distance can lose its thickness: both sides land in one plane and
//! flicker. So the result is searched for sides that lie on top of each other
//! though they were apart. Where there are some, the vertices they strayed
//! from most are pinned, and the mesh is simplified again to the same number
//! of triangles, or a few more when that is not enough.

use std::collections::{BTreeMap, BTreeSet};

use glam::Vec3;
use meshoptimizer_rs::VertexFlags;

use super::{Freedom, Geometries, Geometry, Level, Target};
use crate::bake::tree::{Only, Shade, Tree, Triangle};
use crate::edit::places;
use crate::error::Result;
use crate::surface::parallel_chunks;

/// How often vertices are pinned at most.
const ROUNDS: usize = 10;

/// From this round on more vertices are pinned, and two in a hundred triangles
/// more than asked are allowed.
const HARDER: usize = 5;

/// How many rounds in a row may bring nothing.
const PATIENCE: usize = 2;

/// Triangles can lie on each other when the cosine between them is below this.
const FLAT: f32 = -0.9;

/// Sides belong together when the cosine is below this: thin rods are plates
/// too.
const OPPOSITE: f32 = -0.3;

/// Sides lie on top of each other when no more than this share of their
/// distance is left.
const LEFT: f32 = 0.1;

/// Where no sides lie on top of each other, those with no more than this share
/// of their distance are moved apart too.
const CLOSE: f32 = 0.2;

/// The deviation may grow by this factor when plates are mended.
const WORSE: f64 = 1.5;

/// Sides closer than this share of the size were never apart.
const TOGETHER: f32 = 1e-5;

/// Shares of a triangle's sides: the points that are tried.
const POINTS: [[f32; 2]; 4] = [
    [1.0 / 3.0, 1.0 / 3.0],
    [1.0 / 6.0, 1.0 / 6.0],
    [2.0 / 3.0, 1.0 / 6.0],
    [1.0 / 6.0, 2.0 / 3.0],
];

/// Triangles that lie on others, each with a triangle of the original there.
type Fallen = BTreeMap<u32, u32>;

impl Geometries {
    /// Simplifies `from` until the file has as many triangles as asked, or
    /// every mesh is as far from its original as allowed. The two sides of
    /// thin plates stay apart where that many triangles can do it. The result
    /// only uses vertices of `from`.
    pub fn reduce(&self, from: &Level, target: Target) -> Result<Level> {
        let level = self.reduce_all(from, target)?;
        if level.triangles == from.triangles {
            return Ok(level);
        }
        let freedoms = self.freedoms(target);
        let parts = self.each(|index, geometry| {
            let (from, result) = (&from.indices[index], &level.indices[index]);
            geometry.part(from, result, target, &freedoms)
        })?;
        let touching = parts.iter().map(|part| part.1).sum();
        let parts = parts.into_iter().map(|part| part.0).collect();
        let mended = self.level(parts);
        let asked = target.triangles.max(level.triangles);
        Ok(Level {
            touching,
            extra: mended.triangles.saturating_sub(asked),
            ..mended
        })
    }
}

impl Level {
    /// What to say when thin parts took more triangles, and when their sides
    /// still lie on each other.
    pub fn plate_notes(&self) -> impl Iterator<Item = String> {
        let extra = (self.extra > 0).then(|| {
            format!(
                "{} additional triangles keep the sides of thin parts apart",
                self.extra
            )
        });
        let touching = (self.touching > 0).then(|| {
            format!(
                "both sides of thin parts meet in {} triangles, which may flicker; more \
                 triangles keep them apart",
                self.touching
            )
        });
        extra.into_iter().chain(touching)
    }
}

impl Geometry {
    /// Mends plates of a simplified mesh. Returns it with its deviation, and
    /// the number of triangles that still lie on others.
    fn part(
        &self,
        from: &[u32],
        result: &[u32],
        target: Target,
        freedoms: &[Freedom],
    ) -> Result<((Vec<u32>, f64), usize)> {
        let share = self.deviation(result);
        let mut best = ((result.to_vec(), share), 0);
        if result.len() == from.len() || !(share.is_finite() && share > 0.0) {
            return Ok(best);
        }
        let limit = (share * WORSE).min(target.max_deviation).max(share);
        let mut original = None;
        let mut tree = self.tree(result);
        let (mut fallen, mut rank) = self.worst(&tree, share, &mut original);
        let (start, mut lowest) = (rank, rank);
        best.1 = rank.0;
        let mut current = share;
        let mut flags = self.flags.clone();
        let mut place = Vec::new();
        let mut pinned = BTreeSet::new();
        // The fewest so far, and the rounds since then.
        let (mut least, mut idle) = (rank, 0);
        // What did not reach the number of triangles once will not with more
        // pins either.
        let mut freedoms = freedoms.iter().peekable();
        for round in 0..ROUNDS {
            if fallen.is_empty() || idle == PATIENCE {
                break;
            }
            if place.is_empty() {
                place = places(&self.positions);
            }
            let mut pins = self.strayed(from, &tree, &fallen, current, &place);
            for (triangle, original) in &fallen {
                // Where no vertex strayed, or it did not help.
                if round >= HARDER || !pins.contains_key(triangle) {
                    let corners = &self.indices[*original as usize * 3..][..3];
                    let corners = corners.iter().map(|vertex| place[*vertex as usize]);
                    pins.entry(*triangle).or_default().extend(corners);
                }
            }
            let pins: BTreeSet<u32> = pins.into_values().flatten().collect();
            let known = pinned.len();
            pinned.extend(pins);
            if pinned.len() == known {
                if round >= HARDER {
                    break;
                }
                continue;
            }
            for (flags, place) in flags.iter_mut().zip(&place) {
                if pinned.contains(place) {
                    *flags |= VertexFlags::LOCK;
                }
            }
            // A few triangles more are allowed when nothing else helps.
            let count = match round < HARDER {
                true => result.len(),
                false => result.len() / 3 * 51 / 50 * 3,
            };
            let mut next = None;
            while let Some(freedom) = freedoms.peek() {
                let (indices, _) = self.simplify(from, &flags, count, f64::MAX, **freedom)?;
                if indices.len() <= count {
                    next = Some(indices);
                    break;
                }
                freedoms.next();
            }
            // Pins may need more triangles than there are.
            let Some(indices) = next else { break };
            current = self.deviation(&indices);
            tree = self.tree(&indices);
            (fallen, rank) = self.worst(&tree, current, &mut original);
            idle = if rank < least { 0 } else { idle + 1 };
            least = least.min(rank);
            // Moving sides apart costs exactness elsewhere.
            let helps = match start {
                (0, close) => rank.0 == 0 && rank.1 <= close / 2,
                (lying, _) => rank.0 <= lying / 2,
            };
            if current <= limit && rank < lowest && helps {
                lowest = rank;
                best = ((indices, current), rank.0);
            }
        }
        Ok(best)
    }

    fn tree(&self, indices: &[u32]) -> Tree {
        let corners = indices.as_chunks::<3>().0.iter().enumerate();
        let triangles = corners.map(|(index, corners)| {
            let [a, b, c] = corners.map(|v| Vec3::from_array(self.positions[v as usize]));
            Triangle {
                corner: a,
                sides: [b - a, c - a],
                id: index as u32,
                group: 0,
                kind: 0,
                shade: Shade::Full,
            }
        });
        Tree::new(triangles.collect())
    }

    /// The triangles that lie on others, or, when there are none, those that
    /// are close to others. Also how many there are of both kinds: a result
    /// is better when this is lower.
    fn worst(
        &self,
        tree: &Tree,
        share: f64,
        original: &mut Option<Tree>,
    ) -> (Fallen, (usize, usize)) {
        let fallen = self.fallen(tree, share, original, LEFT);
        if !fallen.is_empty() {
            let count = fallen.len();
            return (fallen, (count, usize::MAX));
        }
        let close = self.fallen(tree, share, original, CLOSE);
        let count = close.len();
        (close, (0, count))
    }

    /// The triangles that kept no more than the share `left` of their distance
    /// to one facing the opposite way, and those that went through to the
    /// other side; each with one of the original there. The surface moved by
    /// no more than `share` of the size, so sides came closer by no more than
    /// twice that.
    fn fallen(&self, tree: &Tree, share: f64, original: &mut Option<Tree>, left: f32) -> Fallen {
        let most = (share * self.size) as f32 * 2.0;
        let near = most * left / (1.0 - left);
        let close = parallel_chunks(&tree.triangles, |triangles| {
            let mut close = Vec::new();
            for triangle in triangles {
                let Some(normal) = triangle.cross().try_normalize() else {
                    continue;
                };
                for [u, v] in POINTS {
                    let point = triangle.corner + triangle.sides[0] * u + triangle.sides[1] * v;
                    let other = opposite(tree, point, normal, [most; 2], FLAT);
                    if let Some((depth, other)) = other.filter(|(depth, _)| *depth <= near) {
                        close.push(([triangle.id, other], point, normal, depth));
                    }
                }
            }
            close
        });
        if close.is_empty() {
            return Fallen::new();
        }
        let original = original.get_or_insert_with(|| self.tree(&self.indices));
        let pairs = parallel_chunks(&close, |close| {
            let fell = |(ids, point, normal, depth): &([u32; 2], Vec3, Vec3, f32)| {
                let hit = original.closest(*point, Some(*normal), Only::ALL)?;
                let own = &original.triangles[hit.triangle as usize];
                let start = own.at(&hit);
                let is_near = |most: [f32; 2]| {
                    let other = opposite(original, start, *normal, most, OPPOSITE);
                    other.is_some()
                };
                let room = (depth.abs() / left).max(self.size as f32 * TOGETHER);
                let together = depth.abs() <= near && !is_near([room; 2]);
                // Behind it before, in front of it now.
                let through = || *depth < 0.0 && !is_near([most, 0.0]) && is_near([0.0, most]);
                if !(together || through()) {
                    return None;
                }
                let other = original.closest(*point, Some(-*normal), Only::ALL)?;
                let other = original.triangles[other.triangle as usize].id;
                Some([(ids[0], own.id), (ids[1], other)])
            };
            close.iter().filter_map(fell).flatten().collect()
        });
        pairs.into_iter().collect()
    }

    /// For each of the `fallen` triangles the place of the vertex that is
    /// farthest from it, among those it stands for.
    fn strayed(
        &self,
        from: &[u32],
        tree: &Tree,
        fallen: &Fallen,
        share: f64,
        place: &[u32],
    ) -> BTreeMap<u32, Vec<u32>> {
        /// Vertices closer than this share of the deviation did not stray.
        const STRAYED: f64 = 0.01;
        let mut seen = vec![false; self.positions.len()];
        let mut vertices = Vec::new();
        for corners in from.as_chunks::<3>().0 {
            let [a, b, c] = corners.map(|v| Vec3::from_array(self.positions[v as usize]));
            let normal = (b - a).cross(c - a);
            for vertex in corners {
                if !std::mem::replace(&mut seen[*vertex as usize], true) {
                    vertices.push((*vertex, normal));
                }
            }
        }
        let least = (share * self.size * STRAYED) as f32;
        let found = parallel_chunks(&vertices, |vertices| {
            let entry = |(vertex, normal): &(u32, Vec3)| {
                let point = Vec3::from_array(self.positions[*vertex as usize]);
                let hit = tree.closest(point, Some(*normal), Only::ALL)?;
                let triangle = tree.triangles[hit.triangle as usize].id;
                let strayed = hit.distance > least && fallen.contains_key(&triangle);
                strayed.then_some((triangle, hit.distance, place[*vertex as usize]))
            };
            vertices.iter().filter_map(entry).collect()
        });
        let mut farthest: BTreeMap<u32, (f32, u32)> = BTreeMap::new();
        for (triangle, distance, place) in found {
            let own = farthest.entry(triangle).or_insert((0.0, place));
            if distance > own.0 {
                *own = (distance, place);
            }
        }
        farthest
            .into_iter()
            .map(|(id, (_, place))| (id, vec![place]))
            .collect()
    }
}

/// How far the nearest triangle that faces the opposite way lies behind a
/// point, or in front of it when negative, and its number. `most` has the
/// limits in front and behind, `least` the largest cosine between both.
fn opposite(
    tree: &Tree,
    point: Vec3,
    normal: Vec3,
    most: [f32; 2],
    least: f32,
) -> Option<(f32, u32)> {
    let hit = tree.along(point, -normal, most, Only::ALL)?;
    let other = &tree.triangles[hit.triangle as usize];
    let faces = other.cross().normalize_or_zero().dot(normal);
    (faces < least).then_some((hit.distance, other.id))
}
