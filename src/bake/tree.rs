//! The original's triangles, searched by ray and by distance.

use std::sync::atomic::{AtomicBool, Ordering};

use glam::{DVec3, Vec3};

use crate::surface::closest_point;

const LEAF: usize = 4;

/// Slots tried for each split.
const BINS: usize = 16;

/// Nodes above this depth are split where it saves most work, those below in
/// the middle, so that no input makes a tree deeper than [`STACK`].
const SPLIT_DEPTH: usize = 48;

/// Room for the open nodes of a search: one for each level.
const STACK: usize = 96;

/// Triangles a [limited](Tree::limited) search tests. Models have far fewer
/// in one place; in a stack of nearly equal ones any will do.
const MOST: usize = 1 << 13;

/// The same where a good part of the surface is such a stack.
const FEW: usize = 1 << 8;

/// Searches that look for stacks.
const PROBES: usize = 512;

/// A triangle of the original.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Triangle {
    pub corner: Vec3,
    /// From the first corner to the second and the third.
    pub sides: [Vec3; 2],
    pub id: u32,
    /// What it belongs to, and the kind of its surface, below 32; rays can be
    /// limited to some.
    pub group: u32,
    pub kind: u8,
    /// How it stops light.
    pub shade: Shade,
}

/// The triangles a search looks at.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Only {
    /// One group; `None` for all.
    pub group: Option<u32>,
    /// A bit for each kind.
    pub kinds: u32,
}

impl Only {
    pub const ALL: Self = Self {
        group: None,
        kinds: u32::MAX,
    };

    fn skips(&self, triangle: &Triangle) -> bool {
        self.group.is_some_and(|group| group != triangle.group)
            || self.kinds >> triangle.kind & 1 == 0
    }
}

/// How a triangle stops light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shade {
    Full,
    /// Where its texture is opaque.
    Cut,
    None,
}

impl Triangle {
    /// Its normal, not of unit length.
    pub fn cross(&self) -> Vec3 {
        self.sides[0].cross(self.sides[1])
    }

    /// The place of a hit.
    pub fn at(&self, hit: &Hit) -> Vec3 {
        self.corner + self.sides[0] * hit.u + self.sides[1] * hit.v
    }

    fn center(&self) -> Vec3 {
        self.corner + (self.sides[0] + self.sides[1]) / 3.0
    }

    fn bounds(&self) -> (Vec3, Vec3) {
        let [a, b, c] = [
            self.corner,
            self.corner + self.sides[0],
            self.corner + self.sides[1],
        ];
        (a.min(b).min(c), a.max(b).max(c))
    }

    /// Where a line meets it: the way along the line, and the shares of the
    /// second and third corner.
    fn meet(&self, origin: Vec3, direction: Vec3) -> Option<(f32, f32, f32)> {
        /// Rays pass between two triangles no more than this far outside.
        const EDGE: f32 = -1e-5;
        let [ab, ac] = self.sides;
        let p = direction.cross(ac);
        let determinant = ab.dot(p);
        if determinant == 0.0 {
            return None;
        }
        let inverse = 1.0 / determinant;
        let to = origin - self.corner;
        let u = to.dot(p) * inverse;
        let q = to.cross(ab);
        let v = direction.dot(q) * inverse;
        if !(u >= EDGE && v >= EDGE && u + v <= 1.0 - EDGE) {
            return None;
        }
        Some((ac.dot(q) * inverse, u, v))
    }
}

#[derive(Debug, Clone, Copy)]
struct Node {
    low: Vec3,
    /// First triangle of a leaf, else the second child; the first follows its
    /// parent.
    start: u32,
    high: Vec3,
    /// Triangles of a leaf, 0 for an inner node.
    count: u32,
}

/// Where a search ended.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hit {
    /// Index into [`Tree::triangles`].
    pub triangle: u32,
    /// Shares of the second and third corner.
    pub u: f32,
    pub v: f32,
    /// Distance, below zero against the direction of the ray.
    pub distance: f32,
}

/// Triangles with a bounding volume hierarchy over them.
#[derive(Debug)]
pub(crate) struct Tree {
    pub triangles: Vec<Triangle>,
    nodes: Vec<Node>,
    /// Triangles a search tests before it takes the best so far.
    most: usize,
    crowded: AtomicBool,
}

impl Tree {
    pub fn new(mut triangles: Vec<Triangle>) -> Self {
        triangles.retain(|t| {
            let (low, high) = t.bounds();
            low.is_finite() && high.is_finite()
        });
        let mut nodes = Vec::with_capacity(triangles.len());
        if !triangles.is_empty() {
            build(&mut triangles, 0, 0, &mut nodes);
        }
        Self {
            triangles,
            nodes,
            most: usize::MAX,
            crowded: AtomicBool::new(false),
        }
    }

    /// Ends searches that meet very many triangles, so that crowds of them in
    /// one place cannot stall them.
    pub fn limited(mut self) -> Self {
        self.most = MOST;
        // From points spread evenly over the surface.
        let area = |t: &Triangle| f64::from(t.cross().length());
        let step = self.triangles.iter().map(area).sum::<f64>() / PROBES as f64;
        let (mut sum, mut next, mut stalled) = (0.0, step / 2.0, 0);
        for triangle in &self.triangles {
            sum += area(triangle);
            if sum > next {
                next = sum + step;
                let middle = triangle.corner + (triangle.sides[0] + triangle.sides[1]) / 3.0;
                self.closest(middle, None, Only::ALL);
                stalled += usize::from(self.crowded.swap(false, Ordering::Relaxed));
            }
        }
        if stalled > PROBES / 16 {
            self.most = FEW;
        }
        self
    }

    /// Whether a search ended early.
    pub fn is_crowded(&self) -> bool {
        self.crowded.load(Ordering::Relaxed)
    }

    /// The nearest triangle along a line through `origin` whose front faces
    /// along the direction, at most the given ways behind and ahead.
    pub fn along(
        &self,
        origin: Vec3,
        direction: Vec3,
        [behind, ahead]: [f32; 2],
        only: Only,
    ) -> Option<Hit> {
        let slabs = Slabs::new(origin, direction);
        let mut best: Option<Hit> = None;
        let mut nearest = behind.max(ahead);
        let entry = |node: &Node, most: f32| {
            let (from, to) = slabs.range(node);
            let near = from.max(-to).max(0.0);
            (from <= to && near <= most).then_some(near)
        };
        self.search(
            |node, most| entry(node, *most),
            &mut nearest,
            |index, triangle, nearest| {
                if only.skips(triangle) {
                    return false;
                }
                let Some((distance, u, v)) = triangle.meet(origin, direction) else {
                    return false;
                };
                if (-behind..=ahead).contains(&distance)
                    && distance.abs() <= *nearest
                    && best.is_none_or(|b| distance.abs() < b.distance.abs())
                    && triangle.cross().dot(direction) > 0.0
                {
                    *nearest = distance.abs();
                    best = Some(Hit {
                        triangle: index,
                        u,
                        v,
                        distance,
                    });
                }
                false
            },
        );
        best
    }

    /// The point nearest to `point`, among triangles that face along
    /// `facing` when it is given.
    pub fn closest(&self, point: Vec3, facing: Option<Vec3>, only: Only) -> Option<Hit> {
        let precise = point.as_dvec3();
        let mut best: Option<(u32, DVec3)> = None;
        let mut nearest = f32::INFINITY;
        self.search(
            |node, most| {
                let near = point.distance_squared(point.clamp(node.low, node.high));
                (near <= *most).then_some(near)
            },
            &mut nearest,
            |index, triangle, nearest| {
                if only.skips(triangle)
                    || facing.is_some_and(|facing| triangle.cross().dot(facing) <= 0.0)
                {
                    return false;
                }
                let [ab, ac] = triangle.sides;
                let corners = [triangle.corner, triangle.corner + ab, triangle.corner + ac];
                let found = closest_point(precise, &corners);
                let distance = found.distance_squared(precise) as f32;
                if distance < *nearest {
                    *nearest = distance;
                    best = Some((index, found));
                }
                false
            },
        );
        let (index, found) = best?;
        // The shares of the corners at that point.
        let triangle = &self.triangles[index as usize];
        let [ab, ac] = triangle.sides.map(|side| side.as_dvec3());
        let to = found - triangle.corner.as_dvec3();
        let (bb, bc, cc) = (ab.dot(ab), ab.dot(ac), ac.dot(ac));
        let (tb, tc) = (to.dot(ab), to.dot(ac));
        let determinant = bb * cc - bc * bc;
        let (u, v) = if determinant > 0.0 {
            (
                (cc * tb - bc * tc) / determinant,
                (bb * tc - bc * tb) / determinant,
            )
        } else {
            (0.0, 0.0)
        };
        Some(Hit {
            triangle: index,
            u: u.clamp(0.0, 1.0) as f32,
            v: v.clamp(0.0, 1.0) as f32,
            distance: nearest.sqrt(),
        })
    }

    /// Whether anything `stops` a ray before `length`.
    pub fn is_blocked(
        &self,
        origin: Vec3,
        direction: Vec3,
        mut length: f32,
        stops: impl Fn(Hit) -> bool,
    ) -> bool {
        let slabs = Slabs::new(origin, direction);
        self.search(
            |node, most| {
                let (from, to) = slabs.range(node);
                (from <= to && to > 0.0 && from <= *most).then_some(from)
            },
            &mut length,
            |index, triangle, length| {
                if triangle.shade == Shade::None {
                    return false;
                }
                let Some((distance, u, v)) = triangle.meet(origin, direction) else {
                    return false;
                };
                let hit = Hit {
                    triangle: index,
                    u,
                    v,
                    distance,
                };
                distance > 0.0
                    && distance < *length
                    && (triangle.shade == Shade::Full || stops(hit))
            },
        )
    }

    /// Visits triangles, near nodes first. `near` gives the distance of a
    /// node, `None` to skip it. Ends and returns true when `visit` does.
    fn search(
        &self,
        near: impl Fn(&Node, &f32) -> Option<f32>,
        limit: &mut f32,
        mut visit: impl FnMut(u32, &Triangle, &mut f32) -> bool,
    ) -> bool {
        let Some(root) = self.nodes.first().and_then(|root| near(root, limit)) else {
            return false;
        };
        let mut open = [(0u32, 0.0f32); STACK];
        open[0] = (0, root);
        let mut count = 1;
        let mut tested = 0;
        while count > 0 {
            count -= 1;
            let (mut index, distance) = open[count];
            if distance > *limit {
                continue;
            }
            loop {
                let node = &self.nodes[index as usize];
                if node.count > 0 {
                    tested += node.count as usize;
                    if tested > self.most {
                        self.crowded.store(true, Ordering::Relaxed);
                        return false;
                    }
                    let start = node.start as usize;
                    let triangles = &self.triangles[start..start + node.count as usize];
                    for (offset, triangle) in triangles.iter().enumerate() {
                        if visit((start + offset) as u32, triangle, limit) {
                            return true;
                        }
                    }
                    break;
                }
                let children = [index + 1, node.start];
                let distances = children.map(|child| near(&self.nodes[child as usize], limit));
                match distances {
                    [Some(a), Some(b)] => {
                        let (first, second) = if b < a { (1, 0) } else { (0, 1) };
                        if count < STACK {
                            open[count] = (children[second], if second == 1 { b } else { a });
                            count += 1;
                        }
                        index = children[first];
                    }
                    [Some(_), None] => index = children[0],
                    [None, Some(_)] => index = children[1],
                    [None, None] => break,
                }
            }
        }
        false
    }
}

/// A ray prepared for meeting boxes.
struct Slabs {
    origin: Vec3,
    inverse: Vec3,
}

impl Slabs {
    fn new(origin: Vec3, direction: Vec3) -> Self {
        // Never zero, so that no infinity meets a zero.
        let steep = |v: f32| {
            if v.abs() < 1e-12 {
                1e-12f32.copysign(v)
            } else {
                v
            }
        };
        Self {
            origin,
            inverse: 1.0 / Vec3::from_array(direction.to_array().map(steep)),
        }
    }

    fn range(&self, node: &Node) -> (f32, f32) {
        let a = (node.low - self.origin) * self.inverse;
        let b = (node.high - self.origin) * self.inverse;
        // Rounding must not lose a flat box.
        let from = a.min(b).max_element();
        let to = a.max(b).min_element();
        (from - from.abs() * 1e-6, to + to.abs() * 1e-6)
    }
}

fn build(triangles: &mut [Triangle], offset: u32, depth: usize, nodes: &mut Vec<Node>) -> u32 {
    let index = nodes.len();
    let around = |triangles: &[Triangle]| {
        let start = (Vec3::INFINITY, Vec3::NEG_INFINITY);
        triangles.iter().fold(start, |(low, high), triangle| {
            let (a, b) = triangle.bounds();
            (low.min(a), high.max(b))
        })
    };
    let (low, high) = around(triangles);
    nodes.push(Node {
        low,
        high,
        start: offset,
        count: triangles.len() as u32,
    });
    if triangles.len() <= LEAF {
        return index as u32;
    }
    let middle = split(triangles, depth);
    let (first, second) = triangles.split_at_mut(middle);
    build(first, offset, depth + 1, nodes);
    let second = build(second, offset + middle as u32, depth + 1, nodes);
    nodes[index].start = second;
    nodes[index].count = 0;
    index as u32
}

/// Orders the triangles so that two compact halves meet at the returned
/// place, where a ray has to visit the fewest.
fn split(triangles: &mut [Triangle], depth: usize) -> usize {
    let (mut low, mut high) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
    for triangle in triangles.iter() {
        low = low.min(triangle.center());
        high = high.max(triangle.center());
    }
    let axis = (high - low).max_position();
    let half = triangles.len() / 2;
    let length = high[axis] - low[axis];
    if depth < SPLIT_DEPTH && length > 0.0 {
        let bin = |triangle: &Triangle| {
            let place = (triangle.center()[axis] - low[axis]) / length * BINS as f32;
            (place as usize).min(BINS - 1)
        };
        let mut bins = [(0usize, Vec3::INFINITY, Vec3::NEG_INFINITY); BINS];
        for triangle in triangles.iter() {
            let (count, low, high) = &mut bins[bin(triangle)];
            let (a, b) = triangle.bounds();
            (*count, *low, *high) = (*count + 1, low.min(a), high.max(b));
        }
        let area = |low: Vec3, high: Vec3| {
            let d = (high - low).max(Vec3::ZERO);
            d.x * d.y + d.y * d.z + d.z * d.x
        };
        // What the bins up to each one cost, from both ends.
        let sweep = |order: &mut dyn Iterator<Item = usize>| {
            let mut costs = [0.0; BINS];
            let (mut count, mut low, mut high) = (0, Vec3::INFINITY, Vec3::NEG_INFINITY);
            for bin in order {
                count += bins[bin].0;
                (low, high) = (low.min(bins[bin].1), high.max(bins[bin].2));
                costs[bin] = if count > 0 {
                    area(low, high) * count as f32
                } else {
                    0.0
                };
            }
            costs
        };
        let (before, after) = (sweep(&mut (0..BINS)), sweep(&mut (0..BINS).rev()));
        let cost = |cut: &usize| before[*cut - 1] + after[*cut];
        let cut = (1..BINS).min_by(|a, b| cost(a).total_cmp(&cost(b)));
        if let Some(cut) = cut {
            let mut middle = 0;
            for i in 0..triangles.len() {
                if bin(&triangles[i]) < cut {
                    triangles.swap(i, middle);
                    middle += 1;
                }
            }
            if middle > 0 && middle < triangles.len() {
                return middle;
            }
        }
    }
    triangles.select_nth_unstable_by(half, |a, b| {
        a.center()[axis]
            .total_cmp(&b.center()[axis])
            .then(a.id.cmp(&b.id))
    });
    half
}
