//! Subdivision surfaces of USD: what a file says about their rounding, and
//! the rounded mesh in place of the cage.

use std::cell::Cell;
use std::collections::HashMap;

use openusd::usd::Prim;

use super::super::soup::Points;
use super::mesh::{bend, Layer, On, Surface};
use super::subdivide::{Blend, Linear, Polygons, Scheme, Slots, Web};
use super::{values, Import};
use crate::error::{fail, Result};

/// The most triangles a model may have once it is rounded.
const TRIANGLES: usize = 20_000_000;

/// How a cage is rounded.
pub(super) struct Round {
    scheme: Scheme,
    levels: u8,
    cage: Polygons,
    linear: Linear,
    /// Faces that only shape the ones beside them.
    unseen: Vec<u32>,
}

impl Round {
    /// How many faces there are in the end, about.
    pub fn faces(&self) -> usize {
        self.cage.triangles(self.scheme, self.levels) / 2
    }
}

/// Values that follow the surface from level to level.
struct Spread<const N: usize> {
    values: Vec<[f32; N]>,
    slots: Slots,
    linear: Linear,
}

impl<const N: usize> Spread<N> {
    /// `None` for values that belong to whole faces or to the mesh.
    fn new(layer: &Layer<[f32; N]>, cage: &Polygons, linear: Linear) -> Option<Self> {
        let linear = match layer.on {
            On::Mesh | On::Face => return None,
            On::Varying => Linear::All,
            // Points take care of these themselves.
            On::Point => return None,
            On::Corner => linear,
        };
        // Faces share a value where both the point and the value are the same.
        let mut known: HashMap<(u32, [u32; N]), u32> = HashMap::new();
        let mut values = Vec::new();
        let mut at = Vec::with_capacity(cage.corners.len());
        for (corner, point) in cage.corners.iter().enumerate() {
            let value = layer.get(0, *point, corner).unwrap_or([0.0; N]);
            let next = values.len() as u32;
            let slot = *known
                .entry((*point, value.map(f32::to_bits)))
                .or_insert(next);
            if slot == next {
                values.push(value);
            }
            at.push(slot);
        }
        let count = values.len();
        Some(Self {
            values,
            slots: Slots { at, count },
            linear,
        })
    }

    fn split(&mut self, mesh: &Polygons, web: &Web, scheme: Scheme) {
        let (slots, blend) = mesh.split(web, scheme, Some((&self.slots, self.linear)));
        self.values = blend.apply(&self.values);
        self.slots = slots;
    }
}

/// A layer on its way through the levels.
enum Moving<const N: usize> {
    Spread(Spread<N>),
    /// Values of the points, which move as the points do.
    Points(Vec<[f32; N]>),
    Still,
}

impl<const N: usize> Moving<N> {
    fn new(layer: &Layer<[f32; N]>, cage: &Polygons, linear: Linear) -> Self {
        if layer.on == On::Point {
            let value = |point| layer.get(0, point as u32, 0).unwrap_or([0.0; N]);
            return Self::Points((0..cage.points).map(value).collect());
        }
        match Spread::new(layer, cage, linear) {
            Some(spread) => Self::Spread(spread),
            None => Self::Still,
        }
    }

    fn split(&mut self, mesh: &Polygons, web: &Web, scheme: Scheme, points: &Blend) {
        match self {
            Self::Spread(spread) => spread.split(mesh, web, scheme),
            Self::Points(values) => *values = points.apply(values),
            Self::Still => {}
        }
    }

    /// Puts the values back; `origin` are the faces of the cage.
    fn finish(self, layer: &mut Layer<[f32; N]>, origin: &[u32]) {
        let whole = |list: Vec<u32>| Some(list.into_iter().map(|v| v as i32).collect());
        match self {
            Self::Spread(spread) => {
                *layer = Layer {
                    values: spread.values,
                    indices: whole(spread.slots.at),
                    on: On::Corner,
                }
            }
            Self::Points(values) => {
                *layer = Layer {
                    values,
                    indices: None,
                    on: On::Point,
                }
            }
            Self::Still if layer.on == On::Face => {
                let at = |face: &u32| match &layer.indices {
                    Some(indices) => indices.get(*face as usize).copied().unwrap_or(-1),
                    None => *face as i32,
                };
                layer.indices = Some(origin.iter().map(at).collect());
            }
            Self::Still => {}
        }
    }
}

impl Import<'_> {
    /// How the cage is to be rounded; `None` when it stays as it is.
    pub(super) fn rounding(
        &mut self,
        prim: &Prim,
        scheme: &str,
        surface: &Surface,
    ) -> Result<Option<Round>> {
        let Some(levels) = self.context.choices.subdivide else {
            let what = "meshes are subdivision surfaces; the cage was read, not the round shape \
                        (--subdivide 2 rounds them)";
            self.count(what, prim);
            return Ok(None);
        };
        if levels == 0 || surface.counts.is_empty() {
            return Ok(None);
        }
        let scheme = match scheme {
            "catmullClark" => Scheme::CatmullClark,
            "loop" => Scheme::Loop,
            "bilinear" => Scheme::Bilinear,
            other => {
                self.count(format!("meshes round by the unknown rule {other:?}"), prim);
                return Ok(None);
            }
        };
        self.context.spend(surface.corners.len() * 8)?;
        let cage = Polygons::new(&surface.counts, &surface.corners, surface.points.len());
        // What is wrong with the faces is told later.
        let Some(mut cage) = cage else {
            return Ok(None);
        };
        if scheme == Scheme::Loop && cage.corners.len() != cage.origin.len() * 3 {
            let what = "meshes ask for the Loop rule but are not made of triangles; \
                        the cage was read";
            self.count(what, prim);
            return Ok(None);
        }
        self.creases(prim, &mut cage)?;
        let word = |name: &str| values::word(prim, name).unwrap_or_default();
        let linear = match &*word("faceVaryingLinearInterpolation") {
            "none" => Linear::None,
            "cornersOnly" => Linear::Corners,
            "cornersPlus2" => Linear::CornersMost,
            "boundaries" => Linear::Borders,
            "all" => Linear::All,
            _ => Linear::CornersMore,
        };
        let border = word("interpolateBoundary");
        if border == "none" || border == "edgeOnly" {
            cage.round_corners();
        }
        cage.smooth_triangles = word("triangleSubdivisionRule") == "smooth";
        let size = cage.triangles(scheme, levels);
        self.round_triangles = self.round_triangles.saturating_add(size);
        if self.round_triangles > TRIANGLES {
            return Err(fail!(
                "{levels} levels of --subdivide give the model more than {} million triangles; \
                 use fewer",
                TRIANGLES / 1_000_000
            ));
        }
        let web = cage.web();
        let unseen = match &*border {
            "none" => cage.border(&web),
            _ => Vec::new(),
        };
        if scheme == Scheme::Bilinear {
            cage.crease_all();
        }
        Ok(Some(Round {
            scheme,
            levels,
            cage,
            linear,
            unseen,
        }))
    }

    /// Reads which edges and corners are sharp.
    fn creases(&mut self, prim: &Prim, cage: &mut Polygons) -> Result<()> {
        let mut integers = |name: &str| self.list(&prim.attribute(name), values::integers);
        let lengths = integers("creaseLengths")?.unwrap_or_default();
        let indices = integers("creaseIndices")?.unwrap_or_default();
        let corners = integers("cornerIndices")?.unwrap_or_default();
        let mut floats = |name: &str| self.list(&prim.attribute(name), values::floats);
        let creases = floats("creaseSharpnesses")?.unwrap_or_default();
        let spikes = floats("cornerSharpnesses")?.unwrap_or_default();
        self.context
            .spend((indices.len() + corners.len()).saturating_mul(48))?;
        let point = |index: &i32| {
            let index = u32::try_from(*index).ok();
            index.filter(|index| (*index as usize) < cage.points)
        };
        let mut edges = Vec::new();
        let (mut start, mut done, mut wrong) = (0usize, 0usize, false);
        // One number for a whole crease, or one for each of its edges.
        let single = creases.len() == lengths.len();
        for (line, length) in lengths.iter().enumerate() {
            let length = usize::try_from(*length).unwrap_or(0);
            let end = start.saturating_add(length);
            let Some(own) = indices.get(start..end) else {
                wrong = true;
                break;
            };
            start = end;
            for (at, pair) in own.windows(2).enumerate() {
                let sharp = creases.get(if single { line } else { done + at });
                match (point(&pair[0]), point(&pair[1]), sharp) {
                    (Some(a), Some(b), Some(sharp)) => edges.push((a, b, *sharp)),
                    _ => wrong = true,
                }
            }
            done += length.saturating_sub(1);
        }
        let mut fixed = Vec::new();
        for (at, index) in corners.iter().enumerate() {
            match (point(index), spikes.get(at)) {
                (Some(point), Some(sharp)) => fixed.push((point, *sharp)),
                _ => wrong = true,
            }
        }
        for (a, b, sharp) in edges {
            cage.crease(a, b, sharp);
        }
        for (point, sharp) in fixed {
            cage.spike(point, sharp);
        }
        if wrong {
            self.count(
                "meshes have creases or corners that do not match them",
                prim,
            );
        }
        Ok(())
    }

    /// Rounds a surface and all that belongs to its points. Returns the
    /// normals at the new points.
    pub(super) fn round(
        &mut self,
        prim: &Prim,
        round: Round,
        surface: &mut Surface,
        points: &mut Points,
        part_of: &mut Vec<usize>,
    ) -> Result<Vec<[f32; 3]>> {
        let Round {
            scheme,
            levels,
            mut cage,
            linear,
            unseen,
        } = round;
        // There are about as many points as faces, or half as many, and up to
        // three times as many once folds split them.
        let faces = cage.triangles(scheme, levels) / 2;
        let lists = 3 + surface.coordinates.len() + 2 * points.morphs.len();
        let skin = usize::from(!points.joints.is_empty()) * 48;
        let colors = usize::from(surface.colors.is_some() || surface.opacity.is_some());
        let corners = 16 + 8 * surface.coordinates.len() + 16 * colors;
        let bytes = faces.saturating_mul(lists * 24 + skin + 6 * corners);
        self.context.spend(bytes).map_err(|_| {
            fail!(
                "rounding {} takes too much memory; use a lower --subdivide",
                prim.path().as_str()
            )
        })?;

        surface.normals = None;
        points.morphs.iter_mut().for_each(|m| m.normals.clear());
        // Faces with too few corners are no longer there.
        keep_corners(surface);
        let mut coordinates: Vec<Moving<2>> = Vec::new();
        for (_, layer) in &surface.coordinates {
            coordinates.push(Moving::new(layer, &cage, linear));
        }
        let colors = surface.colors.as_ref();
        let mut colors = colors.map(|layer| Moving::new(layer, &cage, linear));
        let mut opacity = surface.opacity.take().map(Layer::wide);
        let mut clear = opacity
            .as_ref()
            .map(|layer| Moving::new(layer, &cage, linear));
        let mut pulls = Pulls::take(points);
        for _ in 0..levels {
            let web = cage.web();
            let (slots, blend) = cage.split(&web, scheme, None);
            points.positions = blend.apply(&points.positions);
            for morph in &mut points.morphs {
                morph.positions = blend.apply(&morph.positions);
            }
            pulls.iter_mut().for_each(|pulls| pulls.split(&blend));
            for set in &mut coordinates {
                set.split(&cage, &web, scheme, &blend);
            }
            if let Some(colors) = &mut colors {
                colors.split(&cage, &web, scheme, &blend);
            }
            if let Some(clear) = &mut clear {
                clear.split(&cage, &web, scheme, &blend);
            }
            cage = cage.child(&web, scheme, &slots);
        }

        for (set, (_, layer)) in coordinates.into_iter().zip(&mut surface.coordinates) {
            set.finish(layer, &cage.origin);
        }
        if let (Some(colors), Some(layer)) = (colors, &mut surface.colors) {
            colors.finish(layer, &cage.origin);
        }
        if let (Some(clear), Some(layer)) = (clear, &mut opacity) {
            clear.finish(layer, &cage.origin);
        }
        surface.opacity = opacity.map(Layer::narrow);
        if let Some(pulls) = pulls {
            let more = self.context.choices.more_joints;
            let lost = pulls.give(points, more);
            if lost > 0.01 {
                self.context.note(format!(
                    "{:?} has points with more than {} joints once it is rounded; the weakest were dropped (up to {:.0} % of the weight{})",
                    prim.path().name().unwrap_or_default(),
                    if more { 8 } else { 4 },
                    lost * 100.0,
                    if more { "" } else { "; --more-joints keeps eight" }
                ));
            }
        }
        let mut hidden = vec![false; part_of.len()];
        let holes = surface
            .holes
            .iter()
            .filter_map(|h| usize::try_from(*h).ok());
        for face in holes.chain(unseen.iter().map(|face| *face as usize)) {
            if let Some(hidden) = hidden.get_mut(face) {
                *hidden = true;
            }
        }
        let old = std::mem::take(part_of);
        surface.holes.clear();
        for origin in &cage.origin {
            part_of.push(old.get(*origin as usize).copied().unwrap_or(0));
        }
        let size = if scheme == Scheme::Loop { 3 } else { 4 };
        surface.counts = vec![size; cage.origin.len()];

        let (parts, of) = cage.folds();
        surface.corners = parts.into_iter().map(|part| part as i32).collect();
        gather(surface, points, &of);
        let normals = shade(surface, points, Some(&of));
        // Faces nobody sees still shape the ones beside them.
        for (face, origin) in cage.origin.iter().enumerate() {
            if hidden.get(*origin as usize) == Some(&true) {
                surface.holes.insert(face as i32);
            }
        }
        Ok(normals)
    }
}

/// Leaves out the corners of faces that are no faces, as [`Polygons`] does.
fn keep_corners(surface: &mut Surface) {
    if surface.counts.iter().all(|count| *count >= 3) {
        return;
    }
    let mut kept = Vec::new();
    let mut start = 0usize;
    for count in &surface.counts {
        let end = start + usize::try_from(*count).unwrap_or(0);
        if *count >= 3 {
            kept.extend(start as i32..end as i32);
        }
        start = end;
    }
    fn pick<T>(layer: &mut Layer<T>, kept: &[i32]) {
        if layer.on == On::Corner {
            let own = |at: &i32| match &layer.indices {
                Some(indices) => indices.get(*at as usize).copied().unwrap_or(-1),
                None => *at,
            };
            layer.indices = Some(kept.iter().map(own).collect());
        }
    }
    for (_, layer) in &mut surface.coordinates {
        pick(layer, &kept);
    }
    if let Some(layer) = &mut surface.colors {
        pick(layer, &kept);
    }
    if let Some(layer) = &mut surface.opacity {
        pick(layer, &kept);
    }
}

/// Makes new points out of the old ones `of` names.
pub(super) fn gather(surface: &mut Surface, points: &mut Points, of: &[u32]) {
    fn pick<T: Copy>(list: &mut Vec<T>, of: &[u32]) {
        if !list.is_empty() {
            *list = of.iter().map(|point| list[*point as usize]).collect();
        }
    }
    fn follow<T>(layer: &mut Layer<T>, of: &[u32]) {
        if matches!(layer.on, On::Point | On::Varying) {
            let own = |point: &u32| match &layer.indices {
                Some(indices) => indices.get(*point as usize).copied().unwrap_or(-1),
                None => *point as i32,
            };
            layer.indices = Some(of.iter().map(own).collect());
        }
    }
    pick(&mut points.positions, of);
    pick(&mut points.joints, of);
    pick(&mut points.weights, of);
    pick(&mut points.more_joints, of);
    pick(&mut points.more_weights, of);
    for morph in &mut points.morphs {
        pick(&mut morph.positions, of);
        pick(&mut morph.normals, of);
    }
    for (_, layer) in &mut surface.coordinates {
        follow(layer, of);
    }
    if let Some(layer) = &mut surface.colors {
        follow(layer, of);
    }
    if let Some(layer) = &mut surface.opacity {
        follow(layer, of);
    }
}

/// Normals at the points, and how the shapes change them where the file does
/// not say. Points that `of` made out of one are joined again when all their
/// normals are the same.
pub(super) fn shade(
    surface: &mut Surface,
    points: &mut Points,
    of: Option<&[u32]>,
) -> Vec<[f32; 3]> {
    let normals = bend(surface, &points.positions);
    let mut moved = Vec::new();
    for morph in &mut points.morphs {
        if !morph.normals.is_empty() {
            continue;
        }
        let pairs = points.positions.iter().zip(&morph.positions);
        moved.clear();
        moved.extend(pairs.map(|(a, b)| [a[0] + b[0], a[1] + b[1], a[2] + b[2]]));
        let own = bend(surface, &moved);
        let changes = own.iter().zip(&normals);
        morph.normals = changes
            .map(|(a, b)| [a[0] - b[0], a[1] - b[1], a[2] - b[2]])
            .collect();
    }
    let Some(of) = of else {
        return normals;
    };
    /// How many parts of a point are compared; more are hardly alike.
    const LOOK: usize = 8;
    let near = |a: &[f32; 3], b: &[f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-4);
    let mut same: Vec<i32> = (0..of.len() as i32).collect();
    for part in 1..of.len() {
        for other in (part.saturating_sub(LOOK)..part).rev() {
            if of[other] != of[part] {
                break;
            }
            let shapes = &points.morphs;
            if near(&normals[part], &normals[other])
                && shapes
                    .iter()
                    .all(|m| near(&m.normals[part], &m.normals[other]))
            {
                same[part] = same[other];
                break;
            }
        }
    }
    for corner in &mut surface.corners {
        *corner = same[*corner as usize];
    }
    normals
}

/// The joints that pull each point, on their way through the levels.
struct Pulls {
    list: Vec<[(u16, f32); 8]>,
    /// The largest share of the weights of a point that had no room so far.
    lost: f32,
}

impl Pulls {
    fn take(points: &mut Points) -> Option<Self> {
        if points.joints.is_empty() {
            return None;
        }
        let half = |joints: &[[u16; 4]], weights: &[[f32; 4]], point: usize, slot: usize| {
            let joint = joints.get(point).map_or(0, |all| all[slot]);
            (joint, weights.get(point).map_or(0.0, |all| all[slot]))
        };
        let all = |point: usize| {
            std::array::from_fn(|slot| match slot {
                0..4 => half(&points.joints, &points.weights, point, slot),
                _ => half(&points.more_joints, &points.more_weights, point, slot - 4),
            })
        };
        let list = (0..points.joints.len()).map(all).collect();
        Some(Self { list, lost: 0.0 })
    }

    fn split(&mut self, blend: &Blend) {
        let add = |sum: &mut Vec<(u16, f32)>, pulls: &[(u16, f32); 8], share: f32| {
            for (joint, weight) in pulls.iter().filter(|(_, weight)| *weight != 0.0) {
                match sum.iter_mut().find(|(own, _)| own == joint) {
                    Some((_, own)) => *own += weight * share,
                    None => sum.push((*joint, weight * share)),
                }
            }
        };
        let lost = Cell::new(self.lost);
        let end = |mut sum: Vec<(u16, f32)>| {
            sum.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            lost.set(lost.get().max(share_after(&sum, 8)));
            std::array::from_fn(|slot| {
                let pull = sum.get(slot).copied();
                pull.filter(|(_, weight)| *weight > 0.0).unwrap_or((0, 0.0))
            })
        };
        self.list = blend.mix(&self.list, &Vec::new(), add, end);
        self.lost = lost.get();
    }

    /// Returns the largest share of the weights of a point that was dropped.
    fn give(self, points: &mut Points, more: bool) -> f32 {
        let mut lost = self.lost;
        points.joints.clear();
        points.weights.clear();
        points.more_joints.clear();
        points.more_weights.clear();
        for pulls in self.list {
            let most = if more { 8 } else { 4 };
            lost = lost.max(share_after(&pulls, most));
            let mut list: Vec<(usize, f64)> = pulls
                .iter()
                .take(most)
                .filter(|(_, weight)| *weight > 0.0)
                .map(|(joint, weight)| (usize::from(*joint), f64::from(*weight)))
                .collect();
            if list.is_empty() {
                list.push((0, 1.0));
            }
            points.attach(&list);
        }
        points.drop_empty_joints();
        lost
    }
}

/// The share of the weights that lies behind the first `most`.
fn share_after(pulls: &[(u16, f32)], most: usize) -> f32 {
    let sum = |pulls: &[(u16, f32)]| pulls.iter().map(|(_, weight)| weight.max(0.0)).sum::<f32>();
    let after = pulls.get(most..).map_or(0.0, sum);
    match after > 0.0 {
        true => after / sum(pulls),
        false => 0.0,
    }
}
