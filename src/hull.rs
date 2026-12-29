//! Convex hulls with a limited number of vertices.

use std::collections::{HashMap, HashSet};

use glam::{DVec3, Vec3};

use crate::surface::parallel_chunks;

/// A closed convex mesh, counter-clockwise from outside.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hull {
    /// Corners.
    pub points: Vec<Vec3>,
    /// Triangles into `points`.
    pub triangles: Vec<[u32; 3]>,
}

struct Face {
    corners: [usize; 3],
    normal: DVec3,
    offset: f64,
    /// Points not yet inside, each kept by one face it is in front of.
    outside: Vec<usize>,
    farthest: (usize, f64),
}

impl Face {
    fn new(points: &[DVec3], corners: [usize; 3]) -> Self {
        let [a, b, c] = corners.map(|corner| points[corner]);
        let normal = (b - a).cross(c - a).normalize_or_zero();
        Self {
            corners,
            normal,
            offset: normal.dot(a),
            outside: Vec::new(),
            farthest: (0, 0.0),
        }
    }

    fn edges(&self) -> [(usize, usize); 3] {
        let [x, y, z] = self.corners;
        [(x, y), (y, z), (z, x)]
    }

    fn height(&self, point: DVec3) -> f64 {
        self.normal.dot(point) - self.offset
    }

    fn take(&mut self, index: usize, height: f64) {
        self.outside.push(index);
        if height > self.farthest.1 {
            self.farthest = (index, height);
        }
    }
}

/// The convex hull of `points`, `None` when they lie in a plane or nearly so.
///
/// Corners are added farthest first until all points are inside or
/// `max_points` is reached; then the hull grows about its centre just enough
/// to contain the points left outside.
pub fn convex_hull(points: &[Vec3], max_points: usize) -> Option<Hull> {
    grown_hull(points, max_points).map(|(hull, _)| hull)
}

/// The hull and how much it grew, 1 when not at all.
pub(crate) fn grown_hull(points: &[Vec3], max_points: usize) -> Option<(Hull, f64)> {
    let mut seen = HashSet::new();
    let points: Vec<DVec3> = points
        .iter()
        .filter(|point| point.is_finite() && seen.insert(point.to_array().map(f32::to_bits)))
        .map(|point| point.as_dvec3())
        .collect();
    let first = *points.first()?;
    let (low, high) = points
        .iter()
        .fold((first, first), |(low, high), p| (low.min(*p), high.max(*p)));
    let size = (high - low).max_element();
    if size <= 0.0 {
        return None;
    }
    // Input precision: single floats.
    let precision = low.abs().max(high.abs()).max_element() * 2.0 * f64::from(f32::EPSILON);
    let epsilon = precision.max(size * 1e-6);
    // Faces of points nearly in a line or plane have no reliable direction;
    // a coarser look skips the points that cause them.
    let mut best: Option<(Hull, f64)> = None;
    for coarser in [1.0, 10.0, 100.0] {
        let hull = build(&points, max_points, epsilon * coarser, size * 1e-4);
        best = best
            .into_iter()
            .chain(hull)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if best.as_ref().is_some_and(|(_, growth)| *growth < 1.01) {
            break;
        }
    }
    best
}

/// One attempt with points closer than `epsilon` to a face taken as on it,
/// `None` when the points are flatter than `flat` or the result is not a
/// closed shape around all of them.
fn build(points: &[DVec3], max_points: usize, epsilon: f64, flat: f64) -> Option<(Hull, f64)> {
    let first = *points.first()?;
    let farthest = |measure: &dyn Fn(DVec3) -> f64| {
        points
            .iter()
            .enumerate()
            .map(|(index, point)| (index, measure(*point)))
            .fold(
                (0, -1.0),
                |best, next| if next.1 > best.1 { next } else { best },
            )
    };
    let (a, _) = farthest(&|p| p.distance(first));
    let (b, _) = farthest(&|p| p.distance(points[a]));
    let line = (points[b] - points[a]).normalize_or_zero();
    let (c, width) = farthest(&|p| (p - points[a]).cross(line).length());
    let normal = (points[b] - points[a])
        .cross(points[c] - points[a])
        .normalize_or_zero();
    let (d, depth) = farthest(&|p| normal.dot(p - points[a]).abs());
    if width <= flat.max(epsilon) || depth <= flat.max(epsilon) {
        return None;
    }

    let center = (points[a] + points[b] + points[c] + points[d]) / 4.0;
    let mut faces: Vec<Face> = [[a, b, c], [a, b, d], [a, c, d], [b, c, d]]
        .into_iter()
        .map(|[x, y, z]| {
            let face = Face::new(points, [x, y, z]);
            if face.height(center) > 0.0 {
                Face::new(points, [x, z, y])
            } else {
                face
            }
        })
        .collect();
    let assign = |faces: &mut [Face], index: usize| {
        for face in faces {
            let height = face.height(points[index]);
            if height > epsilon {
                face.take(index, height);
                return;
            }
        }
    };
    for index in 0..points.len() {
        assign(&mut faces, index);
    }
    for _ in 4..max_points.max(4) {
        let next = faces
            .iter()
            .map(|face| face.farthest)
            .fold(
                (0, 0.0),
                |best, next| if next.1 > best.1 { next } else { best },
            );
        if next.1 <= epsilon {
            break;
        }
        let apex = points[next.0];
        // The faces in front of the point, spreading from one of them so that
        // they form a single patch.
        let owners: HashMap<(usize, usize), usize> = faces
            .iter()
            .enumerate()
            .flat_map(|(index, face)| face.edges().map(|edge| (edge, index)))
            .collect();
        let start = faces.iter().position(|face| face.farthest == next)?;
        let mut in_front = vec![false; faces.len()];
        in_front[start] = true;
        let mut open = vec![start];
        while let Some(index) = open.pop() {
            for (x, y) in faces[index].edges() {
                let neighbour = *owners.get(&(y, x))?;
                if !in_front[neighbour] && faces[neighbour].height(apex) > epsilon {
                    in_front[neighbour] = true;
                    open.push(neighbour);
                }
            }
        }
        let (mut visible, mut kept) = (Vec::new(), Vec::new());
        for (face, in_front) in faces.into_iter().zip(in_front) {
            if in_front {
                visible.push(face);
            } else {
                kept.push(face);
            }
        }
        let edges: HashSet<(usize, usize)> = visible.iter().flat_map(Face::edges).collect();
        let mut horizon: Vec<_> = edges
            .iter()
            .filter(|(x, y)| !edges.contains(&(*y, *x)))
            .copied()
            .collect();
        horizon.sort_unstable();
        let mut created: Vec<Face> = horizon
            .into_iter()
            .map(|(x, y)| Face::new(points, [x, y, next.0]))
            .collect();
        for index in visible.into_iter().flat_map(|face| face.outside) {
            if index != next.0 {
                assign(&mut created, index);
            }
        }
        kept.append(&mut created);
        faces = kept;
    }

    let mut order: Vec<usize> = faces.iter().flat_map(|face| face.corners).collect();
    order.sort_unstable();
    order.dedup();
    let center = order.iter().map(|corner| points[*corner]).sum::<DVec3>() / order.len() as f64;
    // Closed: every edge has its opposite, and no face lacks a direction.
    let edges: HashSet<(usize, usize)> = faces.iter().flat_map(Face::edges).collect();
    if edges.len() != faces.len() * 3
        || edges.iter().any(|(x, y)| !edges.contains(&(*y, *x)))
        || faces.iter().any(|face| face.normal == DVec3::ZERO)
    {
        return None;
    }
    let planes: Vec<(DVec3, f64, f64)> = faces
        .iter()
        .map(|face| (face.normal, face.offset, -face.height(center)))
        .collect();
    if planes.iter().any(|(.., inner)| *inner <= epsilon) {
        return None;
    }
    let needed = parallel_chunks(points, |points| {
        let growth = planes.iter().map(|(normal, offset, inner)| {
            let outermost = points.iter().map(|p| normal.dot(*p));
            1.0 + (outermost.fold(f64::NEG_INFINITY, f64::max) - offset) / inner
        });
        vec![growth.fold(1.0, f64::max)]
    });
    let grow = needed.into_iter().fold(1.0, f64::max);
    let hull = Hull {
        points: order
            .iter()
            .map(|corner| (center + (points[*corner] - center) * grow).as_vec3())
            .collect(),
        triangles: faces
            .iter()
            .map(|face| {
                face.corners
                    .map(|corner| order.partition_point(|known| *known < corner) as u32)
            })
            .collect(),
    };
    Some((hull, grow))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outside(hull: &Hull, points: &[Vec3]) -> f32 {
        let plane = |t: &[u32; 3]| {
            let [a, b, c] = t.map(|i| hull.points[i as usize]);
            ((b - a).cross(c - a).normalize(), a)
        };
        hull.triangles
            .iter()
            .map(plane)
            .flat_map(|(n, a)| points.iter().map(move |p| n.dot(*p - a)))
            .fold(f32::NEG_INFINITY, f32::max)
    }

    #[test]
    fn hulls_are_closed_and_contain_every_point() {
        let sphere: Vec<Vec3> = (0..2000)
            .map(|i| {
                let y = 1.0 - 2.0 * (i as f32 + 0.5) / 2000.0;
                let (sin, cos) = (i as f32 * 2.399_963).sin_cos();
                Vec3::new((1.0 - y * y).sqrt() * cos, y, (1.0 - y * y).sqrt() * sin) * 3.0
            })
            .collect();
        for limit in [4, 12, 64, 5000] {
            let hull = convex_hull(&sphere, limit).unwrap();
            assert!(hull.points.len() <= limit);
            assert!(outside(&hull, &sphere) < 1e-4, "{limit}");
            // Closed: every edge has its opposite, and Euler's formula holds.
            let edges: HashSet<_> = hull
                .triangles
                .iter()
                .flat_map(|t| [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])])
                .collect();
            assert!(edges.iter().all(|(a, b)| edges.contains(&(*b, *a))));
            assert_eq!(hull.triangles.len(), 2 * hull.points.len() - 4);
        }
        // 64 corners describe a sphere closely.
        let hull = convex_hull(&sphere, 64).unwrap();
        assert!(hull.points.iter().all(|p| p.length() < 3.4));
    }

    #[test]
    fn nearly_flat_input_gives_a_whole_hull_or_none() {
        // Rounding moves the points of a tilted sheet off their plane.
        let sheet = |rise: f32| -> Vec<Vec3> {
            let place = |i: u32| Vec3::new((i % 20) as f32 * 0.37, (i / 20) as f32 * 0.41, 0.0);
            let tilt = glam::Quat::from_euler(glam::EulerRot::XYZ, 0.7, 0.4, 1.1);
            (0..400)
                .map(|i| tilt * (place(i) + Vec3::Z * rise * ((i * 7919 % 101) as f32 / 101.0)))
                .collect()
        };
        assert_eq!(convex_hull(&sheet(0.0), 64), None);
        for rise in [1e-5, 1e-3, 1e-2, 0.1] {
            let points = sheet(rise);
            let Some(hull) = convex_hull(&points, 64) else {
                assert!(rise < 2e-3);
                continue;
            };
            assert!(outside(&hull, &points) < 1e-5, "{rise}");
            assert_eq!(hull.triangles.len(), 2 * hull.points.len() - 4);
        }
    }

    #[test]
    fn flat_input_has_no_hull() {
        let square = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let square = square.map(|[x, y]| Vec3::new(x, y, 2.0));
        assert_eq!(convex_hull(&square, 32), None);
        assert_eq!(convex_hull(&[], 32), None);
    }
}
