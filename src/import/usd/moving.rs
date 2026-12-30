//! Meshes that move point by point: the shapes they pass through as morph
//! targets.

use std::collections::{BinaryHeap, HashMap};

use openusd::usd::{Prim, TimeCode};

use super::super::soup::{unit, Morph, Points};
use super::mesh::Surface;
use super::round::{gather, shade};
use super::{values, Import};
use crate::error::Result;

/// How far points may stray, as a share of the size of the mesh.
const NEAR: f32 = 0.0005;
/// The most shapes a mesh gets.
const SHAPES: usize = 64;
/// How often all moments are compared at most before gaps are only halved.
const PASSES: usize = 256;

/// The motion of a mesh through the shapes that were added to it.
pub(super) struct Moves {
    /// The moments that count, and for each how much there is of every shape.
    pub times: Vec<f64>,
    pub weights: Vec<f32>,
    pub names: Vec<String>,
    /// When the mesh looks like each of the shapes.
    moments: Vec<f64>,
    /// Whether the file has a shape for while nothing plays.
    rested: bool,
}

/// A shape: the first one, or one of the added ones.
type Shape = Option<usize>;

/// Which moments of a motion are kept.
struct Kept {
    /// Moments with the shapes they show.
    keys: Vec<(usize, Shape)>,
    /// The moments whose places became shapes.
    shapes: Vec<usize>,
    /// The largest distance of a point from where it should be.
    error: f32,
}

/// The largest distance between places that belong together.
fn apart(a: &[[f32; 3]], b: impl Fn(usize) -> [f32; 3]) -> f32 {
    let mut most = 0.0f32;
    for (at, a) in a.iter().enumerate() {
        let b = b(at);
        let far = (0..3).map(|axis| (a[axis] - b[axis]).powi(2)).sum::<f32>();
        most = most.max(far);
    }
    most.sqrt()
}

/// Chooses moments between which the others lie on straight lines, always
/// adding the one that is furthest off.
fn keep(
    frames: &[Vec<[f32; 3]>],
    times: &[f64],
    base: &[[f32; 3]],
    near: f32,
    most: usize,
) -> Kept {
    let mut shapes: Vec<usize> = Vec::new();
    // The shape a moment shows, and how far that is from its own places.
    let show = |frame: usize, shapes: &mut Vec<usize>| -> (Shape, f32) {
        let places = &frames[frame];
        let mut best = (None, apart(places, |at| base[at]));
        for (slot, shape) in shapes.iter().enumerate() {
            if best.1 <= near / 2.0 {
                break;
            }
            let far = apart(places, |at| frames[*shape][at]);
            if far < best.1 {
                best = (Some(slot), far);
            }
        }
        if best.1 > near / 2.0 && shapes.len() < most {
            shapes.push(frame);
            best = (Some(shapes.len() - 1), 0.0);
        }
        best
    };
    // The moment between two others that is furthest from the line.
    let worst = |a: (usize, Shape), b: (usize, Shape), shapes: &[usize]| -> (f32, usize) {
        let places = |shape: Shape| match shape {
            Some(shape) => &frames[shapes[shape]][..],
            None => base,
        };
        let (from, to) = (places(a.1), places(b.1));
        let mut worst = (0.0, a.0);
        for frame in a.0 + 1..b.0 {
            let part = (times[frame] - times[a.0]) / (times[b.0] - times[a.0]);
            let part = part as f32;
            let far = apart(&frames[frame], |at| {
                std::array::from_fn(|i| from[at][i] + (to[at][i] - from[at][i]) * part)
            });
            if far > worst.0 {
                worst = (far, frame);
            }
        }
        worst
    };
    let last = frames.len() - 1;
    let (first_shape, first_error) = show(0, &mut shapes);
    let (last_shape, last_error) = show(last, &mut shapes);
    let mut keys = vec![(0, first_shape), (last, last_shape)];
    let mut error = first_error.max(last_error);
    let mut looked = 0;
    let mut gaps = BinaryHeap::new();
    let mut look = |a: (usize, Shape), b: (usize, Shape), shapes: &[usize]| {
        looked += b.0 - a.0;
        let (far, mut frame) = worst(a, b, shapes);
        if looked > frames.len() * PASSES {
            // Halves are done soon, whatever the motion is.
            frame = a.0 + (b.0 - a.0) / 2;
        }
        // Sizes that are not negative sort like their bits.
        (far.to_bits(), a, b, frame)
    };
    gaps.push(look(keys[0], keys[1], &shapes));
    while let Some((far, a, b, frame)) = gaps.pop() {
        let far = f32::from_bits(far);
        if far <= near {
            error = error.max(far);
            break;
        }
        let (shape, off) = show(frame, &mut shapes);
        if off >= far {
            // No shape is left that would help here.
            error = error.max(far);
            continue;
        }
        error = error.max(off);
        let key = (frame, shape);
        keys.push(key);
        gaps.push(look(a, key, &shapes));
        gaps.push(look(key, b, &shapes));
    }
    keys.sort_unstable();
    Kept {
        keys,
        shapes,
        error,
    }
}

impl Import<'_> {
    /// Adds the shapes a mesh passes through to its points. There are
    /// `growth` times as many points in the end. `None` when nothing moves.
    pub(super) fn moves(
        &mut self,
        prim: &Prim,
        points: &mut Points,
        growth: usize,
    ) -> Result<Option<Moves>> {
        let attribute = prim.attribute("points");
        let times = attribute.time_sample_times().unwrap_or_default();
        if times.len() < 2 {
            return Ok(None);
        }
        let times = self.clip(times);
        // What is read here is gone again at the end.
        let room = self.context.room;
        let found = self.passed(prim, points, &times, growth)?;
        self.context.room = room;
        let Some((base, kept, frames)) = found else {
            let what = "meshes move point by point in a way that glTF cannot show; their first \
                        shape was used";
            self.count(what, prim);
            return Ok(None);
        };
        let rested = base.is_some();
        points.positions = base.unwrap_or_else(|| frames[0].clone());
        if kept.shapes.is_empty() {
            return Ok(None);
        }
        let count = points.positions.len();
        let names: Vec<String> = kept
            .shapes
            .iter()
            .map(|frame| format!("frame {}", times[*frame]))
            .collect();
        self.context
            .spend((count * 24 + kept.keys.len() * 4).saturating_mul(names.len()))?;
        for frame in &kept.shapes {
            let pairs = frames[*frame].iter().zip(&points.positions);
            points.morphs.push(Morph {
                positions: pairs
                    .map(|(a, b)| std::array::from_fn(|i| a[i] - b[i]))
                    .collect(),
                normals: Vec::new(),
            });
        }
        let mut weights = vec![0.0f32; kept.keys.len() * names.len()];
        for ((_, shape), row) in kept.keys.iter().zip(weights.chunks_exact_mut(names.len())) {
            if let Some(shape) = shape {
                row[*shape] = 1.0;
            }
        }
        Ok(Some(Moves {
            times: kept.keys.iter().map(|(frame, _)| times[*frame]).collect(),
            weights,
            names,
            moments: kept.shapes.iter().map(|frame| times[*frame]).collect(),
            rested,
        }))
    }

    /// The places of all points over time, and which of them are kept. Also
    /// where the points are while nothing plays, when the file says so.
    /// `None` when they cannot become shapes.
    #[allow(clippy::type_complexity)]
    fn passed(
        &mut self,
        prim: &Prim,
        points: &Points,
        times: &[f64],
        growth: usize,
    ) -> Result<Option<(Option<Vec<[f32; 3]>>, Kept, Vec<Vec<[f32; 3]>>)>> {
        let count = points.positions.len();
        let bytes = times.len().saturating_mul(count).saturating_mul(24);
        let asset = &self.context.asset;
        let most = asset.limits.max_decoded_bytes / 2;
        let most = most / count.saturating_mul(growth).saturating_mul(48).max(1);
        if bytes > self.context.room / 2 || most == 0 {
            return Ok(None);
        }
        // Many files repeat the same faces at every moment.
        for name in ["faceVertexCounts", "faceVertexIndices"] {
            let attribute = prim.attribute(name);
            let own = attribute.time_sample_times().unwrap_or_default();
            if own.len() < 2 {
                continue;
            }
            let first = values::first(&attribute).and_then(values::integers);
            let query = attribute.query();
            for time in own {
                let next = values::over(&query, TimeCode::new(time));
                if next.and_then(values::integers) != first {
                    return Ok(None);
                }
            }
        }
        self.context.spend(bytes)?;
        let attribute = prim.attribute("points");
        let fits = |places: &Vec<[f32; 3]>| {
            places.len() == count && places.iter().flatten().all(|v| v.is_finite())
        };
        let query = attribute.query();
        let mut frames = Vec::with_capacity(times.len());
        for time in times {
            let places = values::over(&query, TimeCode::new(*time));
            let Some(places) = places.and_then(values::vectors3).filter(fits) else {
                return Ok(None);
            };
            frames.push(places);
        }
        drop(query);
        let base = values::resting(&attribute).and_then(values::vectors3);
        let base = base.filter(fits);
        let (mut low, mut high) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for place in frames.iter().flatten() {
            for axis in 0..3 {
                low[axis] = low[axis].min(place[axis]);
                high[axis] = high[axis].max(place[axis]);
            }
        }
        let size = (0..3).map(|axis| (high[axis] - low[axis]).powi(2));
        let size = size.sum::<f32>().sqrt();
        if !(size.is_finite() && size > 0.0) {
            return Ok(None);
        }
        let start = base.as_ref().unwrap_or(&frames[0]);
        let kept = keep(&frames, times, start, size * NEAR, most.min(SHAPES));
        if kept.error > size * NEAR * 1.001 {
            self.context.note(format!(
                "{} changes its shape more often than {} shapes can follow; points are up to {:.2} % of its size off",
                prim.path().as_str(),
                kept.shapes.len(),
                kept.error / size * 100.0
            ));
        }
        Ok(Some((base, kept, frames)))
    }

    /// Lets the normals follow the shapes. Returns them for the points, some
    /// of which are split where their faces do not share a normal.
    pub(super) fn move_normals(
        &mut self,
        prim: &Prim,
        surface: &mut Surface,
        points: &mut Points,
        moves: &Moves,
    ) -> Result<Vec<[f32; 3]>> {
        let Some(layer) = surface.normals.take() else {
            return Ok(match surface.smooth {
                true => shade(surface, points, None),
                false => Vec::new(),
            });
        };
        let mut all = vec![layer];
        let room = self.context.room;
        let sampled = self.sampled(prim, surface, moves, &all[0].values)?;
        if let Some(lists) = sampled {
            all[0].values.clone_from(&lists[0]);
            let first = &all[0];
            let more: Vec<_> = lists[1..].iter().map(|list| first.with(list)).collect();
            all.extend(more);
        }
        // Corners stay together where they agree at every moment.
        let mut known: HashMap<Vec<u32>, i32> = HashMap::new();
        let mut of: Vec<u32> = Vec::new();
        let mut normals: Vec<Vec<[f32; 3]>> = vec![Vec::new(); all.len()];
        let mut start = 0;
        for (face, count) in surface.counts.iter().enumerate() {
            let count = usize::try_from(*count).unwrap_or(0);
            let end = (start + count).min(surface.corners.len());
            let face_corners = surface.corners.get_mut(start..end).unwrap_or_default();
            for (corner, slot) in (start..end).zip(face_corners) {
                let Ok(point) = u32::try_from(*slot) else {
                    continue;
                };
                if point as usize >= points.positions.len() {
                    continue;
                }
                let own = all.iter().map(|layer| {
                    let normal = layer.get(face, point, corner);
                    unit(normal.unwrap_or_default())
                });
                let own: Vec<[f32; 3]> = own.collect();
                let mut key = vec![point];
                key.extend(own.iter().flatten().map(|v| v.to_bits()));
                let next = of.len() as i32;
                let part = *known.entry(key).or_insert(next);
                if part == next {
                    of.push(point);
                    for (list, normal) in normals.iter_mut().zip(own) {
                        list.push(normal);
                    }
                }
                *slot = part;
            }
            start = end;
        }
        drop(known);
        self.context.room = room;
        let lists = 24 * (1 + points.morphs.len());
        self.context.spend(of.len().saturating_mul(lists))?;
        gather(surface, points, &of);
        let base = normals.swap_remove(0);
        if !normals.is_empty() {
            // `swap_remove` put the last list first.
            normals.rotate_left(1);
            let first = points.morphs.len() - moves.names.len();
            for (morph, list) in points.morphs[first..].iter_mut().zip(&normals) {
                let pairs = list.iter().zip(&base);
                morph.normals = pairs
                    .map(|(a, b)| std::array::from_fn(|i| a[i] - b[i]))
                    .collect();
            }
        }
        // What the file does not say follows from the faces.
        if points.morphs.iter().any(|morph| morph.normals.is_empty()) {
            shade(surface, points, None);
        }
        Ok(base)
    }

    /// The normals a file has for each of the shapes, those of the first
    /// shape in front.
    fn sampled(
        &mut self,
        prim: &Prim,
        surface: &Surface,
        moves: &Moves,
        usual: &[[f32; 3]],
    ) -> Result<Option<Vec<Vec<[f32; 3]>>>> {
        let mut attribute = prim.attribute("primvars:normals");
        if values::first(&attribute).is_none() {
            attribute = prim.attribute("normals");
        }
        let times = attribute.time_sample_times().unwrap_or_default();
        let indices = prim.attribute(format!("{}:indices", attribute.name()));
        let steady = indices.time_sample_times().is_ok_and(|t| t.len() < 2);
        let lists = moves.names.len() + 1;
        let bytes = (usual.len() + surface.corners.len() * 2).saturating_mul(24 * lists);
        if times.len() < 2 || !steady || bytes > self.context.room / 2 {
            return Ok(None);
        }
        self.context.spend(bytes)?;
        let query = attribute.query();
        let first = match moves.rested {
            true => values::resting(&attribute),
            false => values::over(&query, TimeCode::new(moves.times[0])),
        };
        let mut all = vec![first];
        let moments = moves.moments.iter();
        all.extend(moments.map(|time| values::over(&query, TimeCode::new(*time))));
        let lists = all.into_iter().map(|value| {
            let list = value.and_then(values::vectors3)?;
            (list.len() == usual.len()).then_some(list)
        });
        Ok(lists.collect())
    }
}
