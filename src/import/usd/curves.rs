//! Curves as tubes, or as flat ribbons when they have normals.

use std::collections::HashMap;
use std::ops::Range;

use glam::{Quat, Vec3};
use gltf_kit::{Index, Node};
use openusd::usd::{Attribute, Prim};

use super::super::CURVES;
use super::mesh::{Layer, On, Surface};
use super::subdivide::Blend;
use super::{kind, source, values, Import, Inherited};
use crate::error::Result;

/// Sides of a tube and steps along each piece of a curve, from ropes to hair.
const SETTINGS: [(usize, usize); 6] = [(16, 8), (12, 6), (8, 4), (6, 3), (4, 2), (3, 1)];
/// The highest order of NURBS that is read.
const ORDER: usize = 16;

/// Curves that wait to be drawn.
pub(super) struct Strands {
    pub node: Index<Node>,
    pub prim: Prim,
    pub here: Inherited,
    /// Copies of the node, which show the same mesh.
    pub copies: Vec<Index<Node>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Basis {
    Linear,
    Bezier,
    Bspline,
    CatmullRom,
    Nurbs,
}

/// One curve of a prim.
struct Curve {
    /// Its points, and its place in the list of the prim.
    points: Range<usize>,
    slot: usize,
    /// Its pieces, and the first of its values between them.
    pieces: usize,
    varying: usize,
    closed: bool,
    /// For NURBS: the first knot, the order and the part that is drawn.
    knots: usize,
    order: usize,
    range: [f64; 2],
}

/// The curves of a prim.
struct Plan {
    basis: Basis,
    pinned: bool,
    flat: bool,
    /// How many are listed, also those that cannot be drawn.
    listed: usize,
    curves: Vec<Curve>,
    points: Vec<[f32; 3]>,
    /// How many values lie between pieces.
    varying: usize,
    knots: Vec<f64>,
    weights: Vec<f64>,
}

/// Points along all curves of a prim.
struct Samples {
    /// What each is made of: the points, and the values between pieces.
    vertex: Blend,
    varying: Blend,
    /// The curve each belongs to.
    slots: Vec<usize>,
    /// Those of each curve, and whether it is closed.
    curves: Vec<(Range<usize>, bool)>,
}

impl Plan {
    fn triangles(&self, (sides, steps): (usize, usize)) -> usize {
        let straight = |curve: &Curve| match self.basis {
            Basis::Linear => true,
            Basis::Nurbs => curve.order == 2,
            _ => false,
        };
        let of = |curve: &Curve| {
            let steps = if straight(curve) { 1 } else { steps };
            match self.flat {
                true => curve.pieces * steps * 2,
                false if sides < 4 || curve.closed => curve.pieces * steps * sides * 2,
                false => curve.pieces * steps * sides * 2 + (sides - 2) * 2,
            }
        };
        self.curves.iter().map(of).fold(0, usize::saturating_add)
    }

    fn samples(&self, steps: usize) -> Samples {
        let mut out = Samples {
            vertex: Blend::new(self.points.len()),
            varying: Blend::new(self.varying),
            slots: Vec::new(),
            curves: Vec::new(),
        };
        for curve in &self.curves {
            let first = out.slots.len();
            let closed = match self.basis {
                Basis::Nurbs => self.nurbs(curve, steps, &mut out),
                _ => {
                    self.pieces(curve, steps, &mut out);
                    curve.closed
                }
            };
            out.slots.resize(out.vertex.len(), curve.slot);
            out.curves.push((first..out.slots.len(), closed));
        }
        out
    }

    /// The value between pieces at `part` of the piece `at`.
    fn between(curve: &Curve, at: usize, part: f32) -> [(u32, f32); 2] {
        let next = match curve.closed && at + 1 == curve.pieces {
            true => 0,
            false => at + 1,
        };
        let slot = |at: usize| (curve.varying + at) as u32;
        [(slot(at), 1.0 - part), (slot(next), part)]
    }

    fn pieces(&self, curve: &Curve, steps: usize, out: &mut Samples) {
        let count = curve.points.len();
        let steps = if self.basis == Basis::Linear {
            1
        } else {
            steps
        };
        let last = curve.pieces * steps + usize::from(!curve.closed);
        for step in 0..last {
            // The end belongs to the last piece.
            let piece = (step / steps).min(curve.pieces - 1);
            let t = (step - piece * steps) as f32 / steps as f32;
            let s = 1.0 - t;
            out.varying.push(Self::between(curve, piece, t));
            let (t2, t3) = (t * t, t * t * t);
            let weights = match self.basis {
                Basis::Linear => [s, t, 0.0, 0.0],
                Basis::Bezier => [s * s * s, 3.0 * s * s * t, 3.0 * s * t2, t3],
                Basis::Bspline => [
                    s * s * s / 6.0,
                    (3.0 * t3 - 6.0 * t2 + 4.0) / 6.0,
                    (3.0 * (t + t2 - t3) + 1.0) / 6.0,
                    t3 / 6.0,
                ],
                _ => [
                    (2.0 * t2 - t3 - t) / 2.0,
                    (3.0 * t3 - 5.0 * t2 + 2.0) / 2.0,
                    (4.0 * t2 - 3.0 * t3 + t) / 2.0,
                    (t3 - t2) / 2.0,
                ],
            };
            let start = piece * if self.basis == Basis::Bezier { 3 } else { 1 };
            let slot = |at: usize| (curve.points.start + at % count) as u32;
            let mut terms: Vec<(u32, f32)> = Vec::with_capacity(8);
            for (at, weight) in weights.into_iter().enumerate() {
                if weight == 0.0 {
                    continue;
                }
                if !self.pinned {
                    terms.push((slot(start + at), weight));
                    continue;
                }
                // Pinned curves go on behind their ends as far as before them.
                match start + at {
                    0 => terms.extend([(slot(0), 2.0 * weight), (slot(1), -weight)]),
                    at if at > count => {
                        let ends = [(slot(count - 1), 2.0 * weight), (slot(count - 2), -weight)];
                        terms.extend(ends);
                    }
                    at => terms.push((slot(at - 1), weight)),
                }
            }
            out.vertex.push(terms);
        }
    }

    /// Returns whether the curve ends where it begins.
    fn nurbs(&self, curve: &Curve, steps: usize, out: &mut Samples) -> bool {
        let (order, count) = (curve.order, curve.points.len());
        let steps = if order == 2 { 1 } else { steps };
        let knots = &self.knots[curve.knots..curve.knots + count + order];
        let mut list: Vec<(usize, f64)> = Vec::new();
        let mut end = None;
        for span in order - 1..count {
            let from = knots[span].max(curve.range[0]);
            let to = knots[span + 1].min(curve.range[1]);
            if to > from {
                let step = |step| from + (to - from) * step as f64 / steps as f64;
                list.extend((0..steps).map(|at| (span, step(at))));
                end = Some((span, to));
            }
        }
        list.extend(end);
        let mut sums = Vec::with_capacity(list.len());
        for (span, at) in &list {
            // The weights of the points of a span, order by order.
            let mut own = [0.0f64; ORDER];
            own[0] = 1.0;
            for degree in 1..order {
                let mut carry = 0.0;
                for slot in 0..degree {
                    let (high, low) = (knots[span + slot + 1], knots[span + slot + 1 - degree]);
                    let share = own[slot] / (high - low);
                    own[slot] = carry + (high - at) * share;
                    carry = (at - low) * share;
                }
                own[degree] = carry;
            }
            let first = curve.points.start + span + 1 - order;
            let weight = |slot: usize| match self.weights.get(first + slot) {
                Some(weight) => *weight,
                None => 1.0,
            };
            let mut terms: Vec<f64> = (0..order).map(|slot| own[slot] * weight(slot)).collect();
            let sum: f64 = terms.iter().sum();
            if sum > 0.0 && sum.is_finite() {
                terms.iter_mut().for_each(|term| *term /= sum);
            } else {
                terms.copy_from_slice(&own[..order]);
            }
            let terms = terms.iter().enumerate();
            let terms: Vec<(u32, f32)> = terms
                .map(|(slot, weight)| ((first + slot) as u32, *weight as f32))
                .collect();
            let (low, high) = (knots[*span], knots[span + 1]);
            let part = ((at - low) / (high - low)) as f32;
            let between = Self::between(curve, span + 1 - order, part);
            sums.push(terms.iter().fold(Vec3::ZERO, |sum, (point, weight)| {
                sum + Vec3::from(self.points[*point as usize]) * *weight
            }));
            out.vertex.push(terms);
            out.varying.push(between);
        }
        let size = sums.iter().map(|p| p.distance(sums[0]));
        let size = size.fold(0.0, f32::max);
        matches!((sums.first(), sums.last()), (Some(a), Some(b))
            if sums.len() > 3 && a.distance(*b) <= size * 1e-5)
    }
}

impl Import<'_> {
    /// Draws all curves of the file, the finer the fewer there are. Every copy
    /// counts, as it does for whoever draws the model.
    pub(super) fn curves(&mut self) -> Result<()> {
        let mut all = std::mem::take(&mut self.strands);
        let limit = self.context.choices.curves.unwrap_or(CURVES);
        if limit == 0 {
            for strands in &all {
                let kind = kind(&strands.prim);
                let what = format!("{kind} prims were left out, as --curves 0 asks");
                self.count(what, &strands.prim);
            }
            return Ok(());
        }
        // Guides and rigs have no widths, nor do they mean to be seen.
        all.retain(|strands| {
            let wide = is_wide(&strands.prim);
            if !wide {
                let what = "curves without widths, as guides and rigs are, were left out";
                self.count(what, &strands.prim);
            }
            wide
        });
        let limit = limit as usize;
        let mut known: HashMap<String, usize> = HashMap::new();
        let mut costs: Vec<[usize; SETTINGS.len()]> = Vec::new();
        let mut often: Vec<usize> = Vec::new();
        let mut prims = Vec::new();
        for strands in &all {
            let name = source(&strands.prim);
            let shown = strands.copies.len() + 1;
            if let Some(slot) = known.get(&name) {
                often[*slot] += shown;
                continue;
            }
            // This is read again when it is drawn.
            let room = self.context.room;
            let plan = self.plan(&strands.prim, false)?;
            self.context.room = room;
            known.insert(name, costs.len());
            costs.push(SETTINGS.map(|setting| plan.triangles(setting)));
            often.push(shown);
            prims.push(&strands.prim);
        }
        for (cost, often) in costs.iter_mut().zip(often) {
            *cost = cost.map(|cost| cost.saturating_mul(often));
        }
        let mut most = limit;
        let last = SETTINGS.len() - 1;
        let chosen = loop {
            let fits = |cost: &[usize; SETTINGS.len()]| {
                let first = cost.iter().position(|cost| *cost <= most);
                first.unwrap_or(last)
            };
            let chosen: Vec<usize> = costs.iter().map(fits).collect();
            let pairs = costs.iter().zip(&chosen);
            let sum = pairs.map(|(cost, setting)| cost[*setting]);
            let sum = sum.fold(0, usize::saturating_add);
            if sum > limit && most == 0 {
                for prim in prims {
                    let kind = kind(prim);
                    let what = format!(
                        "{kind} prims were left out: all curves together have at least {sum} \
                         triangles, and --curves allows {limit}"
                    );
                    self.count(what, prim);
                }
                return Ok(());
            }
            if sum <= limit {
                break chosen;
            }
            most /= 2;
        };
        for (prim, setting) in prims.into_iter().zip(&chosen) {
            if *setting > 0 {
                let what = format!(
                    "curves got fewer sides and steps, so that all together stay within the \
                     {limit} triangles that --curves allows"
                );
                self.count(what, prim);
            }
        }
        for (name, slot) in known {
            self.fineness.insert(name, SETTINGS[chosen[slot]]);
        }
        for strands in &all {
            self.drawn(&strands.prim, &strands.here, strands.node)?;
            let doc = &mut self.context.asset.document;
            let mesh = doc[strands.node].mesh;
            for copy in &strands.copies {
                doc[*copy].mesh = mesh;
            }
        }
        Ok(())
    }

    /// Reads which curves a prim has; `tell` says what is wrong with them.
    fn plan(&mut self, prim: &Prim, tell: bool) -> Result<Plan> {
        let word = |name: &str| values::word(prim, name).unwrap_or_default();
        let nurbs = kind(prim) == "NurbsCurves";
        let basis = match (nurbs, &*word("type"), &*word("basis")) {
            (true, ..) => Basis::Nurbs,
            (_, "linear", _) => Basis::Linear,
            (_, _, "bspline") => Basis::Bspline,
            (_, _, "catmullRom") => Basis::CatmullRom,
            _ => Basis::Bezier,
        };
        let wrap = word("wrap");
        let periodic = wrap == "periodic" && !nurbs;
        let pinned = wrap == "pinned" && matches!(basis, Basis::Bspline | Basis::CatmullRom);
        let counts = self.list(&prim.attribute("curveVertexCounts"), values::integers)?;
        let counts = counts.unwrap_or_default();
        let points = self.list(&prim.attribute("points"), values::vectors3)?;
        let points = points.unwrap_or_default();
        let (mut knots, mut weights, mut orders) = (Vec::new(), Vec::new(), Vec::new());
        let mut ranges: Vec<f64> = Vec::new();
        if nurbs {
            let mut wide = |name: &str| {
                self.list(&prim.attribute(name), values::doubles)
                    .map(Option::unwrap_or_default)
            };
            knots = wide("knots")?;
            weights = wide("pointWeights")?;
            ranges = wide("ranges")?;
            let own = self.list(&prim.attribute("order"), values::integers)?;
            orders = own.unwrap_or_default();
            if weights.len() != points.len() {
                weights.clear();
            }
        }
        self.context
            .spend(counts.len().saturating_mul(size_of::<Curve>()))?;
        let mut plan = Plan {
            basis,
            pinned,
            flat: self.is_ribbon(prim),
            listed: counts.len(),
            curves: Vec::new(),
            points,
            varying: 0,
            knots,
            weights,
        };
        let (mut first, mut knot, mut lost) = (0usize, 0usize, 0usize);
        for (slot, count) in counts.iter().enumerate() {
            let count = usize::try_from(*count).unwrap_or(0);
            let end = first.saturating_add(count);
            let mut curve = Curve {
                points: first..end,
                slot,
                pieces: 0,
                varying: plan.varying,
                closed: periodic && count > 2,
                knots: knot,
                order: 0,
                range: [f64::NEG_INFINITY, f64::INFINITY],
            };
            curve.pieces = match basis {
                Basis::Linear if curve.closed => count,
                Basis::Bezier if curve.closed => count / 3,
                Basis::Bspline | Basis::CatmullRom if curve.closed => count,
                Basis::Linear => count.saturating_sub(1),
                Basis::Bezier if count >= 4 => (count - 4) / 3 + 1,
                Basis::Bspline | Basis::CatmullRom if pinned => count.saturating_sub(1),
                Basis::Bspline | Basis::CatmullRom => count.saturating_sub(3),
                Basis::Nurbs => {
                    let order = orders.get(slot).copied().unwrap_or(0);
                    curve.order = usize::try_from(order).unwrap_or(0);
                    knot = knot.saturating_add(count).saturating_add(curve.order);
                    if let Some([low, high]) = ranges.get(slot * 2..slot * 2 + 2) {
                        if low < high {
                            curve.range = [*low, *high];
                        }
                    }
                    let own = plan.knots.get(curve.knots..knot);
                    let grows = own.is_some_and(|own| {
                        own.is_sorted() && own.iter().all(|knot| knot.is_finite())
                    });
                    match (2..=ORDER.min(count)).contains(&curve.order) && grows {
                        true => count + 1 - curve.order,
                        false => 0,
                    }
                }
                Basis::Bezier => 0,
            };
            first = end;
            if curve.pieces == 0 || end > plan.points.len() {
                lost += 1;
                if end > plan.points.len() {
                    lost += counts.len() - slot - 1;
                    break;
                }
                continue;
            }
            plan.varying += curve.pieces + usize::from(!curve.closed);
            plan.curves.push(curve);
        }
        if lost > 0 && tell {
            let name = prim.path().as_str().to_owned();
            let what = "curves that lack points or knots, which were left out";
            self.context.note(format!("{name} has {lost} {what}"));
        }
        Ok(plan)
    }

    /// Whether curves are flat.
    pub(super) fn is_ribbon(&self, prim: &Prim) -> bool {
        let names = ["primvars:normals", "normals"];
        names.iter().any(|name| {
            let normals = values::of(prim, name).and_then(values::vectors3);
            normals.is_some_and(|normals| !normals.is_empty())
        })
    }

    /// The surface around the curves of a prim.
    pub(super) fn strands(&mut self, prim: &Prim, look: Option<usize>) -> Result<Surface> {
        let setting = self.fineness.get(&source(prim)).copied();
        let (sides, steps) = setting.unwrap_or(SETTINGS[SETTINGS.len() - 1]);
        let plan = self.plan(prim, true)?;
        let moves = |name: &str| {
            let times = prim.attribute(name).time_sample_times();
            times.is_ok_and(|times| times.len() > 1)
        };
        if moves("points") || moves("widths") {
            self.count("curves move; their first shape was used", prim);
        }
        if values::first(&prim.attribute("primvars:skel:jointIndices")).is_some() {
            self.count("curves do not follow the joints they name", prim);
        }
        let triangles = plan.triangles((sides, steps));
        self.context.spend(triangles.saturating_mul(120))?;
        let samples = plan.samples(steps);
        let places: Vec<[f32; 3]> = samples.vertex.apply(&plan.points);

        let mut widths = None;
        for name in ["primvars:widths", "widths"] {
            if widths.is_none() {
                let own = prim.attribute(name);
                let read = |value| values::floats(value).map(|v| v.into_iter().map(|v| [v]));
                let read = |value| read(value).map(Iterator::collect);
                widths = self.along(prim, &own, &plan, &samples, read)?;
            }
        }
        // There are some, but too few; this was told.
        let Some(widths) = widths else {
            return Ok(Surface::default());
        };
        let radii: Vec<f32> = widths
            .iter()
            .map(|[width]| if *width > 0.0 { width / 2.0 } else { 0.0 })
            .collect();
        let mut normals = None;
        for name in ["primvars:normals", "normals"] {
            if normals.is_none() {
                let own = prim.attribute(name);
                normals = self.along(prim, &own, &plan, &samples, values::vectors3)?;
            }
        }

        let mut skin = Skin::default();
        for (range, closed) in &samples.curves {
            let mut line = Line::new(range.clone(), &places, *closed);
            if line.at.len() < 2 {
                continue;
            }
            let start = (skin.points.len(), skin.corners.len());
            match &normals {
                Some(normals) if plan.flat => line.ribbon(&mut skin, &radii, normals),
                _ => line.tube(&mut skin, &radii, sides),
            }
            let made = skin.points.get(start.0..).unwrap_or_default();
            if !made.iter().flatten().all(|v| v.is_finite()) {
                self.count("curves reach too far for numbers and were left out", prim);
                skin.points.truncate(start.0);
                skin.normals.truncate(start.0);
                skin.of.truncate(start.0);
                skin.corners.truncate(start.1);
            }
        }

        let mut surface = Surface {
            counts: vec![3; skin.corners.len() / 3],
            corners: skin.corners,
            normals: Some(Layer {
                values: skin.normals,
                indices: None,
                on: On::Point,
            }),
            points: skin.points,
            ..Surface::default()
        };
        fn at<T>(values: Vec<T>, of: &[i32]) -> Layer<T> {
            Layer {
                values,
                indices: Some(of.to_vec()),
                on: On::Point,
            }
        }
        fn one<T: Copy>(list: Option<Vec<T>>) -> Option<Layer<T>> {
            list?.first().copied().map(Layer::all)
        }
        let color = look.and_then(|look| self.looks[look].color.clone());
        let color = color.unwrap_or_else(|| "displayColor".to_owned());
        let color = prim.attribute(format!("primvars:{color}"));
        let color = match steady(&color) {
            true => one(self.list(&color, values::colors)?),
            false => self
                .along(prim, &color, &plan, &samples, values::colors)?
                .map(|list| at(list, &skin.of)),
        };
        surface.colors = color.filter(|layer| !layer.values.is_empty());
        let clear = prim.attribute("primvars:displayOpacity");
        let clear = match steady(&clear) {
            true => one(self.list(&clear, values::floats)?),
            false => {
                let read = |value| values::floats(value).map(|v| v.into_iter().map(|v| [v]));
                let read = |value| read(value).map(Iterator::collect);
                let list: Option<Vec<[f32; 1]>> =
                    self.along(prim, &clear, &plan, &samples, read)?;
                list.map(|list| at(list.into_flattened(), &skin.of))
            }
        };
        surface.opacity = clear.filter(|layer| !layer.values.is_empty());
        for set in self.sets(prim)? {
            let read = values::vectors2;
            if let Some(list) = self.along(prim, &set, &plan, &samples, read)? {
                let name = set.name().trim_start_matches("primvars:").to_owned();
                surface.coordinates.push((name, at(list, &skin.of)));
            }
        }
        Ok(surface)
    }

    /// The values of an attribute at the samples along curves.
    fn along<const N: usize>(
        &mut self,
        prim: &Prim,
        attribute: &Attribute,
        plan: &Plan,
        samples: &Samples,
        read: impl Fn(openusd::vt::Value) -> Option<Vec<[f32; N]>>,
    ) -> Result<Option<Vec<[f32; N]>>> {
        let Some(mut list) = self.list(attribute, read)? else {
            return Ok(None);
        };
        let indices = prim.attribute(format!("{}:indices", attribute.name()));
        if let Some(indices) = self.list(&indices, values::integers)? {
            let own = |at: &i32| usize::try_from(*at).ok().and_then(|at| list.get(at));
            self.context.spend(indices.len().saturating_mul(4 * N))?;
            let own = indices.iter().map(|at| own(at).copied());
            list = own.map(|own| own.unwrap_or([0.0; N])).collect();
        }
        if list.is_empty() {
            return Ok(None);
        }
        if plan.pinned && list.len() < plan.varying {
            // OpenUSD itself counts these values without the added ends.
            let mut slots = Vec::with_capacity(plan.varying);
            let mut first = 0;
            for curve in &plan.curves {
                let count = curve.points.len();
                let size = count.saturating_sub(2).max(2);
                let of = |at: usize| match count {
                    0..=3 => at * 2 / count,
                    _ => at.clamp(1, size) - 1,
                };
                slots.extend((0..count).map(|at| first + of(at)));
                first += size;
            }
            if first == list.len() && slots.len() == plan.varying {
                list = slots.iter().map(|at| list[*at]).collect();
            }
        }
        let (points, count) = (plan.points.len(), samples.slots.len());
        self.context.spend(count.saturating_mul(4 * N))?;
        let word = attribute.metadata::<openusd::tf::Token>("interpolation");
        let word = word.ok().flatten();
        let word = word.as_ref().map(|word| word.as_str());
        let size = list.len();
        let all = |value: [f32; N]| Some(vec![value; count]);
        let each = |list: &[[f32; N]]| Some(samples.slots.iter().map(|at| list[*at]).collect());
        let own = match word {
            Some("constant") => all(list[0]),
            Some("uniform") if size >= plan.listed => each(&list),
            Some("varying" | "faceVarying") if size >= plan.varying => {
                Some(samples.varying.apply(&list))
            }
            Some("vertex") | None if size >= points => Some(samples.vertex.apply(&list)),
            // Many files do not say what they mean, but the number tells it.
            _ if size == 1 => all(list[0]),
            _ if size == points => Some(samples.vertex.apply(&list)),
            _ if size == plan.varying => Some(samples.varying.apply(&list)),
            _ if size == plan.listed => each(&list),
            _ => {
                let name = attribute.name().trim_start_matches("primvars:");
                self.count(format!("curves have too few values of {name:?}"), prim);
                None
            }
        };
        Ok(own)
    }
}

/// Whether curves say how wide they are.
fn is_wide(prim: &Prim) -> bool {
    let names = ["primvars:widths", "widths"];
    names.iter().any(|name| {
        let widths = values::of(prim, name).and_then(values::floats);
        widths.is_some_and(|widths| !widths.is_empty())
    })
}

/// Whether an attribute has one value for the whole prim.
fn steady(attribute: &Attribute) -> bool {
    let word = attribute.metadata::<openusd::tf::Token>("interpolation");
    let word = word.ok().flatten();
    match word {
        Some(word) => word.as_str() == "constant",
        None => {
            let one = |list: Vec<[f32; 4]>| list.len() <= 1;
            let list = values::first(attribute).and_then(values::colors);
            list.is_none_or(one)
        }
    }
}

/// The surface around curves.
#[derive(Default)]
struct Skin {
    points: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    /// The sample each point belongs to.
    of: Vec<i32>,
    corners: Vec<i32>,
}

impl Skin {
    fn point(&mut self, place: Vec3, normal: Vec3, of: usize) {
        self.points.push(place.to_array());
        self.normals.push(normal.to_array());
        self.of.push(of as i32);
    }

    fn face(&mut self, corners: [usize; 3]) {
        self.corners.extend(corners.map(|corner| corner as i32));
    }
}

/// A curve as a line through points that all differ from the next.
struct Line {
    /// The samples, with their places.
    at: Vec<(usize, Vec3)>,
    closed: bool,
}

impl Line {
    fn new(range: Range<usize>, places: &[[f32; 3]], closed: bool) -> Self {
        let places = range.map(|at| (at, Vec3::from(places[at])));
        let mut at: Vec<(usize, Vec3)> = places.filter(|(_, place)| place.is_finite()).collect();
        let first = at.first().map_or(Vec3::ZERO, |(_, place)| *place);
        let size = at.iter().map(|(_, place)| place.distance(first));
        let near = size.fold(0.0, f32::max) * 1e-6;
        at.dedup_by(|b, a| a.1.distance(b.1) <= near);
        if closed {
            while at.len() > 1 && at[at.len() - 1].1.distance(first) <= near {
                at.pop();
            }
        }
        let closed = closed && at.len() > 2;
        Self { at, closed }
    }

    /// The directions into and out of a sample.
    fn ways(&self, at: usize) -> [Vec3; 2] {
        let count = self.at.len();
        let way = |a: usize| {
            let (from, to) = (self.at[a % count].1, self.at[(a + 1) % count].1);
            (to - from).normalize_or(Vec3::X)
        };
        match (self.closed, at) {
            (false, 0) => [way(0); 2],
            (false, at) if at + 1 == count => [way(at - 1); 2],
            _ => [way(at + count - 1), way(at)],
        }
    }

    fn tangent([into, out]: [Vec3; 2]) -> Vec3 {
        (into + out).try_normalize().unwrap_or(into)
    }

    /// How much wider a bend is, and in which direction, so that the pieces
    /// beside it keep their width.
    fn bend([into, out]: [Vec3; 2]) -> (Vec3, f32) {
        let half = ((1.0 + into.dot(out)) / 2.0).max(0.0).sqrt();
        let more = (1.0 / half.max(0.5)) - 1.0;
        ((out - into).normalize_or_zero(), more)
    }

    fn tube(&mut self, skin: &mut Skin, radii: &[f32], sides: usize) {
        let count = self.at.len();
        // One direction across is carried along without twisting.
        let mut across = Vec::with_capacity(count);
        let tangents: Vec<Vec3> = (0..count).map(|at| Self::tangent(self.ways(at))).collect();
        let mut own = tangents[0].any_orthonormal_vector();
        for (at, tangent) in tangents.iter().enumerate() {
            if at > 0 {
                own = Quat::from_rotation_arc(tangents[at - 1], *tangent) * own;
                own = own.reject_from_normalized(*tangent);
                own = own.normalize_or(tangent.any_orthonormal_vector());
            }
            across.push(own);
        }
        if self.closed {
            // What is missing to meet the start is spread over all.
            let end = Quat::from_rotation_arc(tangents[count - 1], tangents[0]) * own;
            let side = tangents[0].cross(across[0]);
            let missing = -end.dot(side).atan2(end.dot(across[0]));
            for (at, own) in across.iter_mut().enumerate() {
                let turn = missing * at as f32 / count as f32;
                *own = Quat::from_axis_angle(tangents[at], turn) * *own;
            }
        }
        let first = skin.points.len();
        let turns: Vec<(f32, f32)> = (0..sides)
            .map(|side| (std::f32::consts::TAU * side as f32 / sides as f32).sin_cos())
            .collect();
        for (at, (sample, place)) in self.at.iter().enumerate() {
            let (tangent, u) = (tangents[at], across[at]);
            let v = tangent.cross(u);
            let (wide, more) = Self::bend(self.ways(at));
            // Where a tube gets thinner its sides look forward.
            let (a, b) = match self.closed {
                true => ((at + count - 1) % count, (at + 1) % count),
                false => (at.saturating_sub(1), (at + 1).min(count - 1)),
            };
            let length = self.at[a].1.distance(*place) + self.at[b].1.distance(*place);
            let slope = (radii[self.at[b].0] - radii[self.at[a].0]) / length.max(f32::MIN_POSITIVE);
            for (sin, cos) in &turns {
                let out = u * *cos + v * *sin;
                let offset = (out + wide * (out.dot(wide) * more)) * radii[*sample];
                let normal = (out - tangent * slope).normalize_or(out);
                skin.point(*place + offset, normal, *sample);
            }
        }
        let thin = |at: usize| radii[self.at[at].0] == 0.0;
        for at in 0..count - usize::from(!self.closed) {
            let next = (at + 1) % count;
            let (a, b) = (first + at * sides, first + next * sides);
            for side in 0..sides {
                let other = (side + 1) % sides;
                if !thin(at) {
                    skin.face([a + side, a + other, b + other]);
                }
                if !thin(next) {
                    skin.face([a + side, b + other, b + side]);
                }
            }
        }
        // Three sides are for hair, whose ends nobody sees.
        if self.closed || sides < 4 {
            return;
        }
        for (at, sign) in [(0, -1.0), (count - 1, 1.0)] {
            if thin(at) {
                continue;
            }
            let cap = skin.points.len();
            for side in 0..sides {
                let place = Vec3::from(skin.points[first + at * sides + side]);
                skin.point(place, tangents[at] * sign, self.at[at].0);
            }
            for side in 1..sides - 1 {
                skin.face(match sign > 0.0 {
                    true => [cap, cap + side, cap + side + 1],
                    false => [cap, cap + side + 1, cap + side],
                });
            }
        }
    }

    fn ribbon(&mut self, skin: &mut Skin, radii: &[f32], normals: &[[f32; 3]]) {
        let count = self.at.len();
        let first = skin.points.len();
        let mut last = None;
        for (at, (sample, place)) in self.at.iter().enumerate() {
            let ways = self.ways(at);
            let tangent = Self::tangent(ways);
            let side = Vec3::from(normals[*sample]).cross(tangent);
            let usual = last.unwrap_or(tangent.any_orthonormal_vector());
            let side = side.try_normalize().unwrap_or(usual);
            last = Some(side);
            let (wide, more) = Self::bend(ways);
            let offset = (side + wide * (side.dot(wide) * more)) * radii[*sample];
            let normal = tangent.cross(side).normalize_or(Vec3::Z);
            skin.point(*place - offset, normal, *sample);
            skin.point(*place + offset, normal, *sample);
        }
        let thin = |at: usize| radii[self.at[at].0] == 0.0;
        for at in 0..count - usize::from(!self.closed) {
            let next = (at + 1) % count;
            let (a, b) = (first + at * 2, first + next * 2);
            if !thin(at) {
                skin.face([a, b + 1, a + 1]);
            }
            if !thin(next) {
                skin.face([a, b, b + 1]);
            }
        }
    }
}
