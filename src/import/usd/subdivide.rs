//! Subdivision surfaces: rounds polygons by the rules of Catmull and Clark or
//! of Loop, with sharp and half sharp edges and corners as `OpenSubdiv` has
//! them. Knows nothing of files; values of any kind follow as [`Blend`]s.

use std::collections::HashMap;

/// From here on an edge or a corner stays sharp at every level.
const SHARP: f32 = 10.0;
/// How much the middle of a triangle counts for its edges by the smoother
/// rule; other faces keep a quarter.
const TRIANGLE: f32 = 0.47;

/// The rules by which polygons are split.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Scheme {
    CatmullClark,
    /// For triangles only.
    Loop,
    /// Splits as Catmull and Clark do, but moves nothing.
    Bilinear,
}

/// Where values that differ between faces, such as texture coordinates, stay
/// as they are instead of being smoothed.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Linear {
    /// Smooth everywhere, also along seams.
    None,
    /// The corners of a patch stay, its borders are smooth lines.
    Corners,
    /// So do places where three patches or more meet, or a sharp edge ends.
    CornersMore,
    /// So do the ends of seams, and both sides where one is a corner.
    CornersMost,
    /// All borders stay.
    Borders,
    /// Nothing is smoothed.
    All,
}

/// New values as sums of old ones.
#[derive(Default)]
pub(super) struct Blend {
    /// Where the terms of each value end.
    ends: Vec<u32>,
    /// Old values with their weights; from `old` on, new values made before.
    terms: Vec<(u32, f32)>,
    old: u32,
}

impl Blend {
    pub fn new(old: usize) -> Self {
        Self {
            old: old as u32,
            ..Self::default()
        }
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn push(&mut self, terms: impl IntoIterator<Item = (u32, f32)>) {
        self.terms.extend(terms);
        self.ends.push(self.terms.len() as u32);
    }

    /// Makes the new values: `add` puts a share of an old one into a sum that
    /// begins as `start`, and `end` turns the sum into a value.
    pub fn mix<T, S: Clone>(
        &self,
        values: &[T],
        start: &S,
        add: impl Fn(&mut S, &T, f32),
        end: impl Fn(S) -> T,
    ) -> Vec<T> {
        let mut out: Vec<T> = Vec::with_capacity(self.ends.len());
        let mut from = 0;
        for to in &self.ends {
            let mut sum = start.clone();
            for (source, weight) in &self.terms[from..*to as usize] {
                let value = match source.checked_sub(self.old) {
                    Some(made) => out.get(made as usize),
                    None => values.get(*source as usize),
                };
                if let Some(value) = value {
                    add(&mut sum, value, *weight);
                }
            }
            from = *to as usize;
            out.push(end(sum));
        }
        out
    }

    /// [`Blend::mix`] for vectors.
    pub fn apply<const N: usize>(&self, values: &[[f32; N]]) -> Vec<[f32; N]> {
        let add = |sum: &mut [f64; N], value: &[f32; N], weight: f32| {
            for (sum, value) in sum.iter_mut().zip(value) {
                *sum += f64::from(*value) * f64::from(weight);
            }
        };
        self.mix(values, &[0.0f64; N], add, |sum| sum.map(|v| v as f32))
    }
}

/// Values at the corners of the polygons: the number of the one at each.
pub(super) struct Slots {
    pub at: Vec<u32>,
    pub count: usize,
}

/// Polygons and what is sharp about them.
pub(super) struct Polygons {
    /// The first corner of each face, and the number of all corners.
    pub starts: Vec<u32>,
    /// The point at each corner.
    pub corners: Vec<u32>,
    pub points: usize,
    /// How sharp edges are, by their two points, the smaller first.
    creases: HashMap<[u32; 2], f32>,
    /// How sharp points are.
    spikes: HashMap<u32, f32>,
    /// The face of the first polygons each one lies in.
    pub origin: Vec<u32>,
    /// Whether corners of a single face stay where they are.
    fixed_corners: bool,
    /// Whether edges of triangles follow the smoother rule of Catmull-Clark.
    pub smooth_triangles: bool,
}

/// What lies beside what.
pub(super) struct Web {
    /// The face of each corner.
    faces: Vec<u32>,
    /// The edge from each corner to the next.
    edges: Vec<u32>,
    /// The corners from which each edge starts, one for each face at it.
    sides: Vec<u32>,
    first: Vec<u32>,
    /// How sharp edges are said to be, and what borders make of it.
    told: Vec<f32>,
    sharp: Vec<f32>,
    /// Edges of three faces or more, or of faces that face different ways.
    odd: Vec<bool>,
    /// The corners at each point.
    around: Vec<u32>,
    heads: Vec<u32>,
    fixed: Vec<f32>,
    /// Whether the faces at a point do not form one fan.
    loose: Vec<bool>,
}

/// How sharp something is one level further down.
fn next_level(sharp: f32) -> f32 {
    match sharp {
        s if s >= SHARP => s,
        s => (s - 1.0).max(0.0),
    }
}

/// How much of the sharp rule is left at a place that turns smooth between
/// two levels: the mean of the sharpness that ends there.
fn fading(sharp: impl Iterator<Item = f32>) -> f32 {
    let ends = sharp.filter(|s| *s > 0.0 && next_level(*s) == 0.0);
    let (sum, count) = ends.fold((0.0, 0), |(sum, count), s| (sum + s, count + 1));
    match count {
        0 => 0.0,
        _ => (sum / count as f32).min(1.0),
    }
}

/// An edge as seen from one of its points.
#[derive(Clone, Copy)]
struct Spoke {
    edge: usize,
    /// The value at the other end.
    far: u32,
}

/// The values one patch has at a point.
#[derive(Default)]
struct Patch {
    slot: u32,
    faces: usize,
    /// The values beside it along its borders.
    ends: Vec<u32>,
    /// How sharp the edges inside are.
    inner: Vec<f32>,
    /// Whether a seam ends inside.
    torn: bool,
}

impl Polygons {
    /// Faces of fewer than three corners are left out. `None` when a face
    /// names a point that does not exist.
    pub fn new(counts: &[i32], corners: &[i32], points: usize) -> Option<Self> {
        let mut new = Self {
            starts: vec![0],
            corners: Vec::with_capacity(corners.len()),
            points,
            creases: HashMap::new(),
            spikes: HashMap::new(),
            origin: Vec::with_capacity(counts.len()),
            fixed_corners: true,
            smooth_triangles: false,
        };
        let mut start = 0usize;
        for (face, count) in counts.iter().enumerate() {
            let count = usize::try_from(*count).unwrap_or(0);
            let end = start.checked_add(count)?;
            let own = corners.get(start..end)?;
            start = end;
            if count < 3 {
                continue;
            }
            for corner in own {
                let corner = u32::try_from(*corner).ok()?;
                if corner as usize >= points {
                    return None;
                }
                new.corners.push(corner);
            }
            new.starts.push(new.corners.len() as u32);
            new.origin.push(face as u32);
        }
        Some(new)
    }

    pub fn crease(&mut self, a: u32, b: u32, sharp: f32) {
        if sharp > 0.0 && a != b {
            self.creases.insert([a.min(b), a.max(b)], sharp);
        }
    }

    pub fn spike(&mut self, point: u32, sharp: f32) {
        if sharp > 0.0 {
            self.spikes.insert(point, sharp);
        }
    }

    /// Lets corners of a single face become round.
    pub fn round_corners(&mut self) {
        self.fixed_corners = false;
    }

    /// Makes every edge a fold; for polygons that stay flat.
    pub fn crease_all(&mut self) {
        for face in self.starts.windows(2) {
            let ring = face[0] as usize..face[1] as usize;
            let ring = &self.corners[ring];
            for (a, b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                if a != b {
                    self.creases.insert([*a.min(b), *a.max(b)], SHARP);
                }
            }
        }
    }

    /// The faces of the first polygons at a border.
    pub fn border(&self, web: &Web) -> Vec<u32> {
        let mut open = vec![false; self.points];
        for edge in 0..web.odd.len() {
            // Between two edges that stay sharp a corner is a shape of its own.
            if let ([side], true) = (web.sides(edge), web.told[edge] < SHARP) {
                open[self.corners[*side as usize] as usize] = true;
                open[self.corners[self.next(web, *side) as usize] as usize] = true;
            }
        }
        let faces = self.starts.windows(2).zip(&self.origin);
        let at_border = |face: &[u32]| {
            let ring = face[0] as usize..face[1] as usize;
            self.corners[ring].iter().any(|point| open[*point as usize])
        };
        faces
            .filter(|(face, _)| at_border(face))
            .map(|(_, origin)| *origin)
            .collect()
    }

    /// How many triangles they are after `levels` of splitting.
    pub fn triangles(&self, scheme: Scheme, levels: u8) -> usize {
        let faces = self.origin.len();
        match (scheme, levels) {
            (_, 0) => self.corners.len().saturating_sub(faces * 2),
            (Scheme::Loop, _) => faces.saturating_mul(1 << (2 * levels)),
            _ => self
                .corners
                .len()
                .saturating_mul(2 << (2 * (levels.saturating_sub(1)))),
        }
    }

    fn next(&self, web: &Web, corner: u32) -> u32 {
        let face = web.faces[corner as usize] as usize;
        match corner + 1 == self.starts[face + 1] {
            true => self.starts[face],
            false => corner + 1,
        }
    }

    fn last(&self, web: &Web, corner: u32) -> u32 {
        let face = web.faces[corner as usize] as usize;
        match corner == self.starts[face] {
            true => self.starts[face + 1] - 1,
            false => corner - 1,
        }
    }

    pub fn web(&self) -> Web {
        let count = self.corners.len();
        let mut web = Web {
            faces: Vec::with_capacity(count),
            edges: vec![0; count],
            sides: Vec::with_capacity(count),
            first: Vec::new(),
            told: Vec::new(),
            sharp: Vec::new(),
            odd: Vec::new(),
            around: vec![0; count],
            heads: vec![0; self.points + 1],
            fixed: vec![0.0; self.points],
            loose: vec![false; self.points],
        };
        for (face, range) in self.starts.windows(2).enumerate() {
            let size = (range[1] - range[0]) as usize;
            web.faces.extend(std::iter::repeat_n(face as u32, size));
        }

        let mut all: Vec<([u32; 2], u32)> = Vec::with_capacity(count);
        for corner in 0..count as u32 {
            let a = self.corners[corner as usize];
            let b = self.corners[self.next(&web, corner) as usize];
            all.push(([a.min(b), a.max(b)], corner));
        }
        all.sort_unstable();
        for same in all.chunk_by(|a, b| a.0 == b.0) {
            let (ends, _) = same[0];
            let edge = web.odd.len() as u32;
            web.first.push(web.sides.len() as u32);
            for (_, corner) in same {
                web.edges[*corner as usize] = edge;
                web.sides.push(*corner);
            }
            let from = |side: usize| self.corners[same[side].1 as usize];
            let odd = match same.len() {
                1 => ends[0] == ends[1],
                2 => ends[0] == ends[1] || from(0) == from(1),
                _ => true,
            };
            let told = self.creases.get(&ends).copied().unwrap_or(0.0);
            web.told.push(told);
            web.odd.push(odd);
            web.sharp.push(match odd || same.len() == 1 {
                true => f32::INFINITY,
                false => told,
            });
        }
        web.first.push(web.sides.len() as u32);

        for point in &self.corners {
            web.heads[*point as usize + 1] += 1;
        }
        for point in 0..self.points {
            web.heads[point + 1] += web.heads[point];
        }
        let mut free = web.heads.clone();
        for (corner, point) in self.corners.iter().enumerate() {
            let slot = &mut free[*point as usize];
            web.around[*slot as usize] = corner as u32;
            *slot += 1;
        }

        for (point, sharp) in &self.spikes {
            if let Some(fixed) = web.fixed.get_mut(*point as usize) {
                *fixed = *sharp;
            }
        }
        for point in 0..self.points {
            let fan = web.fan(point);
            let mut odd = 0;
            for corner in fan {
                for side in [*corner, self.last(&web, *corner)] {
                    let edge = web.edges[side as usize] as usize;
                    odd += usize::from(web.odd[edge] && web.sides(edge)[0] == side);
                }
            }
            let loose = odd > 0 || self.walk(&web, fan) < fan.len();
            // A line where sheets meet is a crease; other knots stay.
            let stays = (loose && odd != 2) || (self.fixed_corners && fan.len() == 1);
            web.loose[point] = loose;
            if stays {
                web.fixed[point] = f32::INFINITY;
            }
        }
        web
    }

    /// How many corners at a point can be reached from one of them, going
    /// from face to face.
    fn walk(&self, web: &Web, fan: &[u32]) -> usize {
        let open = |corner: &&u32| web.sides(web.edges[**corner as usize] as usize).len() == 1;
        let Some(start) = fan.iter().find(open).or(fan.first()) else {
            return 0;
        };
        let mut at = *start;
        for step in 1..=fan.len() {
            let side = self.last(web, at);
            let [a, b] = web.sides(web.edges[side as usize] as usize) else {
                return step;
            };
            at = if *a == side { *b } else { *a };
            if at == *start {
                return step;
            }
        }
        fan.len()
    }

    /// The value at the other end of each edge at a point. Along a seam the
    /// one of its first face counts.
    fn spokes(&self, web: &Web, fan: &[u32], slots: &[u32], out: &mut Vec<Spoke>) {
        out.clear();
        for corner in fan {
            let last = self.last(web, *corner);
            for (side, far) in [(*corner, self.next(web, *corner)), (last, last)] {
                let edge = web.edges[side as usize] as usize;
                if web.sides(edge)[0] == side {
                    let far = slots[far as usize];
                    out.push(Spoke { edge, far });
                }
            }
        }
    }

    /// Splits values once, or without any the points. Returns where the new
    /// ones are, and what they are made of.
    pub fn split(
        &self,
        web: &Web,
        scheme: Scheme,
        values: Option<(&Slots, Linear)>,
    ) -> (Slots, Blend) {
        let own = values.is_none();
        let (slots, count, linear) = match values {
            Some((values, linear)) => (&values.at, values.count, linear),
            None => (&self.corners, self.points, Linear::None),
        };
        let flat = scheme == Scheme::Bilinear || linear == Linear::All;
        let mut blend = Blend::new(count);
        let old = count as u32;
        // First the middles of the faces.
        let middles = scheme != Scheme::Loop;
        if middles {
            for face in self.starts.windows(2) {
                let ring = &slots[face[0] as usize..face[1] as usize];
                let share = 1.0 / ring.len() as f32;
                blend.push(ring.iter().map(|slot| (*slot, share)));
            }
        }

        // Then those of the edges, one for each side of a seam.
        let mut halves = vec![0u32; self.corners.len()];
        let mut torn = vec![false; web.odd.len()];
        for edge in 0..web.odd.len() {
            let sides = web.sides(edge);
            // The values at the two ends, always in the same order.
            let ends = |side: u32| {
                let next = self.next(web, side);
                let (a, b) = (slots[side as usize], slots[next as usize]);
                match self.corners[side as usize] <= self.corners[next as usize] {
                    true => [a, b],
                    false => [b, a],
                }
            };
            let both = ends(sides[0]);
            if sides[1..].iter().any(|side| ends(*side) != both) {
                torn[edge] = true;
                for side in sides {
                    halves[*side as usize] = blend.len() as u32;
                    blend.push(ends(*side).map(|slot| (slot, 0.5)));
                }
                continue;
            }
            for side in sides {
                halves[*side as usize] = blend.len() as u32;
            }
            let sharp = if flat { 1.0 } else { web.sharp[edge].min(1.0) };
            if sharp >= 1.0 {
                blend.push(both.map(|slot| (slot, 0.5)));
                continue;
            }
            let soft = 1.0 - sharp;
            let (near, far) = match scheme {
                Scheme::Loop => (0.375, 0.125),
                _ if self.smooth_triangles => {
                    let weight = |side: &u32| {
                        let face = web.faces[*side as usize] as usize;
                        match self.starts[face + 1] - self.starts[face] {
                            3 => TRIANGLE,
                            _ => 0.25,
                        }
                    };
                    let far = sides.iter().map(weight).sum::<f32>() / sides.len() as f32;
                    (0.5 - far, far)
                }
                _ => (0.25, 0.25),
            };
            let ends = both.map(|slot| (slot, 0.5 * sharp + near * soft));
            let beside = sides.iter().map(|side| match scheme {
                Scheme::Loop => slots[self.last(web, *side) as usize],
                _ => old + web.faces[*side as usize],
            });
            blend.push(
                ends.into_iter()
                    .chain(beside.map(|slot| (slot, far * soft))),
            );
        }

        // Last the old points, which move towards what surrounds them.
        let mut kept = vec![0u32; self.corners.len()];
        let (mut spokes, mut order) = (Vec::new(), Vec::new());
        for point in 0..self.points {
            let fan = web.fan(point);
            let Some(first) = fan.first() else {
                // Nothing may lose its number, not even points without faces.
                if own {
                    blend.push([(point as u32, 1.0)]);
                }
                continue;
            };
            let slot = slots[*first as usize];
            let one = fan.iter().all(|corner| slots[*corner as usize] == slot);
            self.spokes(web, fan, slots, &mut spokes);
            let border = spokes.iter().any(|s| web.sides(s.edge).len() == 1);
            let plain = one
                && !spokes.iter().any(|spoke| torn[spoke.edge])
                && !(border && linear == Linear::Borders)
                && !(fan.len() == 1 && linear != Linear::None && !own);
            if plain || flat {
                order.clear();
                order.extend(fan.iter().map(|corner| (slots[*corner as usize], *corner)));
                order.sort_unstable();
                for same in order.chunk_by(|a, b| a.0 == b.0) {
                    for (_, corner) in same {
                        kept[*corner as usize] = blend.len() as u32;
                    }
                    match flat {
                        true => blend.push([(same[0].0, 1.0)]),
                        false => settle(web, scheme, point, slot, &spokes, &mut blend),
                    }
                }
                continue;
            }
            let patches = self.patches(web, fan, slots, &torn, &mut order);
            let first = blend.len() as u32;
            for (_, corner) in &order {
                let slot = slots[*corner as usize];
                let patch = patches.partition_point(|patch| patch.slot < slot);
                kept[*corner as usize] = first + patch as u32;
            }
            settle_patches(web, point, border, linear, &patches, &mut blend);
        }

        let faces = self.starts.windows(2).enumerate();
        let mut at = Vec::with_capacity(self.corners.len() * 4);
        for (face, range) in faces {
            for corner in range[0]..range[1] {
                let last = halves[self.last(web, corner) as usize];
                let corner = corner as usize;
                at.extend([kept[corner], halves[corner]]);
                if middles {
                    at.push(face as u32);
                }
                at.push(last);
            }
            if !middles {
                at.extend(&halves[range[0] as usize..range[1] as usize]);
            }
        }
        let count = blend.len();
        (Slots { at, count }, blend)
    }

    /// The values at a point with the faces that share each, sorted by value.
    fn patches(
        &self,
        web: &Web,
        fan: &[u32],
        slots: &[u32],
        torn: &[bool],
        order: &mut Vec<(u32, u32)>,
    ) -> Vec<Patch> {
        order.clear();
        order.extend(fan.iter().map(|corner| (slots[*corner as usize], *corner)));
        order.sort_unstable();
        let mut patches = Vec::new();
        for same in order.chunk_by(|a, b| a.0 == b.0) {
            let mut patch = Patch {
                slot: same[0].0,
                faces: same.len(),
                ..Patch::default()
            };
            for (_, corner) in same {
                let next = self.next(web, *corner);
                let last = self.last(web, *corner);
                for (side, far) in [(*corner, next), (last, last)] {
                    let edge = web.edges[side as usize] as usize;
                    let [a, b] = web.sides(edge) else {
                        patch.ends.push(slots[far as usize]);
                        continue;
                    };
                    let other = if *a == side { *b } else { *a };
                    // The other side runs the other way.
                    let beside = match side == *corner {
                        true => self.next(web, other),
                        false => other,
                    };
                    if slots[beside as usize] != patch.slot {
                        patch.ends.push(slots[far as usize]);
                    } else if torn[edge] {
                        patch.ends.push(slots[far as usize]);
                        patch.torn = true;
                    } else if *a == side {
                        patch.inner.push(web.sharp[edge]);
                    }
                }
            }
            patches.push(patch);
        }
        patches
    }

    /// The polygons after one split; `points` are what [`Polygons::split`]
    /// made of the points.
    pub fn child(&self, web: &Web, scheme: Scheme, points: &Slots) -> Self {
        let edges = web.odd.len();
        let middles = if scheme == Scheme::Loop {
            0
        } else {
            self.origin.len()
        };
        let moved = |point: u32| point + (middles + edges) as u32;
        let (size, each) = match scheme {
            Scheme::Loop => (3, 1),
            _ => (4, 0),
        };
        let mut origin = Vec::with_capacity(points.at.len() / size);
        for (face, first) in self.starts.windows(2).zip(&self.origin) {
            let count = (face[1] - face[0]) as usize + each;
            origin.extend(std::iter::repeat_n(*first, count));
        }
        let mut creases = HashMap::new();
        if !self.creases.is_empty() {
            for edge in 0..edges {
                let sharp = next_level(web.told[edge]);
                if sharp > 0.0 {
                    let side = web.sides(edge)[0];
                    let half = (middles + edge) as u32;
                    for end in [side, self.next(web, side)] {
                        let end = moved(self.corners[end as usize]);
                        creases.insert([half, end], sharp);
                    }
                }
            }
        }
        let spikes = self.spikes.iter();
        let spikes = spikes.map(|(point, sharp)| (moved(*point), next_level(*sharp)));
        Self {
            starts: (0..=origin.len()).map(|i| (i * size) as u32).collect(),
            corners: points.at.clone(),
            points: points.count,
            creases,
            spikes: spikes.filter(|(_, sharp)| *sharp > 0.0).collect(),
            origin,
            fixed_corners: self.fixed_corners,
            smooth_triangles: self.smooth_triangles,
        }
    }

    /// Splits points where the surface has a fold. Returns the part at each
    /// corner, and the point each part belongs to.
    pub fn folds(&self) -> (Vec<u32>, Vec<u32>) {
        let web = self.web();
        let mut root: Vec<u32> = (0..self.corners.len() as u32).collect();
        fn find(root: &mut [u32], mut at: u32) -> u32 {
            while root[at as usize] != at {
                root[at as usize] = root[root[at as usize] as usize];
                at = root[at as usize];
            }
            at
        }
        for edge in 0..web.odd.len() {
            let ([a, b], false) = (web.sides(edge), web.sharp[edge] >= 1.0) else {
                continue;
            };
            for (one, other) in [(*a, self.next(&web, *b)), (self.next(&web, *a), *b)] {
                let (one, other) = (find(&mut root, one), find(&mut root, other));
                root[one.max(other) as usize] = one.min(other);
            }
        }
        let mut part = vec![u32::MAX; self.corners.len()];
        let mut of = Vec::with_capacity(self.points);
        for point in 0..self.points {
            for corner in web.fan(point) {
                let first = find(&mut root, *corner) as usize;
                if part[first] == u32::MAX {
                    part[first] = of.len() as u32;
                    of.push(point as u32);
                }
                part[*corner as usize] = part[first];
            }
        }
        (part, of)
    }
}

impl Web {
    fn sides(&self, edge: usize) -> &[u32] {
        &self.sides[self.first[edge] as usize..self.first[edge + 1] as usize]
    }

    fn fan(&self, point: usize) -> &[u32] {
        &self.around[self.heads[point] as usize..self.heads[point + 1] as usize]
    }
}

/// Where a point goes whose values are the same for all faces.
fn settle(web: &Web, scheme: Scheme, point: usize, slot: u32, spokes: &[Spoke], blend: &mut Blend) {
    #[derive(PartialEq)]
    enum Rule {
        Smooth,
        Crease,
        Corner,
    }
    let rule = |level: &dyn Fn(f32) -> f32| {
        let sharp = spokes.iter().filter(|s| level(web.sharp[s.edge]) > 0.0);
        match (level(web.fixed[point]) > 0.0, sharp.count()) {
            (true, _) | (_, 3..) => Rule::Corner,
            (_, 2) => Rule::Crease,
            _ => Rule::Smooth,
        }
    };
    let mut mask = |rule: &Rule, share: f32, level: &dyn Fn(f32) -> f32| match rule {
        Rule::Corner => blend.terms.push((slot, share)),
        Rule::Crease => {
            let sharp = spokes.iter().filter(|s| level(web.sharp[s.edge]) > 0.0);
            blend.terms.push((slot, 0.75 * share));
            let ends = sharp.map(|spoke| (spoke.far, 0.125 * share));
            blend.terms.extend(ends);
        }
        Rule::Smooth => {
            let count = spokes.len() as f32;
            if scheme == Scheme::Loop {
                let turn = (std::f32::consts::TAU / count).cos();
                let each = (0.625 - (0.375 + 0.25 * turn).powi(2)) / count;
                blend.terms.push((slot, (1.0 - each * count) * share));
                let ends = spokes.iter().map(|spoke| (spoke.far, each * share));
                blend.terms.extend(ends);
                return;
            }
            let each = share / (count * count);
            blend.terms.push((slot, (count - 2.0) / count * share));
            blend
                .terms
                .extend(spokes.iter().map(|spoke| (spoke.far, each)));
            let old = blend.old;
            let faces = web.fan(point).iter();
            let faces = faces.map(|corner| (old + web.faces[*corner as usize], each));
            blend.terms.extend(faces);
        }
    };
    let now = rule(&|sharp| sharp);
    let then = rule(&next_level);
    if now == Rule::Smooth || now == then {
        mask(&now, 1.0, &|sharp| sharp);
    } else {
        let ending = spokes.iter().map(|spoke| web.sharp[spoke.edge]);
        let share = fading(ending.chain([web.fixed[point]]));
        mask(&now, share, &|sharp| sharp);
        mask(&then, 1.0 - share, &next_level);
    }
    blend.ends.push(blend.terms.len() as u32);
}

/// Where the values of a point go when seams or borders meet there.
fn settle_patches(
    web: &Web,
    point: usize,
    border: bool,
    linear: Linear,
    patches: &[Patch],
    blend: &mut Blend,
) {
    let fixed = web.fixed[point];
    let depends = matches!(linear, Linear::CornersMore | Linear::CornersMost);
    let two = patches.len() == 2;
    let whole = |patch: &Patch| patch.ends.len() == 2;
    let endless = |patch: &Patch| patch.inner.iter().any(|sharp| *sharp >= SHARP);
    let half = |patch: &Patch| patch.inner.iter().any(|sharp| *sharp > 0.0);
    let all = linear == Linear::Borders
        || fixed >= SHARP
        || web.loose[point]
        || (depends && patches.len() > 2)
        || (linear == Linear::CornersMost && patches.len() == 1 && !border)
        || (depends && two && patches.iter().any(|p| endless(p) || p.torn || !whole(p)))
        || (linear == Linear::CornersMost && two && patches.iter().any(|p| p.faces == 1));
    for (at, patch) in patches.iter().enumerate() {
        let corner =
            all || endless(patch) || !whole(patch) || (patch.faces == 1 && linear != Linear::None);
        // One side of a seam may be held by a sharp edge on the other.
        let other = patches.get(1 - at.min(1));
        let holds = match other.filter(|_| depends && two && !half(patch)) {
            Some(other) => &other.inner,
            None => &patch.inner,
        };
        let sharp = holds.iter().copied().chain([fixed]);
        let still = sharp.clone().any(|sharp| next_level(sharp) > 0.0);
        let hold = if corner || still { 1.0 } else { fading(sharp) };
        let ends = patch.ends.iter().filter(|_| hold < 1.0);
        blend.push(
            [(patch.slot, 0.75 + 0.25 * hold)]
                .into_iter()
                .chain(ends.map(|end| (*end, 0.125 * (1.0 - hold)))),
        );
    }
}
