//! Writes the baked pictures and a material for each kind of surface.

use std::collections::{BTreeMap, BTreeSet};

use gltf_kit::{
    Asset, Image, Index, Material, PbrMetallicRoughness, Sampler, Texture, TextureInfo,
};
use image::{DynamicImage, GrayImage, RgbImage, RgbaImage};
use serde_json::{json, Value};

use super::kinds::{Kind, IOR};
use super::maps::Maps;
use super::source::Materials;
use super::{each, Map};
use crate::error::Result;
use crate::surface::threads;
use crate::texture::{png, to_linear};

/// Values this close are one value; the rest is rounding.
const SAME: u8 = 2;

/// Occlusion that is nowhere darker is noise.
const OPEN: u8 = 245;

/// Whether a channel of a pixel counts: a roughness means nothing where the strength it belongs to is nothing.
type Counts<const N: usize> = fn(&[u8; N], usize) -> bool;

/// Lowest and highest value of a channel, and the average.
#[derive(Debug, Clone, Copy)]
struct Range {
    low: u8,
    high: u8,
    sum: u64,
    count: u64,
}

impl Range {
    const NOTHING: Self = Self {
        low: 255,
        high: 0,
        sum: 0,
        count: 0,
    };

    fn add(&mut self, value: u8) {
        (self.low, self.high) = (value.min(self.low), value.max(self.high));
        (self.sum, self.count) = (self.sum + u64::from(value), self.count + 1);
    }

    fn mean(&self) -> f64 {
        self.sum as f64 / self.count.max(1) as f64
    }

    fn varies(&self) -> bool {
        self.high > self.low.saturating_add(SAME)
    }

    fn factor(&self) -> f64 {
        self.mean() / 255.0
    }

    /// The factor of a channel stored in sRGB.
    fn light(&self) -> f64 {
        let mean = self.mean();
        let low = to_linear(mean.floor() as u8);
        let high = to_linear(mean.ceil() as u8);
        f64::from(low + (high - low) * mean.fract() as f32)
    }
}

/// The pixels that count, and the kind of each.
struct Pixels {
    covered: Vec<bool>,
    kind: Vec<u8>,
    kinds: usize,
}

impl Pixels {
    /// The ranges of each kind. One without any pixel gets those of all.
    fn ranges<const N: usize>(&self, pixels: &[[u8; N]], counts: Counts<N>) -> Vec<[Range; N]> {
        let mut ranges = vec![[Range::NOTHING; N]; self.kinds];
        let mut all = [Range::NOTHING; N];
        let places = pixels.iter().zip(&self.covered).zip(&self.kind);
        for ((pixel, _), kind) in places.filter(|((_, covered), _)| **covered) {
            let own = &mut ranges[usize::from(*kind)];
            for (channel, value) in pixel.iter().enumerate() {
                if counts(pixel, channel) {
                    own[channel].add(*value);
                    all[channel].add(*value);
                }
            }
        }
        for own in ranges.iter_mut().flat_map(|own| own.iter_mut().zip(&all)) {
            if own.0.count == 0 {
                *own.0 = *own.1;
            }
        }
        ranges
    }

    /// The pixels of a picture, white in channels that are not `kept` for the
    /// kind of the pixel.
    fn picture<const N: usize>(&self, pixels: &[[u8; N]], kept: &[[bool; N]]) -> Vec<u8> {
        let places = pixels.iter().zip(&self.kind);
        let values = places.flat_map(|(pixel, kind)| {
            let kept = &kept[usize::from(*kind)];
            std::array::from_fn::<u8, N, _>(|i| if kept[i] { pixel[i] } else { 255 })
        });
        values.collect()
    }
}

/// What the original looks like, beside the pictures.
pub(super) struct Looks<'a> {
    pub materials: Materials,
    pub kinds: &'a [Kind],
    /// The kinds that are drawn.
    pub used: &'a BTreeSet<usize>,
}

/// A material whose textures have no number yet.
struct Draft {
    kind: usize,
    material: Material,
    surface: PbrMetallicRoughness,
    maps: Vec<Map>,
    /// Textures of extensions, by the names of the extension and the entry.
    slots: Vec<(Map, &'static str, &'static str)>,
}

impl Draft {
    fn extend(&mut self, name: &str, values: Value) {
        self.material.extensions.insert(name.into(), values);
    }

    /// Notes which entries of an extension get a texture.
    fn fill<const N: usize>(
        &mut self,
        map: Map,
        extension: &'static str,
        entries: [&'static str; N],
        textured: [bool; N],
    ) {
        let entries = entries.into_iter().zip(textured);
        let entries = entries.filter(|(_, textured)| *textured);
        self.slots
            .extend(entries.map(|(entry, _)| (map, extension, entry)));
    }
}

/// The pictures that are written, and the maps nobody asked for.
struct Pictures<'a> {
    size: u32,
    wanted: &'a [Map],
    missing: Vec<Map>,
    list: Vec<(Map, DynamicImage)>,
}

impl Pictures<'_> {
    /// Whether a map that varies gets a texture.
    fn takes(&mut self, map: Map, varies: bool) -> bool {
        let wanted = self.wanted.contains(&map);
        if varies && !wanted && !self.missing.contains(&map) {
            self.missing.push(map);
        }
        varies && wanted
    }

    fn push(&mut self, map: Map, bytes: Vec<u8>) {
        let size = self.size;
        let image = match bytes.len() / (size as usize * size as usize).max(1) {
            1 => GrayImage::from_raw(size, size, bytes).map(DynamicImage::ImageLuma8),
            3 => RgbImage::from_raw(size, size, bytes).map(DynamicImage::ImageRgb8),
            _ => RgbaImage::from_raw(size, size, bytes).map(DynamicImage::ImageRgba8),
        };
        self.list.extend(image.map(|image| (map, image)));
    }

    /// Adds a picture with values in red and green, when a kind needs it.
    fn add_data(&mut self, map: Map, pixels: &Pixels, values: &[[u8; 2]], kept: &[[bool; 3]]) {
        if kept.as_flattened().contains(&true) {
            let values: Vec<[u8; 3]> = values.iter().map(|[r, g]| [*r, *g, 255]).collect();
            self.push(map, pixels.picture(&values, kept));
        }
    }

    /// Adds a picture with a colour and a value in alpha, when a kind needs
    /// it.
    fn add_color(&mut self, map: Map, pixels: &Pixels, values: &[[u8; 4]], kept: &[[bool; 4]]) {
        if kept.iter().any(|kept| kept[3]) {
            self.push(map, pixels.picture(values, kept));
        } else if kept.as_flattened().contains(&true) {
            let values: Vec<[u8; 3]> = values.iter().map(|[r, g, b, _]| [*r, *g, *b]).collect();
            let kept: Vec<[bool; 3]> = kept.iter().map(|[r, g, b, _]| [*r, *g, *b]).collect();
            self.push(map, pixels.picture(&values, &kept));
        }
    }
}

/// The new materials by kind.
type Written = BTreeMap<usize, Index<Material>>;

/// Adds a material for each kind that is drawn. Returns them by kind, and the
/// maps that got a texture. All share the same pictures; maps without
/// information are left out.
pub(super) fn write(
    asset: &mut Asset,
    mut maps: Maps,
    size: u32,
    wanted: &[Map],
    looks: Looks,
    notes: &mut Vec<String>,
) -> Result<(Written, Vec<Map>)> {
    let pixels = Pixels {
        covered: std::mem::take(&mut maps.covered),
        kind: std::mem::take(&mut maps.kind),
        kinds: looks.kinds.len(),
    };
    let mut pictures = Pictures {
        size,
        wanted,
        missing: Vec::new(),
        list: Vec::new(),
    };
    let draft = |kind: &usize| Draft {
        kind: *kind,
        material: Material {
            name: Some(looks.kinds[*kind].features.name()),
            double_sided: looks.kinds[*kind].double_sided.then_some(true),
            ..Material::default()
        },
        surface: PbrMetallicRoughness::default(),
        maps: Vec::new(),
        slots: Vec::new(),
    };
    let mut drafts: Vec<Draft> = looks.used.iter().map(draft).collect();

    color(&mut maps, &pixels, &looks, &mut drafts, &mut pictures);
    if looks.materials.unlit {
        for draft in &mut drafts {
            draft.extend("KHR_materials_unlit", json!({}));
            draft.surface.metallic_factor = Some(0.0);
            draft.surface.roughness_factor = Some(1.0);
        }
    } else {
        lit(&mut maps, &pixels, &looks, &mut drafts, &mut pictures);
        extensions(&mut maps, &pixels, &looks, &mut drafts, &mut pictures);
    }
    if !pictures.missing.is_empty() {
        let missing: Vec<&str> = pictures.missing.iter().map(|map| map.name()).collect();
        notes.push(format!(
            "not asked for, although the original has it: {}; the result has no normals, \
             occlusion and light of its own then, and an average of everything else",
            missing.join(", ")
        ));
    }

    let pictures = pictures.list;
    let encoded = each(pictures.len(), threads(), |index| png(&pictures[index].1));
    let sampler = asset.document.push(Sampler {
        mag_filter: Some(9729),
        min_filter: Some(9987),
        wrap_s: Some(33071),
        wrap_t: Some(33071),
        ..Sampler::default()
    });
    let mut written: Vec<(Map, Index<Texture>)> = Vec::new();
    for ((map, _), bytes) in pictures.iter().zip(encoded) {
        let image = asset.document.push(Image {
            name: Some(format!("baked {}", map.name())),
            ..Image::default()
        });
        asset.set_image(image, "image/png", &bytes?)?;
        let index = asset.document.push(Texture {
            sampler: Some(sampler),
            source: Some(image),
            ..Texture::default()
        });
        written.push((*map, index));
        let shaded = drafts.iter().any(|d| d.maps.contains(&Map::Occlusion));
        if *map == Map::MetallicRoughness && shaded {
            // In the red channel of the same picture.
            written.push((Map::Occlusion, index));
        }
    }
    let texture = |map: &Map| {
        let index = written.iter().find(|(other, _)| other == map)?.1;
        Some(TextureInfo {
            index,
            ..TextureInfo::default()
        })
    };
    let mut materials = BTreeMap::new();
    for draft in drafts {
        let (mut material, mut surface) = (draft.material, draft.surface);
        for map in &draft.maps {
            match map {
                Map::Color => surface.base_color_texture = texture(map),
                Map::Normal => material.normal_texture = texture(map),
                Map::MetallicRoughness => surface.metallic_roughness_texture = texture(map),
                Map::Occlusion => material.occlusion_texture = texture(map),
                Map::Emissive => material.emissive_texture = texture(map),
                Map::ClearCoat | Map::Sheen | Map::Transmission | Map::Specular => {}
            }
        }
        for (map, extension, entry) in &draft.slots {
            let info = texture(map).and_then(|info| serde_json::to_value(info).ok());
            let values = material.extensions.get_mut(*extension);
            if let (Some(info), Some(Value::Object(values))) = (info, values) {
                values.insert((*entry).into(), info);
            }
        }
        for name in material.extensions.keys() {
            asset.document.use_extension(name, false);
        }
        material.pbr_metallic_roughness = Some(surface);
        materials.insert(draft.kind, asset.document.push(material));
    }
    Ok((materials, written.into_iter().map(|(map, _)| map).collect()))
}

/// Colour, with alpha where it matters.
fn color(
    maps: &mut Maps,
    pixels: &Pixels,
    looks: &Looks,
    drafts: &mut [Draft],
    pictures: &mut Pictures,
) {
    let color = std::mem::take(&mut maps.color);
    let ranges = pixels.ranges(&color, |_, _| true);
    let (mut textured, mut any_clear) = (false, false);
    for draft in drafts {
        let own = &ranges[draft.kind];
        let [red, green, blue, alpha] = own;
        let clear = alpha.low < 255 && pictures.wanted.contains(&Map::Color);
        if clear && looks.kinds[draft.kind].features.blended {
            draft.material.alpha_mode = Some("BLEND".into());
        } else if clear {
            draft.material.alpha_mode = Some("MASK".into());
            draft.material.alpha_cutoff = Some(0.5);
        }
        if pictures.takes(Map::Color, own.iter().any(Range::varies)) {
            draft.maps.push(Map::Color);
            textured = true;
            any_clear |= clear;
        } else {
            let alpha = if clear { alpha.factor() } else { 1.0 };
            let factor = [red.light(), green.light(), blue.light(), alpha];
            draft.surface.base_color_factor = (factor != [1.0; 4]).then_some(factor);
        }
    }
    if textured {
        let bytes = match any_clear {
            true => color.as_flattened().to_vec(),
            false => color.iter().flat_map(|[r, g, b, _]| [*r, *g, *b]).collect(),
        };
        pictures.push(Map::Color, bytes);
    }
}

/// Normals, roughness, metalness, occlusion and light.
fn lit(
    maps: &mut Maps,
    pixels: &Pixels,
    looks: &Looks,
    drafts: &mut [Draft],
    pictures: &mut Pictures,
) {
    let normal = std::mem::take(&mut maps.normal);
    let ranges = pixels.ranges(&normal, |_, _| true);
    let mut textured = false;
    for draft in &mut *drafts {
        // One step beside the middle is rounding.
        let bent = ranges[draft.kind][..2]
            .iter()
            .any(|range| range.low < 127 || range.high > 129);
        if pictures.takes(Map::Normal, bent) {
            draft.maps.push(Map::Normal);
            textured = true;
        }
    }
    if textured {
        pictures.push(Map::Normal, normal.as_flattened().to_vec());
    }
    drop(normal);

    let surface = std::mem::take(&mut maps.surface);
    let ranges = pixels.ranges(&surface, |_, _| true);
    let (mut textured, mut any_shaded) = (false, false);
    let mut kept = vec![[false; 3]; pixels.kinds];
    for draft in &mut *drafts {
        let [open, rough, metal] = &ranges[draft.kind];
        let varies = rough.varies() || metal.varies();
        let own = pictures.takes(Map::MetallicRoughness, varies);
        let shaded = open.low < OPEN && pictures.wanted.contains(&Map::Occlusion);
        // What does not vary is a factor, and occlusion shares the file.
        kept[draft.kind] = [shaded, own && rough.varies(), own && metal.varies()];
        let [_, rough_varies, metal_varies] = kept[draft.kind];
        draft.surface.metallic_factor = (!metal_varies).then(|| metal.factor());
        draft.surface.roughness_factor = (!rough_varies).then(|| rough.factor());
        if own {
            draft.maps.push(Map::MetallicRoughness);
        }
        if shaded {
            draft.maps.push(Map::Occlusion);
        }
        textured |= own;
        any_shaded |= shaded;
    }
    if textured {
        pictures.push(Map::MetallicRoughness, pixels.picture(&surface, &kept));
    } else if any_shaded {
        let open: Vec<[u8; 1]> = surface.iter().map(|[open, ..]| [*open]).collect();
        let kept: Vec<[bool; 1]> = kept.iter().map(|[shaded, ..]| [*shaded]).collect();
        pictures.push(Map::Occlusion, pixels.picture(&open, &kept));
    }
    drop(surface);

    let emissive = std::mem::take(&mut maps.emissive);
    let ranges = pixels.ranges(&emissive, |_, _| true);
    let brightest = f64::from(looks.materials.brightest);
    let mut textured = false;
    for draft in drafts {
        let light = &ranges[draft.kind];
        if light.iter().all(|range| range.high == 0) {
            continue;
        }
        let varies = light.iter().any(Range::varies);
        let own = pictures.takes(Map::Emissive, varies);
        let factor = match (own, varies) {
            (true, _) => [brightest; 3],
            (false, false) => light.map(|range| range.light() * brightest),
            (false, true) => [0.0; 3],
        };
        if own {
            draft.maps.push(Map::Emissive);
            textured = true;
        }
        let most = factor.into_iter().fold(1.0, f64::max);
        draft.material.emissive_factor = Some(factor.map(|v| v / most));
        if most > 1.0 {
            draft.extend(
                "KHR_materials_emissive_strength",
                json!({ "emissiveStrength": most }),
            );
        }
    }
    if textured {
        pictures.push(Map::Emissive, emissive.as_flattened().to_vec());
    }
}

/// Clear coat, sheen, glass and highlights of another strength or colour.
/// Values that vary are in the channels that the extensions read, so that one
/// picture has all of them.
fn extensions(
    maps: &mut Maps,
    pixels: &Pixels,
    looks: &Looks,
    drafts: &mut [Draft],
    pictures: &mut Pictures,
) {
    let data = |range: &Range, textured: bool| if textured { 1.0 } else { range.factor() };
    let light = |ranges: &[Range], textured: bool| -> Vec<f64> {
        let factor = |range: &Range| if textured { 1.0 } else { range.light() };
        ranges.iter().map(factor).collect()
    };
    let varies = |ranges: &[Range]| ranges.iter().any(Range::varies);
    let features = |draft: &Draft| looks.kinds[draft.kind].features;

    let coat = std::mem::take(&mut maps.coat);
    let ranges = pixels.ranges(&coat, |pixel, channel| channel == 0 || pixel[0] > 0);
    let mut kept = vec![[false; 3]; pixels.kinds];
    let name = "KHR_materials_clearcoat";
    for draft in drafts.iter_mut().filter(|draft| features(draft).coat) {
        let [strength, rough] = &ranges[draft.kind];
        if strength.high == 0 {
            continue;
        }
        let own = [strength, rough].map(|r| pictures.takes(Map::ClearCoat, r.varies()));
        kept[draft.kind] = [own[0], own[1], false];
        let factors = json!({
            "clearcoatFactor": data(strength, own[0]),
            "clearcoatRoughnessFactor": data(rough, own[1]),
        });
        draft.extend(name, factors);
        let entries = ["clearcoatTexture", "clearcoatRoughnessTexture"];
        draft.fill(Map::ClearCoat, name, entries, own);
    }
    pictures.add_data(Map::ClearCoat, pixels, &coat, &kept);
    drop(coat);

    let sheen = std::mem::take(&mut maps.sheen);
    let ranges = pixels.ranges(&sheen, |pixel, channel| channel < 3 || pixel[..3] != [0; 3]);
    let mut kept = vec![[false; 4]; pixels.kinds];
    let name = "KHR_materials_sheen";
    for draft in drafts.iter_mut().filter(|draft| features(draft).sheen) {
        let (color, rough) = ranges[draft.kind].split_at(3);
        if color.iter().all(|range| range.high == 0) {
            continue;
        }
        let own = [color, rough].map(|r| pictures.takes(Map::Sheen, varies(r)));
        kept[draft.kind] = [own[0], own[0], own[0], own[1]];
        let factors = json!({
            "sheenColorFactor": light(color, own[0]),
            "sheenRoughnessFactor": data(&rough[0], own[1]),
        });
        draft.extend(name, factors);
        let entries = ["sheenColorTexture", "sheenRoughnessTexture"];
        draft.fill(Map::Sheen, name, entries, own);
    }
    pictures.add_color(Map::Sheen, pixels, &sheen, &kept);
    drop(sheen);

    let glass = std::mem::take(&mut maps.glass);
    let ranges = pixels.ranges(&glass, |pixel, channel| channel == 0 || pixel[0] > 0);
    let mut kept = vec![[false; 3]; pixels.kinds];
    for draft in drafts.iter_mut().filter(|draft| features(draft).glass) {
        let [passes, thickness] = &ranges[draft.kind];
        if passes.high == 0 {
            continue;
        }
        let own = [passes, thickness].map(|r| pictures.takes(Map::Transmission, r.varies()));
        kept[draft.kind] = [own[0], own[1], false];
        let name = "KHR_materials_transmission";
        draft.extend(name, json!({ "transmissionFactor": data(passes, own[0]) }));
        let entry = ["transmissionTexture"];
        draft.fill(Map::Transmission, name, entry, [own[0]]);
        if thickness.high == 0 {
            continue;
        }
        let name = "KHR_materials_volume";
        let thickest = f64::from(maps.thickest[draft.kind]);
        let absorption = looks.kinds[draft.kind].absorption;
        let mut factors = json!({
            "thicknessFactor": thickest * data(thickness, own[1]),
            "attenuationColor": absorption.color,
        });
        if let Some(distance) = absorption.distance {
            factors["attenuationDistance"] = json!(distance);
        }
        draft.extend(name, factors);
        draft.fill(Map::Transmission, name, ["thicknessTexture"], [own[1]]);
    }
    pictures.add_data(Map::Transmission, pixels, &glass, &kept);
    drop(glass);

    let specular = std::mem::take(&mut maps.specular);
    let ranges = pixels.ranges(&specular, |_, _| true);
    let mut kept = vec![[false; 4]; pixels.kinds];
    let name = "KHR_materials_specular";
    for draft in drafts.iter_mut() {
        let kind = &looks.kinds[draft.kind];
        if kind.ior != IOR && (kind.features.specular || kind.features.glass) {
            draft.extend("KHR_materials_ior", json!({ "ior": kind.ior }));
        }
        let (color, strength) = ranges[draft.kind].split_at(3);
        let plain = kind.tint == 1.0 && ranges[draft.kind].iter().all(|range| range.low == 255);
        if !kind.features.specular || plain {
            continue;
        }
        let own = [color, strength].map(|r| pictures.takes(Map::Specular, varies(r)));
        kept[draft.kind] = [own[0], own[0], own[0], own[1]];
        let mut tint = light(color, own[0]);
        for value in &mut tint {
            *value *= f64::from(kind.tint);
        }
        let factors = json!({
            "specularColorFactor": tint,
            "specularFactor": data(&strength[0], own[1]),
        });
        draft.extend(name, factors);
        let entries = ["specularColorTexture", "specularTexture"];
        draft.fill(Map::Specular, name, entries, own);
    }
    pictures.add_color(Map::Specular, pixels, &specular, &kept);
}
