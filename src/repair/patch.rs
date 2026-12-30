//! Surfaces over holes with new points inside: they go on in the direction
//! the surface around the hole comes from.
//!
//! The border is laid flat, seen along the normal of the hole. The height at a
//! new point comes from the border alone: along every line through the point
//! the surface should bend as little as possible, with the height and the
//! slope of the border at both ends (Floater and Schulz, "Pointwise radial
//! minimization", 2008). That needs no system of equations over all points.

use std::collections::BTreeMap;

use glam::{DMat3, DVec2, DVec3};
use spade::{ConstrainedDelaunayTriangulation, Point2, Triangulation};

/// How large triangles may become, as a share of the distance to the border.
const GROWTH: f64 = 0.5;

/// Directions a point looks in for the border, an even number: with the
/// opposite of each, a flat or evenly curved surface is met exactly.
const RAYS: usize = 64;

/// Slopes up to this are followed. Steeper ones fade until twice as much:
/// there the hole is an opening with an edge around it, not a gap in a round
/// surface.
const STEEP: f64 = 1.0;

/// New points and the triangles over a hole.
pub(super) struct Patch {
    /// Each new point with the points of the border it takes after and their
    /// shares.
    pub points: Vec<(DVec3, Vec<(u32, f64)>)>,
    /// The points of the border come first, the new ones after them.
    pub triangles: Vec<[usize; 3]>,
}

/// Covers a closed line of points. `slopes` holds the normal of the surface
/// outside at each edge, with any length. `taken` tells which points an edge
/// of the surface connects already.
pub(super) fn cover(
    points: &[DVec3],
    slopes: &[DVec3],
    normal: DVec3,
    taken: impl Fn(usize, usize) -> bool,
) -> Option<Patch> {
    let side = normal.try_normalize()?.any_orthonormal_vector();
    let up = normal.cross(side);
    let count = points.len();
    let center = points.iter().sum::<DVec3>() / count as f64;
    let local: Vec<DVec3> = points
        .iter()
        .map(|point| *point - center)
        .map(|point| DVec3::new(point.dot(side), point.dot(up), point.dot(normal)))
        .collect();
    // Over a few edges, as the triangles of a scan are rough.
    let mean = |i: usize| -> DVec3 { (0..7).map(|k| slopes[(i + count - 3 + k) % count]).sum() };
    let slopes: Vec<DVec2> = (0..count)
        .map(mean)
        .map(|n| DVec3::new(n.dot(side), n.dot(up), n.dot(normal)))
        .map(|n| {
            if n.z <= 0.0 {
                return DVec2::ZERO;
            }
            let slope = -n.truncate() / n.z;
            let fade = 2.0 - slope.length() / STEEP;
            slope * fade.clamp(0.0, 1.0)
        })
        .collect();
    let back = |p: DVec3| center + side * p.x + up * p.y + normal * p.z;

    let flat: Vec<DVec2> = local.iter().map(|point| point.truncate()).collect();
    let border = Border::new(&flat, &local, &slopes);
    let place = |at: DVec2, hits: &[Hit]| at.extend(border.height(hits));
    if let Some(patch) = mesh(&border, place, &taken) {
        return Some(patch.moved(back));
    }

    // Seen from above, the border crosses itself: a circle has room for it.
    let mut turns = Vec::with_capacity(count);
    let mut length = 0.0;
    for i in 0..count {
        turns.push(length);
        length += points[i].distance(points[(i + 1) % count]);
    }
    let radius = length / std::f64::consts::TAU;
    let circle: Vec<DVec2> = turns
        .iter()
        .map(|at| DVec2::from_angle(at / radius) * radius)
        .collect();
    let round = Border::new(&circle, &local, &slopes);
    // Across, a mean of the border; the height from the same border points, as
    // far away as they are without the circle.
    let place = |_, hits: &[Hit]| {
        let at = round.mean(hits).truncate();
        let hits: Vec<Hit> = hits
            .iter()
            .filter_map(|hit| {
                let to = round.value(hit).truncate() - at;
                Some(Hit {
                    direction: to.try_normalize()?,
                    distance: to.length(),
                    ..*hit
                })
            })
            .collect();
        at.extend(border.height(&hits))
    };
    let patch = mesh(&round, place, &taken)?;
    // Laid over each other the triangles would show that it folds, as over a
    // bay, where it would cut through the surface.
    let (mut sum, mut total) = (0.0, 0.0);
    let at = |i: usize| match i.checked_sub(count) {
        None => flat[i],
        Some(i) => patch.points[i].0.truncate(),
    };
    for [a, b, c] in patch.triangles.iter().map(|t| t.map(at)) {
        let area = (b - a).perp_dot(c - a);
        sum += area;
        total += area.abs();
    }
    (total <= 1.3 * sum).then(|| patch.moved(back))
}

impl Patch {
    fn moved(mut self, back: impl Fn(DVec3) -> DVec3) -> Self {
        for (point, _) in &mut self.points {
            *point = back(*point);
        }
        self
    }
}

/// Spreads points inside a flat border, finer near it, and connects them.
/// `None` when the border crosses itself.
fn mesh(
    border: &Border,
    place: impl Fn(DVec2, &[Hit]) -> DVec3,
    taken: impl Fn(usize, usize) -> bool,
) -> Option<Patch> {
    let count = border.points.len();
    let mut net: ConstrainedDelaunayTriangulation<Point2<f64>> = Default::default();
    let mut corners = Vec::with_capacity(count);
    for (index, point) in border.points.iter().enumerate() {
        let corner = net.insert(Point2::new(point.x, point.y)).ok()?;
        // Two at one place are one.
        if corner.index() != index {
            return None;
        }
        corners.push(corner);
    }
    for index in 0..count {
        let next = corners[(index + 1) % count];
        net.try_add_constraint(corners[index], next);
        if !net.exists_constraint(corners[index], next) {
            return None;
        }
    }
    let mut inside = Vec::new();
    for at in border.spread() {
        if let Some(hits) = border.look(at) {
            let handle = net.insert(Point2::new(at.x, at.y)).ok()?;
            if handle.index() == count + inside.len() {
                inside.push((place(at, &hits), border.shares(&hits)));
            }
        }
    }

    // An edge the surface has already must not come a second time.
    for _ in 0..8 {
        let faces = faces(&net, &corners)?;
        let mut halves = Vec::new();
        for face in &faces {
            for slot in 0..3 {
                let (a, b) = (face[slot], face[(slot + 1) % 3]);
                let beside = (a + 1) % count == b || (b + 1) % count == a;
                if a < b && b < count && !beside && taken(a, b) {
                    halves.push((border.points[a] + border.points[b]) / 2.0);
                }
            }
        }
        if halves.is_empty() {
            return Some(Patch {
                points: inside,
                triangles: faces,
            });
        }
        for at in halves {
            let hits = border.look(at)?;
            let handle = net.insert(Point2::new(at.x, at.y)).ok()?;
            if handle.index() == count + inside.len() {
                inside.push((place(at, &hits), border.shares(&hits)));
            }
        }
    }
    None
}

/// The triangles within the border.
fn faces(
    net: &ConstrainedDelaunayTriangulation<Point2<f64>>,
    corners: &[spade::handles::FixedVertexHandle],
) -> Option<Vec<[usize; 3]>> {
    let mut seen = vec![false; net.num_all_faces()];
    let mut open = Vec::new();
    for (index, corner) in corners.iter().enumerate() {
        let next = corners[(index + 1) % corners.len()];
        let edge = net.get_edge_from_neighbors(*corner, next)?;
        open.push(edge.face().as_inner()?);
    }
    let mut triangles = Vec::new();
    while let Some(face) = open.pop() {
        if std::mem::replace(&mut seen[face.index()], true) {
            continue;
        }
        triangles.push(face.vertices().map(|vertex| vertex.index()));
        for edge in face.adjacent_edges() {
            if !edge.is_constraint_edge() {
                open.push(edge.rev().face().as_inner()?);
            }
        }
    }
    Some(triangles)
}

/// A closed line in the plane whose points and edges carry values.
struct Border<'a> {
    points: &'a [DVec2],
    values: &'a [DVec3],
    slopes: &'a [DVec2],
    /// Around each edge, after the boxes around two of them, and so on: those
    /// of box `i` are `2 * i` and `2 * i + 1`.
    boxes: Vec<(DVec2, DVec2)>,
}

/// Where a line from a point meets the border first.
struct Hit {
    direction: DVec2,
    distance: f64,
    edge: usize,
    /// How far along the edge, from 0 to 1.
    along: f64,
}

impl<'a> Border<'a> {
    fn new(points: &'a [DVec2], values: &'a [DVec3], slopes: &'a [DVec2]) -> Self {
        let leaves = points.len().next_power_of_two();
        let mut boxes = vec![(DVec2::INFINITY, DVec2::NEG_INFINITY); 2 * leaves];
        for (i, point) in points.iter().enumerate() {
            let next = points[(i + 1) % points.len()];
            boxes[leaves + i] = (point.min(next), point.max(next));
        }
        for i in (1..leaves).rev() {
            let (one, two) = (boxes[2 * i], boxes[2 * i + 1]);
            boxes[i] = (one.0.min(two.0), one.1.max(two.1));
        }
        Self {
            points,
            values,
            slopes,
            boxes,
        }
    }

    fn end(&self, index: usize) -> DVec2 {
        self.points[index % self.points.len()]
    }

    /// The distance from a point to an edge.
    fn to_edge(&self, edge: usize, at: DVec2) -> f64 {
        let (a, b) = (self.points[edge], self.end(edge + 1));
        let along = b - a;
        let share = (at - a).dot(along) / along.length_squared().max(f64::MIN_POSITIVE);
        at.distance(a + along * share.clamp(0.0, 1.0))
    }

    /// Places for new points, centres of squares as large as the
    /// edges, larger further away. Some lie outside.
    fn spread(&self) -> Vec<DVec2> {
        let count = self.points.len();
        let edges = (0..count).map(|i| self.points[i].distance(self.end(i + 1)));
        let edge = edges.sum::<f64>() / count as f64;
        let low = self
            .points
            .iter()
            .copied()
            .fold(DVec2::INFINITY, DVec2::min);
        let high = self.points.iter().copied().fold(-low, DVec2::max);
        let extent = (high - low).max_element();
        let mut size = edge;
        while size < extent {
            size *= 2.0;
        }
        if !(edge > 0.0 && size.is_finite()) {
            return Vec::new();
        }
        let mut places = Vec::new();
        // Each square knows the edges that can be nearest to a point in it.
        let mut open = vec![(
            (low + high) / 2.0,
            size,
            (0..count as u32).collect::<Vec<_>>(),
        )];
        while let Some((center, size, edges)) = open.pop() {
            let distances = edges.iter().map(|e| self.to_edge(*e as usize, center));
            let distances: Vec<f64> = distances.collect();
            let near = distances.iter().copied().fold(f64::INFINITY, f64::min);
            if size <= edge.max(near * GROWTH) {
                if near > edge * 0.6 {
                    places.push(center);
                }
                continue;
            }
            let reach = near + size * std::f64::consts::SQRT_2;
            let close = edges.iter().zip(&distances);
            let close = close.filter(|(_, distance)| **distance <= reach);
            let close: Vec<u32> = close.map(|(edge, _)| *edge).collect();
            for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let center = center + DVec2::new(x, y) * size / 4.0;
                open.push((center, size / 2.0, close.clone()));
            }
        }
        places
    }

    /// The nearest edge in a direction, when it is seen from inside.
    fn cast(&self, at: DVec2, direction: DVec2) -> Option<Hit> {
        let leaves = self.boxes.len() / 2;
        let inverse = direction.recip();
        // How far away a box begins.
        let enter = |index: usize| {
            let (low, high) = self.boxes[index];
            let (a, b) = ((low - at) * inverse, (high - at) * inverse);
            let from = a.min(b).max_element().max(0.0);
            let to = a.max(b).min_element();
            // Rounded, a line along the side of a box could pass it.
            (low.x <= high.x && from <= to + to.abs() * 1e-12).then_some((from, index))
        };
        let mut best: Option<(Hit, bool)> = None;
        let mut open = Vec::with_capacity(32);
        open.extend(enter(1));
        while let Some((from, index)) = open.pop() {
            if best.as_ref().is_some_and(|(hit, _)| hit.distance < from) {
                continue;
            }
            if index < leaves {
                let (one, two) = (enter(2 * index), enter(2 * index + 1));
                // The nearer one is looked at first.
                let swap = matches!((one, two), (Some(a), Some(b)) if a.0 < b.0);
                let (one, two) = if swap { (two, one) } else { (one, two) };
                open.extend(one.into_iter().chain(two));
                continue;
            }
            let edge = index - leaves;
            let (a, b) = (self.points[edge] - at, self.end(edge + 1) - at);
            let sides = (direction.perp_dot(a), direction.perp_dot(b));
            if (sides.0 < 0.0) == (sides.1 < 0.0) {
                continue;
            }
            let along = sides.0 / (sides.0 - sides.1);
            let distance = a.lerp(b, along).dot(direction);
            let nearer = best.as_ref().is_none_or(|(hit, _)| distance < hit.distance);
            if distance > 0.0 && nearer {
                let hit = Hit {
                    direction,
                    distance,
                    edge,
                    along,
                };
                best = Some((hit, sides.0 < sides.1));
            }
        }
        best.and_then(|(hit, inside)| inside.then_some(hit))
    }

    /// The border as seen from a point, all around; `None` outside.
    fn look(&self, at: DVec2) -> Option<Vec<Hit>> {
        let turn = std::f64::consts::TAU / RAYS as f64;
        // Askew, so that no direction runs along an axis.
        let rays = (0..RAYS).map(|i| DVec2::from_angle((i as f64 + 0.3) * turn));
        rays.map(|direction| self.cast(at, direction)).collect()
    }

    fn value(&self, hit: &Hit) -> DVec3 {
        let next = (hit.edge + 1) % self.values.len();
        self.values[hit.edge].lerp(self.values[next], hit.along)
    }

    /// The mean of the values, nearer ones counting more.
    fn mean(&self, hits: &[Hit]) -> DVec3 {
        let (mut weight, mut sum) = (0.0, DVec3::ZERO);
        for hit in hits {
            weight += 1.0 / hit.distance;
            sum += self.value(hit) / hit.distance;
        }
        sum / weight
    }

    /// The height of a surface that goes on from the border with its slopes.
    fn height(&self, hits: &[Hit]) -> f64 {
        let mean = self.mean(hits).z;
        let nearest = hits.iter().min_by(|a, b| a.distance.total_cmp(&b.distance));
        let Some(nearest) = nearest else {
            return mean;
        };
        let near = nearest.distance;
        // Unknown are the height and the slope at the point; the distances are
        // counted in `near`, to have numbers of one size.
        let (mut matrix, mut right) = (DMat3::ZERO, DVec3::ZERO);
        for hit in hits {
            let one = near / hit.distance;
            let (two, three) = (one * one, one * one * one);
            let value = self.value(hit).z - mean;
            let slope = self.slopes[hit.edge].dot(hit.direction) * near;
            let to = hit.direction.extend(0.0);
            let level = DVec3::Z;
            matrix += DMat3::from_cols(
                (to * 2.0 * one + level * 3.0 * two) * to.x,
                (to * 2.0 * one + level * 3.0 * two) * to.y,
                to * 3.0 * two + level * 6.0 * three,
            );
            right += to * (value * 3.0 * two - slope * one);
            right += level * (value * 6.0 * three - slope * 3.0 * two);
        }
        let height = mean + (matrix.inverse() * right).z;
        // From the nearest edge no slope should be much steeper than those
        // that are followed.
        let (base, most) = (self.value(nearest).z, 1.5 * STEEP * near);
        if height.is_finite() {
            height.clamp(base - most, base + most)
        } else {
            mean
        }
    }

    /// The points of the border a point takes after, with their shares.
    fn shares(&self, hits: &[Hit]) -> Vec<(u32, f64)> {
        let mut shares: BTreeMap<u32, f64> = BTreeMap::new();
        for hit in hits {
            let next = (hit.edge + 1) % self.points.len();
            let share = 1.0 / hit.distance;
            *shares.entry(hit.edge as u32).or_default() += share * (1.0 - hit.along);
            *shares.entry(next as u32).or_default() += share * hit.along;
        }
        shares.into_iter().collect()
    }
}
