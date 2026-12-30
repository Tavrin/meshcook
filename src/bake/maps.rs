//! Fills the pictures: for each pixel the points of the original that lie
//! over it.

use std::sync::Mutex;

use glam::{Mat3, Vec2, Vec3, Vec4};

use super::source::Source;
use super::tree::{Hit, Only, Shade, Tree};
use crate::surface::{parallel_chunks, threads};
use crate::texture::to_srgb;

/// Samples in each pixel, as a square.
const SIDE: usize = 2;
const SAMPLES: usize = SIDE * SIDE;

/// Occlusion rays of each sample.
const RAYS: usize = 8;

/// Rows a thread takes at a time.
const BAND: usize = 16;

/// Pixels on each side whose occlusion is averaged, against the noise of few
/// rays.
const SMOOTH: usize = 2;

/// A primitive of the light model, posed like the original.
pub(super) struct Light {
    /// Around the same center as the original.
    pub positions: Vec<Vec3>,
    /// The way to the original at each vertex.
    pub outwards: Vec<Vec3>,
    /// In the space of the mesh, as written.
    pub normals: Vec<Vec3>,
    pub tangents: Vec<Vec4>,
    pub coordinates: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// Turn normals of the world into the space of the mesh: one for all
    /// vertices, or one for each.
    pub to_mesh: Vec<Mat3>,
    /// Metres in a unit of the mesh.
    pub scale: f32,
    /// Its place in the list of pieces.
    pub piece: usize,
    /// The kind of its surface.
    pub kind: usize,
    /// The part of the original it is made from, if it is known.
    pub group: Option<u32>,
}

/// How to bake.
#[derive(Debug, Clone, Copy)]
pub(super) struct Settings {
    /// Pixels on a side.
    pub size: usize,
    /// The longest way to the original.
    pub reach: f32,
    /// The longest way to something that takes light; `None` for no
    /// occlusion.
    pub shadow: Option<f32>,
}

/// The original and the light model.
#[derive(Clone, Copy)]
struct Both<'a> {
    source: &'a Source,
    lights: &'a [Light],
    layers: &'a Tree,
    extras: &'a Scales,
}

/// Which extensions the light model shows, and how their values fit into
/// pictures.
#[derive(Debug, Default)]
struct Scales {
    /// The kinds that have a coat, a sheen, glass and other highlights.
    has: [bool; 4],
    /// Thickness of glass and strength of colours that are white, by kind.
    thickest: Vec<f32>,
    tint: Vec<f32>,
}

/// The pictures, row by row, and how the original was found.
#[derive(Debug, Default)]
pub(super) struct Maps {
    /// sRGB colour and alpha.
    pub color: Vec<[u8; 4]>,
    pub normal: Vec<[u8; 3]>,
    /// Occlusion, roughness and metalness.
    pub surface: Vec<[u8; 3]>,
    /// sRGB, as a share of the brightest.
    pub emissive: Vec<[u8; 3]>,
    /// Strength of a clear coat and its roughness. This and the next three
    /// are empty when the light model has nothing of the kind.
    pub coat: Vec<[u8; 2]>,
    /// sRGB colour of a sheen and its roughness.
    pub sheen: Vec<[u8; 4]>,
    /// Light that passes, and thickness as a share of the thickest.
    pub glass: Vec<[u8; 2]>,
    /// sRGB colour of highlights, as a share of the strongest, and strength.
    pub specular: Vec<[u8; 4]>,
    /// The thickness that is white, by kind.
    pub thickest: Vec<f32>,
    /// The kind of the surface.
    pub kind: Vec<u8>,
    /// Whether a triangle covers the pixel.
    pub covered: Vec<bool>,
    pub samples: u64,
    /// Samples whose ray met the original.
    pub hits: u64,
}

/// The samples of a pixel, added up.
#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    /// Bits of the samples taken.
    taken: u32,
    count: f32,
    normal: Vec3,
    color: Vec3,
    /// What the colours count, below the count where alpha weighs them.
    weight: f32,
    alpha: f32,
    metallic: f32,
    roughness: f32,
    emissive: Vec3,
    light: f32,
    kind: usize,
    /// Roughness of a coat and a sheen and thickness of glass count by the
    /// strength of what they belong to.
    coat: [f32; 2],
    sheen: Vec4,
    sheen_weight: f32,
    glass: [f32; 2],
    specular: Vec4,
}

/// Rows of the pictures that one thread fills.
struct Band<'a> {
    row: usize,
    color: &'a mut [[u8; 4]],
    normal: &'a mut [[u8; 3]],
    surface: &'a mut [[u8; 3]],
    emissive: &'a mut [[u8; 3]],
    /// Empty unless the light model needs them.
    coat: &'a mut [[u8; 2]],
    sheen: &'a mut [[u8; 4]],
    glass: &'a mut [[u8; 2]],
    specular: &'a mut [[u8; 4]],
    kind: &'a mut [u8],
    covered: &'a mut [bool],
}

/// A triangle laid out in pixels.
struct Face<'a> {
    light: &'a Light,
    corners: [usize; 3],
    places: [Vec2; 3],
    inverse: f32,
    /// Metres between samples.
    spacing: f32,
}

impl<'a> Face<'a> {
    fn new(light: &'a Light, index: usize, size: usize) -> Option<Self> {
        let corners: [usize; 3] =
            std::array::from_fn(|slot| light.indices[index * 3 + slot] as usize);
        let places = corners.map(|c| Vec2::from_array(light.coordinates[c]) * size as f32);
        let doubled = (places[1] - places[0]).perp_dot(places[2] - places[0]);
        let [a, b, c] = corners.map(|corner| light.positions[corner]);
        let area = (b - a).cross(c - a).length();
        let spacing = (area / doubled.abs()).sqrt() / SIDE as f32;
        (doubled.is_normal() && spacing.is_finite()).then_some(Self {
            light,
            corners,
            places,
            inverse: 1.0 / doubled,
            spacing,
        })
    }

    /// The shares of the corners at a place of the picture.
    fn weights(&self, place: Vec2) -> [f32; 3] {
        let [a, b, c] = self.places;
        let second = (place - a).perp_dot(c - a) * self.inverse;
        let third = (b - a).perp_dot(place - a) * self.inverse;
        [1.0 - second - third, second, third]
    }

    fn to_mesh(&self, weights: [f32; 3]) -> Mat3 {
        match self.light.to_mesh.as_slice() {
            [one] => *one,
            list => {
                let [a, b, c] = self.corners.map(|corner| list[corner]);
                a * weights[0] + b * weights[1] + c * weights[2]
            }
        }
    }

    fn mix(&self, values: &[Vec3], weights: [f32; 3]) -> Vec3 {
        let corners = self.corners.iter().zip(weights);
        corners
            .map(|(corner, weight)| values[*corner] * weight)
            .sum()
    }
}

/// Bakes the original onto light models that share one layout. `layers` is
/// their surface.
pub(super) fn bake(source: &Source, lights: &[Light], layers: &Tree, settings: Settings) -> Maps {
    let extras = Scales::new(source, lights);
    let both = Both {
        source,
        lights,
        layers,
        extras: &extras,
    };
    let size = settings.size;
    let pixels = size * size;
    let mut maps = Maps {
        color: vec![[0; 4]; pixels],
        normal: vec![[128, 128, 255]; pixels],
        surface: vec![[255; 3]; pixels],
        emissive: vec![[0; 3]; pixels],
        coat: vec![[0; 2]; if extras.has[0] { pixels } else { 0 }],
        sheen: vec![[0; 4]; if extras.has[1] { pixels } else { 0 }],
        glass: vec![[0; 2]; if extras.has[2] { pixels } else { 0 }],
        specular: vec![[255; 4]; if extras.has[3] { pixels } else { 0 }],
        thickest: Vec::new(),
        kind: vec![0; pixels],
        covered: vec![false; pixels],
        samples: 0,
        hits: 0,
    };
    // The triangles that touch each band.
    let mut faces: Vec<Vec<(usize, usize)>> = vec![Vec::new(); size.div_ceil(BAND)];
    for (part, light) in lights.iter().enumerate() {
        for index in 0..light.indices.len() / 3 {
            let Some(face) = Face::new(light, index, size) else {
                continue;
            };
            let rows = face.places.map(|place| place.y);
            let low = rows.into_iter().fold(f32::INFINITY, f32::min).max(0.0) as usize / BAND;
            let high = rows.into_iter().fold(0.0, f32::max) as usize / BAND;
            for band in faces.iter_mut().take(high + 1).skip(low) {
                band.push((part, index));
            }
        }
    }
    let bands = maps
        .color
        .chunks_mut(size * BAND)
        .zip(maps.normal.chunks_mut(size * BAND))
        .zip(maps.surface.chunks_mut(size * BAND))
        .zip(maps.emissive.chunks_mut(size * BAND))
        .zip(maps.covered.chunks_mut(size * BAND))
        .zip(maps.kind.chunks_mut(size * BAND));
    let mut coat = maps.coat.chunks_mut(size * BAND);
    let mut sheen = maps.sheen.chunks_mut(size * BAND);
    let mut glass = maps.glass.chunks_mut(size * BAND);
    let mut specular = maps.specular.chunks_mut(size * BAND);
    let bands = bands.enumerate().map(|(index, (pictures, kind))| {
        let ((((color, normal), surface), emissive), covered) = pictures;
        Band {
            row: index * BAND,
            color,
            normal,
            surface,
            emissive,
            coat: coat.next().unwrap_or_default(),
            sheen: sheen.next().unwrap_or_default(),
            glass: glass.next().unwrap_or_default(),
            specular: specular.next().unwrap_or_default(),
            kind,
            covered,
        }
    });
    let bands = Mutex::new(bands);
    let (samples, hits) = std::thread::scope(|scope| {
        let work = || {
            let (mut samples, mut hits) = (0, 0);
            loop {
                let Some(mut band) = bands.lock().ok().and_then(|mut bands| bands.next()) else {
                    return (samples, hits);
                };
                let list = &faces[band.row / BAND];
                let found = band.fill(both, list, settings);
                samples += found.0;
                hits += found.1;
            }
        };
        let workers: Vec<_> = (0..threads()).map(|_| scope.spawn(work)).collect();
        let counts = workers.into_iter().map(|worker| match worker.join() {
            Ok(counts) => counts,
            Err(panic) => std::panic::resume_unwind(panic),
        });
        counts.fold((0, 0), |sum, more| (sum.0 + more.0, sum.1 + more.1))
    });
    (maps.samples, maps.hits) = (samples, hits);
    if settings.shadow.is_some() {
        for _ in 0..SMOOTH {
            maps.smooth_occlusion(size);
        }
    }
    maps.fill_gaps(size);
    maps.thickest = extras.thickest;
    maps
}

impl Scales {
    fn new(source: &Source, lights: &[Light]) -> Self {
        let mut thickest = vec![0.0f32; source.kinds.len()];
        let mut has = [false; 4];
        for light in lights {
            let kind = &source.kinds[light.kind];
            let own = &mut thickest[light.kind];
            *own = own.max(match light.group {
                Some(_) => kind.thickest,
                None => source.thickest / light.scale,
            });
            let of = kind.features;
            for (has, of) in has
                .iter_mut()
                .zip([of.coat, of.sheen, of.glass, of.specular])
            {
                *has |= of;
            }
        }
        Self {
            has,
            thickest,
            tint: source.kinds.iter().map(|kind| kind.tint).collect(),
        }
    }
}

/// The kind that most of each triangle shows, by piece: what a picture `size`
/// pixels wide would show of it.
pub(super) fn shown(
    source: &Source,
    lights: &[Light],
    layers: &Tree,
    reach: f32,
    size: usize,
) -> Vec<Vec<usize>> {
    /// Rows of points in a triangle at most.
    const ROWS: f32 = 48.0;
    /// The part of a picture that is mostly covered.
    const COVERED: f32 = 0.6;
    let extras = Scales::default();
    let both = Both {
        source,
        lights,
        layers,
        extras: &extras,
    };
    let corners = |light: &Light, index: usize| -> [usize; 3] {
        std::array::from_fn(|slot| light.indices[index * 3 + slot] as usize)
    };
    let area = |light: &Light, index: usize| {
        let [a, b, c] = corners(light, index).map(|corner| light.positions[corner]);
        (b - a).cross(c - a).length() / 2.0
    };
    let mut faces = Vec::new();
    for (part, light) in lights.iter().enumerate() {
        faces.extend((0..light.indices.len() / 3).map(|index| (part, index)));
    }
    let total: f32 = faces
        .iter()
        .map(|(p, index)| area(&lights[*p], *index))
        .sum();
    let pixel = total / (size as f32 * size as f32 * COVERED);
    let kinds = parallel_chunks(&faces, |faces| {
        let kind = |(part, index): &(usize, usize)| {
            let light = &lights[*part];
            let corners = corners(light, *index);
            let mix = |values: &[Vec3], weights: [f32; 3]| -> Vec3 {
                let corners = corners.iter().zip(weights);
                corners
                    .map(|(corner, weight)| values[*corner] * weight)
                    .sum()
            };
            let rows = (area(light, *index) / pixel * 2.0).sqrt().ceil();
            let rows = rows.clamp(2.0, ROWS) as usize;
            let mut counts = [0u32; u8::BITS as usize];
            for i in 0..rows {
                for j in 0..rows - i {
                    let [u, v] = [i, j].map(|step| (step as f32 + 1.0 / 3.0) / rows as f32);
                    let weights = [1.0 - u - v, u, v];
                    let point = mix(&light.positions, weights);
                    let outwards = mix(&light.outwards, weights).normalize_or(Vec3::Y);
                    let (hit, _) = both.find(point, outwards, reach, Only::ALL);
                    if let Some(hit) = hit {
                        let kind = source.tree.triangles[hit.triangle as usize].kind;
                        counts[usize::from(kind)] += 1;
                    }
                }
            }
            // The first of those that show equally often.
            let most = counts.iter().copied().max().unwrap_or(0);
            counts.iter().position(|count| *count == most).unwrap_or(0)
        };
        faces.iter().map(kind).collect()
    });
    let mut shown = vec![Vec::new(); lights.len()];
    for ((part, _), kind) in faces.iter().zip(kinds) {
        shown[lights[*part].piece].push(kind);
    }
    shown
}

impl Band<'_> {
    /// Returns the number of samples and of those a ray found.
    fn fill(&mut self, both: Both, faces: &[(usize, usize)], settings: Settings) -> (u64, u64) {
        let size = settings.size;
        let mut sums = vec![Sum::default(); self.color.len()];
        let rows = self.color.len() / size;
        let (mut samples, mut hits) = (0, 0);
        let faces = faces
            .iter()
            .filter_map(|(part, index)| Face::new(&both.lights[*part], *index, size));
        let faces: Vec<Face> = faces.collect();
        let bounds = |values: [f32; 3], start: usize, count: usize| {
            let low = values.into_iter().fold(f32::INFINITY, f32::min) - start as f32;
            let high = values.into_iter().fold(0.0, f32::max) - start as f32;
            (low.max(0.0) as usize)..((high.max(0.0) as usize + 1).min(count))
        };
        for face in &faces {
            for row in bounds(face.places.map(|place| place.y), self.row, rows) {
                for column in bounds(face.places.map(|place| place.x), 0, size) {
                    let sum = &mut sums[row * size + column];
                    for sample in 0..SAMPLES {
                        // Along shared edges the first triangle wins.
                        if sum.taken >> sample & 1 == 1 {
                            continue;
                        }
                        let step = |i: usize| (i as f32 + 0.5) / SIDE as f32;
                        let place = Vec2::new(
                            column as f32 + step(sample % SIDE),
                            (self.row + row) as f32 + step(sample / SIDE),
                        );
                        let weights = face.weights(place);
                        if weights.iter().any(|weight| *weight < -1e-5) {
                            continue;
                        }
                        sum.taken |= 1 << sample;
                        samples += 1;
                        let pixel = [column, self.row + row];
                        hits += u64::from(sum.add(both, face, weights, pixel, sample, settings));
                    }
                }
            }
        }
        // Triangles between the samples still get a pixel.
        for face in &faces {
            let middle = (face.places[0] + face.places[1] + face.places[2]) / 3.0;
            let (row, column) = (middle.y as usize, middle.x as usize);
            if !(self.row..self.row + rows).contains(&row) || column >= size {
                continue;
            }
            let sum = &mut sums[(row - self.row) * size + column];
            if sum.taken == 0 {
                sum.taken = 1;
                samples += 1;
                let weights = [1.0 / 3.0; 3];
                hits += u64::from(sum.add(both, face, weights, [column, row], 0, settings));
            }
        }
        let brightest = both.source.materials.brightest.max(f32::MIN_POSITIVE);
        for (index, sum) in sums.iter().enumerate().filter(|(_, sum)| sum.taken != 0) {
            let share = 1.0 / sum.count;
            let mut normal = sum.normal;
            normal.z = normal.z.max(0.0);
            let normal = normal.try_normalize().unwrap_or(Vec3::Z);
            self.covered[index] = true;
            self.kind[index] = sum.kind as u8;
            self.normal[index] = normal.to_array().map(|v| byte(v * 0.5 + 0.5));
            let color = if sum.weight > 0.0 {
                sum.color / sum.weight
            } else {
                Vec3::ZERO
            };
            let [red, green, blue] = color.to_array().map(|v| byte(to_srgb(v)));
            self.color[index] = [red, green, blue, byte(sum.alpha * share)];
            let surface = [sum.light, sum.roughness, sum.metallic];
            self.surface[index] = surface.map(|v| byte(v * share));
            let emissive = sum.emissive * share / brightest;
            self.emissive[index] = emissive.to_array().map(|v| byte(to_srgb(v)));
            let part = |sum: f32, weight: f32| if weight > 0.0 { sum / weight } else { 0.0 };
            if let Some(pixel) = self.coat.get_mut(index) {
                let [strength, rough] = sum.coat;
                *pixel = [strength * share, part(rough, strength)].map(byte);
            }
            if let Some(pixel) = self.sheen.get_mut(index) {
                let [red, green, blue] = (sum.sheen * share).truncate().to_array().map(to_srgb);
                let rough = part(sum.sheen.w, sum.sheen_weight);
                *pixel = [red, green, blue, rough].map(byte);
            }
            if let Some(pixel) = self.glass.get_mut(index) {
                let [passes, thickness] = sum.glass;
                *pixel = [passes * share, part(thickness, passes)].map(byte);
            }
            if let Some(pixel) = self.specular.get_mut(index) {
                let color = (sum.specular * share).truncate().to_array();
                let [red, green, blue] = color.map(to_srgb);
                *pixel = [red, green, blue, sum.specular.w * share].map(byte);
            }
        }
        (samples, hits)
    }
}

fn byte(value: f32) -> u8 {
    (value * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

impl Sum {
    /// Adds a point of the light model; true when a ray found the original.
    fn add(
        &mut self,
        both: Both,
        face: &Face,
        weights: [f32; 3],
        pixel: [usize; 2],
        sample: usize,
        settings: Settings,
    ) -> bool {
        let (source, light) = (both.source, face.light);
        let point = face.mix(&light.positions, weights);
        let outwards = face.mix(&light.outwards, weights).normalize_or(Vec3::Y);
        let (hit, met) = both.find(point, outwards, settings.reach, both.only(light));
        self.count += 1.0;
        self.kind = light.kind;
        let Some(hit) = hit else {
            return false;
        };
        let mut look = source.look(&hit, face.spacing);
        if look.smooth.dot(outwards) < 0.0 {
            (look.normal, look.smooth) = (-look.normal, -look.smooth);
        }

        // As shaders put it together: all three axes at unit length.
        let normal = face.mix(&light.normals, weights).normalize_or(Vec3::Z);
        let corners = face.corners.map(|corner| light.tangents[corner]);
        let mixed: Vec4 = corners.iter().zip(weights).map(|(t, w)| *t * w).sum();
        let tangent = mixed.truncate().normalize_or_zero();
        let across = normal.cross(tangent).normalize_or_zero() * corners[0].w;
        let axes = Mat3::from_cols(tangent, across, normal);
        let wanted = (face.to_mesh(weights) * look.normal).normalize_or(normal);
        if axes.determinant().abs() > 1e-4 {
            self.normal += (axes.inverse() * wanted).normalize_or_zero();
        }

        let weight = match source.materials.cut || source.materials.blended {
            true => look.alpha,
            false => 1.0,
        };
        self.color += look.color * weight;
        self.weight += weight;
        self.alpha += look.alpha;
        self.metallic += look.metallic;
        self.roughness += look.roughness;
        self.emissive += look.emissive;
        self.light += match settings.shadow {
            Some(length) => {
                let open = open_sky(source, &hit, look.smooth, outwards, pixel, sample, length);
                open.min(look.occlusion)
            }
            None => 1.0,
        };

        let scales = both.extras;
        if scales.has.contains(&true) {
            let extras = look.extras;
            let [strength, rough] = extras.coat;
            self.coat[0] += strength;
            self.coat[1] += rough * strength;
            let sheen = Vec4::from_array(extras.sheen);
            let shine = sheen.truncate().max_element();
            self.sheen += sheen.truncate().extend(sheen.w * shine);
            self.sheen_weight += shine;
            let [passes, thickness] = extras.glass;
            let thickest = scales.thickest[light.kind].max(f32::MIN_POSITIVE);
            self.glass[0] += passes;
            self.glass[1] += passes * (thickness / light.scale / thickest).min(1.0);
            let specular = Vec4::from_array(extras.specular);
            self.specular += (specular.truncate() / scales.tint[light.kind]).extend(specular.w);
        }
        met
    }
}

impl Both<'_> {
    /// The surfaces that belong in the pixels of a primitive: those it is
    /// made from, or else all that let light through or not as it does, so
    /// that a pane does not hide what lies behind it.
    fn only(self, light: &Light) -> Only {
        let kinds = &self.source.kinds;
        if light.group.is_some() {
            return Only {
                group: light.group,
                kinds: 1 << light.kind,
            };
        }
        let sheer = kinds[light.kind].features.is_sheer();
        let same = kinds.iter().enumerate();
        let same = same.filter(|(_, kind)| kind.features.is_sheer() == sheer);
        Only {
            group: None,
            kinds: same.fold(0, |bits, (index, _)| bits | 1 << index),
        }
    }

    /// The point of the original over a point of the light model, and whether
    /// a ray met it.
    fn find(self, point: Vec3, outwards: Vec3, reach: f32, only: Only) -> (Option<Hit>, bool) {
        let tree = &self.source.tree;
        let ray = tree.along(point, outwards, [reach; 2], only);
        let ray = ray.map(|hit| self.uncover(hit, point, outwards, reach, only));
        // Where rays miss, at borders and in gaps, the nearest point serves.
        let hit = ray
            .or_else(|| tree.closest(point, Some(outwards), only))
            .or_else(|| tree.closest(point, None, only))
            .or_else(|| tree.closest(point, None, Only::ALL));
        (hit, ray.is_some())
    }

    /// The outermost of the layers of the original that lie over a hit, such
    /// as a lens over the wall behind it. A layer the light model has too
    /// gets its own pixels there.
    fn uncover(self, mut hit: Hit, point: Vec3, outwards: Vec3, reach: f32, only: Only) -> Hit {
        let step = reach * 1e-3;
        for _ in 0..8 {
            let start = hit.distance + step;
            let ahead = [0.0, reach - start];
            let tree = &self.source.tree;
            let Some(next) = tree.along(point + outwards * start, outwards, ahead, only) else {
                break;
            };
            let distance = start + next.distance;
            let opaque = tree.triangles[next.triangle as usize].shade == Shade::Full;
            let ahead = [-step, distance.max(0.0) + reach];
            if !opaque
                || self
                    .layers
                    .along(point, outwards, ahead, Only::ALL)
                    .is_some()
            {
                break;
            }
            hit = Hit { distance, ..next };
        }
        hit
    }
}

/// The share of light from all around that reaches a point of the original.
fn open_sky(
    source: &Source,
    hit: &Hit,
    normal: Vec3,
    outwards: Vec3,
    pixel: [usize; 2],
    sample: usize,
    length: f32,
) -> f32 {
    let triangle = &source.tree.triangles[hit.triangle as usize];
    let mut face = triangle.cross().normalize_or(normal);
    if face.dot(outwards) < 0.0 {
        face = -face;
    }
    let [ab, ac] = triangle.sides;
    let point = triangle.corner + ab * hit.u + ac * hit.v;
    let origin = point + face * (source.size as f32 * 2e-5);
    let side = normal.any_orthonormal_vector();
    let up = normal.cross(side);
    // The same even sequence in every pixel, shifted by its own amount.
    let mut state =
        (pixel[0] as u32).wrapping_mul(0x9e37_79b1) ^ (pixel[1] as u32).wrapping_mul(0x85eb_ca77);
    let shifts = [0; 3].map(|_| {
        state = (state ^ state >> 15).wrapping_mul(0x2c1b_3c6d);
        state = (state ^ state >> 12).wrapping_mul(0x297a_2d39);
        state ^= state >> 15;
        (state >> 8) as f32 / (1 << 24) as f32
    });
    let mut open = 0;
    for ray in 0..RAYS {
        let number = (sample * RAYS + ray) as f32;
        // The R3 low-discrepancy sequence.
        let [turn, tilt, far] = [0.819_172_5, 0.671_043_6, 0.549_700_5].map(|step| step * number);
        let turn = (turn + shifts[0]).fract() * std::f32::consts::TAU;
        let tilt = (tilt + shifts[1]).fract();
        // Rays of every length: what is close takes more light.
        let far = (far + shifts[2]).fract() * length;
        let (sin, cos) = turn.sin_cos();
        let flat = tilt.sqrt();
        let mut direction =
            side * (cos * flat) + up * (sin * flat) + normal * (1.0 - tilt).max(0.0).sqrt();
        let below = direction.dot(face);
        if below < 0.0 {
            direction -= face * (2.0 * below);
        }
        let stops = |hit: Hit| source.is_solid(&hit);
        open += usize::from(!source.tree.is_blocked(origin, direction, far, stops));
    }
    open as f32 / RAYS as f32
}

impl Maps {
    /// Averages the occlusion with that of the neighbours. Pieces of the
    /// surface have empty pixels between them, so they do not mix.
    fn smooth_occlusion(&mut self, size: usize) {
        let old: Vec<u8> = self.surface.iter().map(|pixel| pixel[0]).collect();
        for index in (0..old.len()).filter(|index| self.covered[*index]) {
            let (row, column) = (index / size, index % size);
            let (mut sum, mut count) = (0u32, 0u32);
            for y in row.saturating_sub(1)..(row + 2).min(size) {
                for x in column.saturating_sub(1)..(column + 2).min(size) {
                    if self.covered[y * size + x] {
                        sum += u32::from(old[y * size + x]);
                        count += 1;
                    }
                }
            }
            self.surface[index][0] = ((sum + count / 2) / count.max(1)) as u8;
        }
    }

    /// Gives every pixel without a triangle the content of the nearest one
    /// that has, so that nothing foreign shows at borders and in smaller
    /// levels of the texture.
    fn fill_gaps(&mut self, size: usize) {
        const NONE: u32 = u32::MAX;
        let covered = self.covered.iter().enumerate();
        let mut nearest: Vec<u32> = covered
            .map(|(index, covered)| if *covered { index as u32 } else { NONE })
            .collect();
        let mut visit = |row: usize, column: usize, steps: [(isize, isize); 4]| {
            let index = row * size + column;
            let distance = |from: u32| {
                if from == NONE {
                    return usize::MAX;
                }
                let (y, x) = (from as usize / size, from as usize % size);
                y.abs_diff(row).pow(2) + x.abs_diff(column).pow(2)
            };
            for (down, right) in steps {
                let (Some(y), Some(x)) = (
                    row.checked_add_signed(down),
                    column.checked_add_signed(right),
                ) else {
                    continue;
                };
                if y < size && x < size {
                    let other = nearest[y * size + x];
                    if distance(other) < distance(nearest[index]) {
                        nearest[index] = other;
                    }
                }
            }
        };
        // Down and back up, each row in both directions.
        let nothing = (0, 0);
        for row in 0..size {
            for column in 0..size {
                visit(row, column, [(-1, -1), (-1, 0), (-1, 1), (0, -1)]);
            }
            for column in (0..size).rev() {
                visit(row, column, [(0, 1), nothing, nothing, nothing]);
            }
        }
        for row in (0..size).rev() {
            for column in (0..size).rev() {
                visit(row, column, [(1, 1), (1, 0), (1, -1), (0, 1)]);
            }
            for column in 0..size {
                visit(row, column, [(0, -1), nothing, nothing, nothing]);
            }
        }
        for (index, from) in nearest.into_iter().enumerate() {
            if from != NONE && !self.covered[index] {
                let from = from as usize;
                self.color[index] = self.color[from];
                self.normal[index] = self.normal[from];
                self.surface[index] = self.surface[from];
                self.emissive[index] = self.emissive[from];
                self.kind[index] = self.kind[from];
                for list in [&mut self.coat, &mut self.glass] {
                    if let Some(value) = list.get(from).copied() {
                        list[index] = value;
                    }
                }
                for list in [&mut self.sheen, &mut self.specular] {
                    if let Some(value) = list.get(from).copied() {
                        list[index] = value;
                    }
                }
            }
        }
    }
}
