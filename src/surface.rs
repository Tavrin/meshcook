//! Distances to a triangle surface.

use glam::{DVec3, Vec3};

const LEAF: usize = 4;

/// Triangles with a bounding volume hierarchy over them.
#[derive(Debug)]
pub struct Surface {
    triangles: Vec<[Vec3; 3]>,
    nodes: Vec<Bounds>,
}

#[derive(Debug)]
struct Bounds {
    low: Vec3,
    high: Vec3,
    /// First triangle of a leaf, else the index of the second child; the
    /// first child follows its parent.
    start: u32,
    /// Triangles of a leaf, 0 for an inner node.
    count: u32,
}

impl Surface {
    /// Builds the hierarchy. Triangles with coordinates that are not finite
    /// are left out.
    pub fn new(mut triangles: Vec<[Vec3; 3]>) -> Self {
        triangles.retain(|t| t.iter().all(|corner| corner.is_finite()));
        let mut nodes = Vec::new();
        if !triangles.is_empty() {
            build(&mut triangles, 0, &mut nodes);
        }
        Self { triangles, nodes }
    }

    /// Whether there is no triangle.
    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty()
    }

    /// The triangles, reordered.
    pub fn triangles(&self) -> &[[Vec3; 3]] {
        &self.triangles
    }

    /// Distance from `point` to the surface; infinite when it is empty.
    pub fn distance(&self, point: Vec3) -> f32 {
        self.nearest(point.as_dvec3(), f64::INFINITY).sqrt() as f32
    }

    /// The squared distance, which must be known to be below `best`.
    fn nearest(&self, point: DVec3, mut best: f64) -> f64 {
        let mut open: Vec<(u32, f64)> = Vec::with_capacity(32);
        if !self.nodes.is_empty() {
            open.push((0, self.nodes[0].distance_squared(point)));
        }
        while let Some((index, near)) = open.pop() {
            if near >= best {
                continue;
            }
            let node = &self.nodes[index as usize];
            if node.count > 0 {
                let start = node.start as usize;
                for triangle in &self.triangles[start..start + node.count as usize] {
                    best = best.min(point.distance_squared(closest_point(point, triangle)));
                }
                continue;
            }
            let children = [index + 1, node.start]
                .map(|child| (child, self.nodes[child as usize].distance_squared(point)));
            // The nearer child is popped first.
            if children[0].1 < children[1].1 {
                open.extend([children[1], children[0]]);
            } else {
                open.extend(children);
            }
        }
        best
    }

    /// Points spread evenly over the area, at least one per triangle that is
    /// larger than its share. The same surface gives the same points.
    pub fn samples(&self, count: usize) -> Vec<Vec3> {
        let area = |t: &[Vec3; 3]| {
            let [a, b, c] = t.map(|corner| corner.as_dvec3());
            (b - a).cross(c - a).length() / 2.0
        };
        let total: f64 = self.triangles.iter().map(area).sum();
        if total <= 0.0 || count == 0 {
            return self.triangles.iter().map(|t| t[0]).take(count).collect();
        }
        let step = total / count as f64;
        let mut points = Vec::with_capacity(count + 1);
        let mut next = step / 2.0;
        let mut covered = 0.0;
        for triangle in &self.triangles {
            covered += area(triangle);
            while next <= covered {
                // The R2 low-discrepancy sequence, folded into the triangle.
                let n = points.len() as f64;
                let mut u = (0.5 + n * 0.754_877_666_246_692_8).fract() as f32;
                let mut v = (0.5 + n * 0.569_840_290_998_053_2).fract() as f32;
                if u + v > 1.0 {
                    (u, v) = (1.0 - u, 1.0 - v);
                }
                let [a, b, c] = *triangle;
                points.push(a + (b - a) * u + (c - a) * v);
                next += step;
            }
        }
        points
    }

    /// The largest and the mean distance between two surfaces, measured both
    /// ways at up to `count` points spread over each and at as many corners;
    /// `None` when one is empty.
    pub fn separation(&self, other: &Self, count: usize) -> Option<(f32, f32)> {
        if self.is_empty() || other.is_empty() {
            return None;
        }
        let distances = |from: &Self, to: &Self| {
            let mut points = from.samples(count);
            // Corners stick out furthest; take an even share of them.
            let step = from.triangles().len().div_ceil(count.max(1));
            points.extend(from.triangles().iter().step_by(step).flatten());
            to.distances(&points)
        };
        let mut all = distances(self, other);
        all.extend(distances(other, self));
        let largest = all.iter().copied().fold(0.0, f32::max);
        let mean = all.iter().map(|d| f64::from(*d)).sum::<f64>() / all.len() as f64;
        Some((largest, mean as f32))
    }

    /// The distances of many points, on several threads.
    pub fn distances(&self, points: &[Vec3]) -> Vec<f32> {
        parallel_chunks(points, |chunk| {
            // Neighbours in the list are mostly neighbours in space, and the
            // surface is no further from a point than from the one before
            // plus the way between them.
            let mut last: Option<(DVec3, f64)> = None;
            let distance = |point: &Vec3| {
                let point = point.as_dvec3();
                let bound = last.map_or(f64::INFINITY, |(before, distance)| {
                    (distance + point.distance(before)).powi(2) * 1.000_001 + f64::MIN_POSITIVE
                });
                let distance = self.nearest(point, bound).sqrt();
                last = Some((point, distance));
                distance as f32
            };
            chunk.iter().map(distance).collect()
        })
    }
}

/// Maps chunks of a slice on several threads and joins the results in order.
pub(crate) fn parallel_chunks<T: Sync, R: Send>(
    items: &[T],
    map: impl Fn(&[T]) -> Vec<R> + Sync,
) -> Vec<R> {
    let threads = threads().min(items.len().div_ceil(4096)).max(1);
    if threads == 1 {
        return map(items);
    }
    std::thread::scope(|scope| {
        let map = &map;
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|chunk| scope.spawn(move || map(chunk)))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| match worker.join() {
                Ok(results) => results,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

/// Threads worth starting: the cores, at most eight.
pub(crate) fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

fn build(triangles: &mut [[Vec3; 3]], offset: u32, nodes: &mut Vec<Bounds>) -> u32 {
    let index = nodes.len();
    let (mut low, mut high) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
    let (mut inner_low, mut inner_high) = (Vec3::INFINITY, Vec3::NEG_INFINITY);
    let center = |t: &[Vec3; 3]| t[0] / 3.0 + t[1] / 3.0 + t[2] / 3.0;
    for triangle in triangles.iter() {
        for corner in triangle {
            low = low.min(*corner);
            high = high.max(*corner);
        }
        inner_low = inner_low.min(center(triangle));
        inner_high = inner_high.max(center(triangle));
    }
    nodes.push(Bounds {
        low,
        high,
        start: offset,
        count: triangles.len() as u32,
    });
    if triangles.len() <= LEAF {
        return index as u32;
    }
    let axis = (inner_high - inner_low).max_position();
    let middle = triangles.len() / 2;
    triangles.select_nth_unstable_by(middle, |a, b| center(a)[axis].total_cmp(&center(b)[axis]));
    let (first, second) = triangles.split_at_mut(middle);
    build(first, offset, nodes);
    let second = build(second, offset + middle as u32, nodes);
    nodes[index].start = second;
    nodes[index].count = 0;
    index as u32
}

impl Bounds {
    fn distance_squared(&self, point: DVec3) -> f64 {
        point.distance_squared(point.clamp(self.low.as_dvec3(), self.high.as_dvec3()))
    }
}

/// The point of a triangle nearest to `p` (Ericson, Real-Time Collision
/// Detection, 5.1.5). The products of four lengths need the range of `f64`.
pub(crate) fn closest_point(p: DVec3, corners: &[Vec3; 3]) -> DVec3 {
    let [a, b, c] = corners.map(|corner| corner.as_dvec3());
    let (ab, ac) = (b - a, c - a);
    let ap = p - a;
    let (d1, d2) = (ab.dot(ap), ac.dot(ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = p - b;
    let (d3, d4) = (ab.dot(bp), ac.dot(bp));
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let length = d1 - d3;
        return if length > 0.0 {
            a + ab * (d1 / length)
        } else {
            a
        };
    }
    let cp = p - c;
    let (d5, d6) = (ab.dot(cp), ac.dot(cp));
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let length = d2 - d6;
        return if length > 0.0 {
            a + ac * (d2 / length)
        } else {
            a
        };
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        let length = (d4 - d3) + (d5 - d6);
        return if length > 0.0 {
            b + (c - b) * ((d4 - d3) / length)
        } else {
            b
        };
    }
    let sum = va + vb + vc;
    if sum <= 0.0 {
        return a;
    }
    a + ab * (vb / sum) + ac * (vc / sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances_match_brute_force() {
        // A wavy sheet and points around it.
        let height = |x: f32, y: f32| Vec3::new(x, y, (x * 3.0).sin() * (y * 2.0).cos());
        let mut triangles = Vec::new();
        for i in 0..20 {
            for j in 0..20 {
                let (x, y) = (i as f32 * 0.1, j as f32 * 0.1);
                let corners = [(0.0, 0.0), (0.1, 0.0), (0.1, 0.1), (0.0, 0.1)]
                    .map(|(u, v)| height(x + u, y + v));
                triangles.push([corners[0], corners[1], corners[2]]);
                triangles.push([corners[0], corners[2], corners[3]]);
            }
        }
        let surface = Surface::new(triangles.clone());
        for i in 0..200 {
            let i = i as f32;
            let point = Vec3::new(
                (i * 0.37) % 3.0 - 0.5,
                (i * 0.71) % 3.0 - 0.5,
                (i * 0.13) % 2.0,
            );
            let direct = triangles
                .iter()
                .map(|t| {
                    point
                        .as_dvec3()
                        .distance(closest_point(point.as_dvec3(), t))
                })
                .fold(f64::INFINITY, f64::min) as f32;
            assert!((surface.distance(point) - direct).abs() < 1e-5);
        }
        let samples = surface.samples(500);
        assert!((490..=510).contains(&samples.len()));
        assert!(samples.iter().all(|point| surface.distance(*point) < 1e-4));
    }

    #[test]
    fn huge_surfaces_are_measured() {
        // The area and the products of lengths exceed the range of `f32`.
        let size = 1e30;
        let surface = Surface::new(vec![[Vec3::ZERO, Vec3::X * size, Vec3::Y * size]]);
        assert_eq!(surface.samples(100).len(), 100);
        let above = Vec3::new(0.25, 0.25, 1.0) * size;
        assert!((surface.distance(above) / size - 1.0).abs() < 1e-5);
    }
}
