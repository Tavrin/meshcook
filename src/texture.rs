//! Reading, resizing and encoding textures.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use clap::ValueEnum;
use gltf_kit::{Asset, Document, Image, Index, Texture};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, RgbaImage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{fail, Result};
use crate::surface::parallel_chunks;
use crate::{dds, ktx};

/// The file format of textures in the output.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum TextureFormat {
    /// As they are; resized ones keep their format, or become PNG when they
    /// were DDS or AVIF.
    #[default]
    Keep,
    /// PNG, exact.
    Png,
    /// JPEG for opaque colour, PNG for everything else.
    Jpeg,
    /// BC7 with mipmaps in DDS (MSFT_texture_dds), with the PNG or JPEG kept
    /// for programs that cannot read it.
    Dds,
    /// KTX2 with Basis Universal compression and mipmaps (KHR_texture_basisu):
    /// small files that take a quarter of the graphics memory or less.
    Ktx2,
}

/// What a texture holds, which decides how it may be resized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Role {
    /// sRGB colour.
    pub color: bool,
    /// Tangent-space normals and nothing else.
    pub normal: bool,
    /// Normals in one place and something else in another.
    pub mixed_normal: bool,
    /// The alpha channel is used.
    pub alpha: bool,
}

/// How each image is used by the materials.
pub fn roles(doc: &Document) -> BTreeMap<usize, Role> {
    fn walk(value: &Value, found: &mut dyn FnMut(&str, usize)) {
        let Value::Object(fields) = value else { return };
        for (name, field) in fields {
            if name.ends_with("Texture") {
                if let Some(index) = field.get("index").and_then(Value::as_u64) {
                    found(name, index as usize);
                }
            } else if name != "extras" {
                walk(field, found);
            }
        }
    }
    let mut roles: BTreeMap<usize, Role> = BTreeMap::new();
    for material in &doc.materials {
        let Ok(value) = serde_json::to_value(material) else {
            continue;
        };
        let blended = material
            .alpha_mode
            .as_deref()
            .is_some_and(|mode| mode != "OPAQUE");
        walk(&value, &mut |name, texture| {
            let color = matches!(
                name,
                "baseColorTexture"
                    | "emissiveTexture"
                    | "diffuseTexture"
                    | "specularGlossinessTexture"
                    | "sheenColorTexture"
                    | "specularColorTexture"
                    | "diffuseTransmissionColorTexture"
            );
            // These keep a value in alpha whatever the alpha mode.
            let packed = matches!(
                name,
                "specularGlossinessTexture"
                    | "specularTexture"
                    | "sheenRoughnessTexture"
                    | "diffuseTransmissionTexture"
            );
            let base = matches!(name, "baseColorTexture" | "diffuseTexture");
            let Some(texture) = doc.textures.get(texture) else {
                return;
            };
            for image in texture.images() {
                let normal = name.to_lowercase().contains("normal");
                let role = roles.entry(image.get()).or_insert(Role {
                    color,
                    normal,
                    mixed_normal: false,
                    alpha: false,
                });
                role.color |= color;
                role.mixed_normal |= role.normal != normal;
                role.normal &= normal;
                role.alpha |= packed || (base && blended);
            }
        });
    }
    roles
}

/// Refuses pictures that would take gigabytes; a blank one is a tiny file.
pub(crate) fn check_size(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 1 << 28 {
        return Err(fail!(
            "a picture of {width} x {height} pixels is not supported"
        ));
    }
    Ok(())
}

/// Decodes any supported picture, refusing absurd sizes.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    match gltf_kit::sniff_image(bytes) {
        Some("image/ktx2") => return ktx::decode(bytes),
        Some("image/avif") => return avif(bytes),
        _ => {}
    }
    if let Some(image) = dds::decode(bytes)? {
        return Ok(image);
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    // TGA has no signature.
    if reader.format().is_none() {
        reader.set_format(ImageFormat::Tga);
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    limits.max_alloc = Some(1 << 30);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    check_size(width, height)?;
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    Ok(DynamicImage::from_decoder(decoder)?)
}

/// The width and height of a picture from its first bytes; `None` when they
/// do not tell.
pub(crate) fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if gltf_kit::sniff_image(bytes) == Some("image/avif") {
        let info = heifer::read_info(bytes).ok()?;
        return Some((info.width, info.height));
    }
    gltf_kit::image_size(bytes).or_else(|| {
        let reader = image::ImageReader::new(Cursor::new(bytes));
        reader.with_guessed_format().ok()?.into_dimensions().ok()
    })
}

/// The width and height of a picture, without decoding it where the format
/// allows.
#[cfg(feature = "usd")]
pub(crate) fn size(bytes: &[u8]) -> Result<(u32, u32)> {
    let reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let known = reader.format().and_then(|_| reader.into_dimensions().ok());
    let (width, height) = match known {
        Some(size) => size,
        None => {
            let picture = decode(bytes)?;
            (picture.width(), picture.height())
        }
    };
    check_size(width, height)?;
    Ok((width, height))
}

/// Decodes an AVIF picture. Its values are taken as they are stored, as glTF
/// asks for: normal maps and roughness are not colours.
fn avif(bytes: &[u8]) -> Result<DynamicImage> {
    let bad = |error| fail!("the AVIF file cannot be read: {error}");
    let options = heifer::Options::new()
        .with_max_pixels(1 << 28)
        .with_max_memory_bytes(3 << 30);
    let picture = heifer::decode_rgba8(bytes, &options).map_err(bad)?;
    check_size(picture.width, picture.height)?;
    let image = RgbaImage::from_raw(picture.width, picture.height, picture.data)
        .map(DynamicImage::ImageRgba8)
        .ok_or_else(|| fail!("the AVIF file is incomplete"))?;
    Ok(if picture.has_alpha {
        image
    } else {
        image.to_rgb8().into()
    })
}

/// Encodes pixels as PNG.
pub fn png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::Png)?;
    Ok(bytes.into_inner())
}

fn jpeg(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90);
    match image {
        DynamicImage::ImageLuma8(gray) => gray.write_with_encoder(encoder)?,
        other => other.to_rgb8().write_with_encoder(encoder)?,
    }
    Ok(bytes)
}

pub(crate) fn to_linear(value: u8) -> f32 {
    let v = f32::from(value) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

pub(crate) fn to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

/// Shrinks by averaging the covered area: colours as light, weighted by
/// alpha where alpha is used, and normals back to unit length.
pub fn shrink(image: &RgbaImage, width: u32, height: u32, role: Role) -> RgbaImage {
    let (from_width, from_height) = (image.width() as usize, image.height() as usize);
    let (to_width, to_height) = (width.max(1) as usize, height.max(1) as usize);
    let linear: Vec<f32> = (0..=255u8)
        .map(|v| match role.color {
            true => to_linear(v),
            false => f32::from(v) / 255.0,
        })
        .collect();
    let columns = shares(from_width, to_width);
    let rows = shares(from_height, to_height);
    let source = image.as_raw();

    let lines: Vec<usize> = (0..to_height).collect();
    let pixels = parallel_chunks(&lines, |lines| {
        let mut out = Vec::with_capacity(lines.len() * to_width * 4);
        for line in lines {
            // Columns first, then the rows of the result.
            let mut sums = vec![[0.0f32; 5]; to_width];
            for (row, row_share) in &rows[*line] {
                let row = &source[row * from_width * 4..(row + 1) * from_width * 4];
                for (sum, shares) in sums.iter_mut().zip(&columns) {
                    for (column, share) in shares {
                        let pixel = &row[column * 4..column * 4 + 4];
                        let alpha = f32::from(pixel[3]) / 255.0;
                        let share = share * row_share;
                        let weight = if role.alpha { share * alpha } else { share };
                        for channel in 0..3 {
                            sum[channel] += linear[usize::from(pixel[channel])] * weight;
                        }
                        sum[3] += alpha * share;
                        sum[4] += weight;
                    }
                }
            }
            for sum in sums {
                let mut color = [0, 1, 2].map(|c| if sum[4] > 0.0 { sum[c] / sum[4] } else { 0.0 });
                if role.normal {
                    let normal = color.map(|v| v * 2.0 - 1.0);
                    let length = normal.iter().map(|v| v * v).sum::<f32>().sqrt();
                    if length > 1e-6 {
                        color = normal.map(|v| v / length * 0.5 + 0.5);
                    }
                } else if role.color {
                    color = color.map(to_srgb);
                }
                let byte = |v: f32| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                out.extend([byte(color[0]), byte(color[1]), byte(color[2]), byte(sum[3])]);
            }
        }
        out
    });
    RgbaImage::from_raw(to_width as u32, to_height as u32, pixels).unwrap_or_default()
}

/// For each target cell, the source cells it covers and their share of it.
fn shares(from: usize, to: usize) -> Vec<Vec<(usize, f32)>> {
    let step = from as f64 / to as f64;
    (0..to)
        .map(|cell| {
            let (start, end) = (cell as f64 * step, (cell + 1) as f64 * step);
            let last = (end.ceil() as usize).min(from);
            (start as usize..last)
                .map(|source| {
                    let covered = end.min(source as f64 + 1.0) - start.max(source as f64);
                    (source, (covered / step) as f32)
                })
                .filter(|(_, share)| *share > 0.0)
                .collect()
        })
        .collect()
}

/// A DDS file holding BC7 blocks with all mipmaps.
fn dds_file(image: &RgbaImage, role: Role) -> Result<Vec<u8>> {
    let (width, height) = image.dimensions();
    let levels = width.max(height).ilog2() + 1;
    let settings = texture_compressor::Settings::new(
        texture_compressor::Format::Bc7,
        texture_compressor::Effort::Balanced,
    );
    let mut blocks = Vec::new();
    let mut linear_size = 0;
    for level in 0..levels {
        let size = |full: u32| (full >> level).max(1);
        let small;
        let pixels = if level == 0 {
            image
        } else {
            small = shrink(image, size(width), size(height), role);
            &small
        };
        let (w, h) = pixels.dimensions();
        let view = texture_compressor::ImageView::rgba8(pixels.as_raw(), w, h, w as usize * 4)
            .map_err(|error| fail!("BC7: {error}"))?;
        let encoded = texture_compressor::encode_parallel(view, &settings)
            .map_err(|error| fail!("BC7: {error}"))?;
        if level == 0 {
            linear_size = encoded.len() as u32;
        }
        blocks.extend(encoded);
    }
    // DDSD_CAPS | HEIGHT | WIDTH | PIXELFORMAT | MIPMAPCOUNT | LINEARSIZE
    let flags = 0x1 | 0x2 | 0x4 | 0x1000 | 0x2_0000 | 0x8_0000;
    // DDSCAPS_COMPLEX | TEXTURE | MIPMAP
    let caps = 0x8 | 0x1000 | 0x40_0000;
    let dxgi = if role.color { 99 } else { 98 };
    let mut words: Vec<u32> = vec![124, flags, height, width, linear_size, 1, levels];
    words.extend([0; 11]);
    words.extend([32, 0x4, u32::from_le_bytes(*b"DX10"), 0, 0, 0, 0, 0]);
    words.extend([caps, 0, 0, 0, 0]);
    // DXGI format, 2D, no flags, one layer, alpha mode unknown.
    words.extend([dxgi, 3, 0, 1, 0]);
    let mut file = b"DDS ".to_vec();
    file.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    file.extend(blocks);
    Ok(file)
}

/// Which way the green channel of the normal maps in the input points.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum NormalMaps {
    /// glTF says up. For other formats, file names and the pictures decide,
    /// and the report says what was turned and what is unclear.
    #[default]
    Auto,
    /// Up, as in OpenGL, Blender, Maya, Unity and Godot.
    Opengl,
    /// Down, as in DirectX, Unreal and 3ds Max: all of them are turned.
    Directx,
}

/// Tells where the green channel of a normal map points: towards 1 when it
/// points down in the picture (DirectX), towards -1 when it points up (OpenGL
/// and glTF), around 0 when the picture does not tell, and gives nothing for a
/// flat one. On a bumpy surface the change of x along y equals the change of y
/// along x, or its opposite.
fn green_down(picture: &image::RgbImage) -> Option<f64> {
    let mut range = [[255u8, 0]; 2];
    for pixel in picture.pixels() {
        for (range, value) in range.iter_mut().zip(pixel.0) {
            *range = [range[0].min(value), range[1].max(value)];
        }
    }
    // Compression moves the values of a flat map a little.
    if range.iter().all(|[low, high]| high - low <= 4) {
        return None;
    }
    // Grain and compression hide the bumps; averages over a few pixels show
    // them. Measured on 129 maps published in both directions.
    let step = (picture.width().min(picture.height()) / 256).max(1);
    let (width, height) = (picture.width() / step, picture.height() / step);
    if width < 3 || height < 3 {
        return Some(0.0);
    }
    let mut small = vec![[0.0f64; 2]; width as usize * height as usize];
    for (x, y, pixel) in picture.enumerate_pixels() {
        let (x, y) = (x / step, y / step);
        if x < width && y < height {
            let sum = &mut small[y as usize * width as usize + x as usize];
            sum[0] += f64::from(pixel.0[0]);
            sum[1] += f64::from(pixel.0[1]);
        }
    }
    let at = |x: u32, y: u32, c: usize| small[y as usize * width as usize + x as usize][c];
    let (mut both, mut xs, mut ys) = (0.0, 0.0, 0.0);
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let a = at(x, y + 1, 0) - at(x, y - 1, 0);
            let b = at(x + 1, y, 1) - at(x - 1, y, 1);
            both += a * b;
            xs += a * a;
            ys += b * b;
        }
    }
    Some(if xs > 0.0 && ys > 0.0 {
        both / (xs * ys).sqrt()
    } else {
        0.0
    })
}

/// What the name of a normal map says about its direction: true for down.
/// Libraries publish both, as in `wall_nor_gl` and `Wall_NormalDX`.
fn named_direction(name: &str) -> Option<bool> {
    let name = name.to_lowercase();
    let says = |long: &str, short: &str| {
        name.contains(long)
            || name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| {
                    word.strip_suffix(short).is_some_and(|rest| {
                        matches!(rest, "" | "n" | "nor" | "norm" | "normal" | "normals")
                    })
                })
    };
    match (says("opengl", "gl"), says("directx", "dx")) {
        (true, false) => Some(false),
        (false, true) => Some(true),
        _ => None,
    }
}

/// Marks a normal map that was made here from heights and points the right way.
pub fn mark_made(image: &mut Image) {
    image.extras = Some(json!(MADE));
}

const MADE: &str = "meshcook made this normal map";

/// Turns normal maps made for DirectX the way glTF wants them. `known` says
/// whether the format of the input promises that they already are. Returns
/// remarks about what was done and what is unclear.
pub fn turn_normal_maps(asset: &mut Asset, maps: NormalMaps, known: bool) -> Result<Vec<String>> {
    /// Above this no map of the measured ones was judged wrongly.
    const CLEAR: f64 = 0.2;
    let mut made = BTreeSet::new();
    for (index, image) in asset.document.images.iter_mut().enumerate() {
        if image.extras.as_ref().is_some_and(|extras| extras == MADE) {
            image.extras = None;
            made.insert(index);
        }
    }
    if maps == NormalMaps::Opengl || (known && maps == NormalMaps::Auto) {
        return Ok(Vec::new());
    }
    let mut judged = Vec::new();
    let roles = roles(&asset.document);
    for (image, _) in roles.iter().filter(|(_, role)| role.normal) {
        if made.contains(image) {
            continue;
        }
        let index = Index::<Image>::new(*image as u32);
        let down = if maps == NormalMaps::Directx {
            1.0
        } else {
            let image = asset.document.get(index)?;
            let names = [image.name.as_deref(), image.uri.as_deref()];
            match names.into_iter().flatten().find_map(named_direction) {
                Some(down) => f64::from(u8::from(down)) * 2.0 - 1.0,
                None => match decode(&asset.image_bytes(index)?) {
                    Ok(picture) => match green_down(&picture.to_rgb8()) {
                        Some(direction) => direction,
                        None => continue,
                    },
                    Err(_) => continue,
                },
            }
        };
        judged.push((index, down));
    }
    let down = judged.iter().filter(|map| map.1 > CLEAR).count();
    let up = judged.iter().filter(|map| map.1 < -CLEAR).count();
    let (mut turned, mut unclear) = (0, 0);
    for (image, direction) in judged {
        // The maps of one model come from one program: unclear ones follow
        // the clear ones when those agree.
        let turn = match direction {
            _ if direction.abs() > CLEAR => direction > 0.0,
            _ => up == 0 && down > 0,
        };
        unclear += usize::from(direction.abs() <= CLEAR && (up == 0) == (down == 0));
        if !turn {
            continue;
        }
        let bytes = asset.image_bytes(image)?.into_owned();
        let Ok(picture) = decode(&bytes) else {
            continue;
        };
        let extension = alternate(gltf_kit::sniff_image(&bytes).unwrap_or_default());
        if let Some(extension) = extension {
            // The other picture of the texture is turned as well.
            if !drop_alternate(&mut asset.document, image, extension) {
                continue;
            }
        }
        let mut picture = picture.to_rgb8();
        for pixel in picture.pixels_mut() {
            pixel.0[1] = 255 - pixel.0[1];
        }
        asset.set_image(image, "image/png", &png(&picture.into())?)?;
        if let Some(extension) = extension {
            use_as_source(&mut asset.document, image, extension);
        }
        turned += 1;
    }
    let mut notes = Vec::new();
    let mixed = roles.values().filter(|role| role.mixed_normal).count();
    if mixed > 0 && maps == NormalMaps::Directx {
        notes.push(format!(
            "{mixed} normal maps were not turned, as their pictures also hold something else"
        ));
    }
    if turned > 0 && maps == NormalMaps::Auto {
        notes.push(format!(
            "{turned} normal maps were made for DirectX; their green channel was turned for glTF \
             (--normal-maps opengl keeps them)"
        ));
    }
    if unclear > 0 {
        notes.push(format!(
            "{unclear} normal maps do not show which way they point and were taken as OpenGL; if \
             bumps look like dents, use --normal-maps directx"
        ));
    }
    Ok(notes)
}

/// Pixels of all layers of a texture together: 64 layers of 4096 x 4096.
const MOST_PAINTED: u64 = 1 << 30;

/// One picture of a layered texture, with how it covers those below.
pub struct Layer<'a> {
    /// The picture as a file.
    pub image: Cow<'a, [u8]>,
    /// The number `ufbx` gives the blend mode.
    pub mode: i64,
    /// How much of it shows, 0 to 1.
    pub alpha: f32,
}

/// Paints layers over each other, the first at the bottom, at the size of the
/// largest. Mixes the stored values, as paint programs do. `None` when a mode
/// is not one of those that work on each channel, or there is too much to
/// paint. Only two pictures are in memory at once.
pub fn flatten(layers: &[Layer]) -> Result<Option<Vec<u8>>> {
    let Some((bottom, others)) = layers.split_first() else {
        return Ok(None);
    };
    if others.iter().any(|layer| blend(layer.mode).is_none()) {
        return Ok(None);
    }
    let (mut width, mut height) = (0, 0);
    for layer in layers {
        let size = match dimensions(&layer.image) {
            Some(size) => size,
            None => decode(&layer.image)?.into_rgba8().dimensions(),
        };
        (width, height) = (width.max(size.0), height.max(size.1));
    }
    check_size(width, height)?;
    if u64::from(width) * u64::from(height) * layers.len() as u64 > MOST_PAINTED {
        return Ok(None);
    }
    let fit = |layer: &Layer| -> Result<RgbaImage> {
        let picture = decode(&layer.image)?.into_rgba8();
        Ok(if picture.dimensions() == (width, height) {
            picture
        } else {
            image::imageops::resize(
                &picture,
                width,
                height,
                image::imageops::FilterType::Triangle,
            )
        })
    };
    let mut result = fit(bottom)?;
    for layer in others {
        let Some(mix) = blend(layer.mode) else {
            return Ok(None);
        };
        let alpha = layer.alpha.clamp(0.0, 1.0);
        for (under, over) in result.pixels_mut().zip(fit(layer)?.pixels()) {
            let share = alpha * f32::from(over[3]) / 255.0;
            for channel in 0..3 {
                let [a, b] = [over[channel], under[channel]].map(|v| f32::from(v) / 255.0);
                let mixed = b + (mix(a, b).clamp(0.0, 1.0) - b) * share;
                under[channel] = (mixed * 255.0).round() as u8;
            }
            let below = f32::from(under[3]);
            under[3] = (below + (255.0 - below) * share).round() as u8;
        }
    }
    png(&result.into()).map(Some)
}

/// The colour a layer `a` gives over `b`, per channel.
fn blend(mode: i64) -> Option<fn(f32, f32) -> f32> {
    fn burn(a: f32, b: f32) -> f32 {
        if a > 0.0 {
            1.0 - ((1.0 - b) / a).min(1.0)
        } else {
            0.0
        }
    }
    fn dodge(a: f32, b: f32) -> f32 {
        if a < 1.0 {
            b / (1.0 - a)
        } else {
            f32::from(u8::from(b > 0.0))
        }
    }
    fn hard(a: f32, b: f32) -> f32 {
        if a <= 0.5 {
            2.0 * a * b
        } else {
            1.0 - 2.0 * (1.0 - a) * (1.0 - b)
        }
    }
    Some(match mode {
        // Translucent, over and replace: the picture covers what is below.
        0 | 4 | 5 => |a, _| a,
        1 | 14 => |a, b| a + b,
        2 => |a, b| a * b,
        3 => |a, b| 2.0 * a * b,
        7 => f32::min,
        8 => burn,
        9 => |a, b| a + b - 1.0,
        11 => f32::max,
        12 => |a, b| 1.0 - (1.0 - a) * (1.0 - b),
        13 => dodge,
        16 => |a, b| {
            if a <= 0.5 {
                b - (1.0 - 2.0 * a) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * a - 1.0) * (d - b)
            }
        },
        17 => hard,
        18 => |a, b| {
            if a <= 0.5 {
                burn(2.0 * a, b)
            } else {
                dodge(2.0 * a - 1.0, b)
            }
        },
        19 => |a, b| b + 2.0 * a - 1.0,
        20 => |a, b| {
            if a <= 0.5 {
                b.min(2.0 * a)
            } else {
                b.max(2.0 * a - 1.0)
            }
        },
        21 => |a, b| f32::from(u8::from(a + b >= 1.0)),
        22 => |a, b| (a - b).abs(),
        23 => |a, b| a + b - 2.0 * a * b,
        24 => |a, b| b - a,
        25 => |a, b| if a > 0.0 { b / a } else { 1.0 },
        30 => |a, b| hard(b, a),
        _ => return None,
    })
}

/// The depth of a height map when nothing says it, for [`heights_to_normals`]:
/// slopes of 45 degrees where the brightness changes by a quarter within a
/// hundredth of the picture.
pub const BUMP_DEPTH: f32 = 0.04;

/// Turns a picture of heights into a normal map. `depth` is the difference
/// between black and white, in widths of the picture.
pub fn heights_to_normals(bytes: &[u8], depth: f32) -> Result<Vec<u8>> {
    let heights = decode(bytes)?.to_luma32f();
    let (width, height) = heights.dimensions();
    let at = |x: u32, y: u32| heights.get_pixel(x % width, y % height).0[0];
    // Slopes over the pixel on either side; pictures mostly repeat.
    let scale = depth * width as f32 / 2.0;
    let normals = image::RgbImage::from_fn(width, height, |x, y| {
        let along = at(x + 1, y) - at(x + width - 1, y);
        let down = at(x, y + 1) - at(x, y + height - 1);
        // Rows count downwards, green points up.
        let normal = glam::Vec3::new(-along * scale, down * scale, 1.0).normalize();
        image::Rgb(normal.to_array().map(|v| ((v + 1.0) * 127.5).round() as u8))
    });
    png(&normals.into())
}

/// Resizes and converts the textures of an asset. Returns remarks about
/// textures that were left as they are.
pub fn process(
    asset: &mut Asset,
    max_size: Option<u32>,
    format: TextureFormat,
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    if max_size == Some(0) {
        return Err(fail!("textures need at least one pixel"));
    }
    if max_size.is_none() && format == TextureFormat::Keep {
        return Ok(notes);
    }
    let roles = roles(&asset.document);
    let mut basis_pictures = ktx::Queue::default();
    for image in 0..asset.document.images.len() {
        // Unused images disappear when the file is pruned.
        let Some(role) = roles.get(&image).copied() else {
            continue;
        };
        let index = Index::<Image>::new(image as u32);
        let name = asset.document.images[image]
            .name
            .clone()
            .unwrap_or_else(|| format!("image {image}"));
        let bytes = match asset.image_bytes(index) {
            Ok(bytes) => bytes.into_owned(),
            Err(error) => {
                notes.push(format!("{name} was left as it is: {error}"));
                continue;
            }
        };
        let mime = gltf_kit::sniff_image(&bytes).unwrap_or("unknown");
        let small = max_size.is_none_or(|limit| {
            let size = gltf_kit::image_size(&bytes);
            size.is_some_and(|(width, height)| width.max(height) <= limit)
        });
        if mime == "image/ktx2"
            && small
            && matches!(format, TextureFormat::Keep | TextureFormat::Ktx2)
        {
            continue;
        }
        let alternate = match mime {
            "image/avif" => Some("EXT_texture_avif"),
            "image/vnd-ms.dds" => Some("MSFT_texture_dds"),
            _ => None,
        };
        if let Some(extension) = alternate {
            let kept = format == TextureFormat::Keep
                || format == TextureFormat::Dds && mime == "image/vnd-ms.dds";
            if kept && small {
                continue;
            }
            // Where a texture also has a picture every program reads, that one
            // is converted and this one would no longer match it.
            if !drop_alternate(&mut asset.document, index, extension) {
                continue;
            }
        }
        let picture = match decode(&bytes) {
            Ok(picture) => picture,
            Err(error) => {
                notes.push(format!("{name} was left as it is: {error}"));
                continue;
            }
        };
        let (width, height) = (picture.width(), picture.height());
        let largest = width.max(height);
        let limit = max_size.unwrap_or(largest);
        let resized = largest > limit;
        if alternate.is_some() && format == TextureFormat::Keep && !resized {
            continue;
        }
        let picture = if resized {
            let size = |side: u32| {
                (u64::from(side) * u64::from(limit)).div_ceil(u64::from(largest)) as u32
            };
            let opaque = !picture.color().has_alpha();
            let small = shrink(&picture.to_rgba8(), size(width), size(height), role);
            let small = DynamicImage::ImageRgba8(small);
            if opaque {
                DynamicImage::ImageRgb8(small.to_rgb8())
            } else {
                small
            }
        } else {
            picture
        };
        let basis = match format {
            TextureFormat::Ktx2 => true,
            TextureFormat::Keep => mime == "image/ktx2",
            _ => false,
        };
        if basis {
            let mut rgba = picture.to_rgba8();
            let (w, h) = rgba.dimensions();
            let whole = (ktx::whole_blocks(w), ktx::whole_blocks(h));
            if whole != (w, h) {
                rgba = shrink(&rgba, whole.0, whole.1, role);
            }
            basis_pictures.push(asset, index, rgba, role)?;
            continue;
        }
        // The format every program reads.
        let common = match (format, mime) {
            (TextureFormat::Jpeg, _) if role.color && !role.alpha => "image/jpeg",
            (TextureFormat::Keep, "image/jpeg" | "image/webp") => mime,
            (TextureFormat::Dds, "image/jpeg") => mime,
            _ => "image/png",
        };
        if resized || common != mime {
            let encoded = match common {
                "image/jpeg" => jpeg(&picture)?,
                "image/webp" => {
                    let mut bytes = Cursor::new(Vec::new());
                    let rgba = DynamicImage::ImageRgba8(picture.to_rgba8());
                    rgba.write_to(&mut bytes, ImageFormat::WebP)?;
                    bytes.into_inner()
                }
                _ => png(&picture)?,
            };
            asset.set_image(index, common, &encoded)?;
            if let Some(extension) = self::alternate(mime).filter(|_| common != mime) {
                use_as_source(&mut asset.document, index, extension);
            }
        }
        if format == TextureFormat::Dds {
            let mut rgba = picture.to_rgba8();
            // BC7 blocks are 4 by 4, and D3D wants whole blocks at the top.
            let whole = |side: u32| if side < 4 { side } else { side / 4 * 4 };
            let (w, h) = rgba.dimensions();
            if (whole(w), whole(h)) != (w, h) {
                rgba = shrink(&rgba, whole(w), whole(h), role);
            }
            let encoded = dds_file(&rgba, role)?;
            add_dds(asset, index, &encoded);
        }
    }
    basis_pictures.finish(asset)?;
    Ok(notes)
}

/// The extension through which a texture has a picture of this kind, when not
/// every program reads it.
fn alternate(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/webp" => "EXT_texture_webp",
        "image/avif" => "EXT_texture_avif",
        "image/vnd-ms.dds" => "MSFT_texture_dds",
        "image/ktx2" => ktx::EXTENSION,
        _ => return None,
    })
}

/// Removes `image` from the textures that have another picture besides it.
/// Tells whether a texture still needs it.
fn drop_alternate(doc: &mut Document, image: Index<Image>, extension: &str) -> bool {
    let mut needed = false;
    let mut remaining = false;
    for texture in &mut doc.textures {
        let source = texture
            .extensions
            .get(extension)
            .and_then(|payload| payload.get("source")?.as_u64());
        if source == Some(u64::from(image.raw())) {
            if texture.source.is_some_and(|other| other != image) {
                texture.extensions.shift_remove(extension);
            } else {
                needed = true;
            }
        }
        needed |= texture.source == Some(image);
        remaining |= texture.extensions.contains_key(extension);
    }
    if !remaining {
        doc.forget_extension(extension);
    }
    needed
}

/// Makes textures that took `image` through an extension use it directly.
fn use_as_source(doc: &mut Document, image: Index<Image>, extension: &str) {
    let mut remaining = false;
    for texture in &mut doc.textures {
        let source = texture
            .extensions
            .get(extension)
            .and_then(|payload| payload.get("source")?.as_u64());
        if source == Some(u64::from(image.raw())) {
            texture.source = Some(image);
            texture.extensions.shift_remove(extension);
        }
        remaining |= texture.extensions.contains_key(extension);
    }
    if !remaining {
        doc.forget_extension(extension);
    }
}

fn add_dds(asset: &mut Asset, original: Index<Image>, encoded: &[u8]) {
    let view = asset.add_view(encoded, None, None);
    let name = asset.document[original].name.clone();
    let image = asset.document.push(Image {
        name,
        mime_type: Some("image/vnd-ms.dds".into()),
        buffer_view: Some(view),
        ..Image::default()
    });
    let uses = |texture: &Texture| texture.source == Some(original);
    for texture in asset.document.textures.iter_mut().filter(|t| uses(t)) {
        texture
            .extensions
            .insert("MSFT_texture_dds".into(), json!({ "source": image }));
    }
    asset.document.use_extension("MSFT_texture_dds", false);
}

/// Packs separate roughness and metalness pictures into the green and blue
/// channels of one, as glTF stores them.
pub fn pack_roughness_metalness(
    roughness: Option<&[u8]>,
    glossiness: bool,
    metalness: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let read = |bytes: Option<&[u8]>| -> Result<Option<image::GrayImage>> {
        bytes.map(|bytes| Ok(decode(bytes)?.to_luma8())).transpose()
    };
    let (roughness, metalness) = (read(roughness)?, read(metalness)?);
    let size = |side: fn(&image::GrayImage) -> u32| {
        let of = |picture: &Option<image::GrayImage>| picture.as_ref().map_or(1, side);
        of(&roughness).max(of(&metalness))
    };
    let (width, height) = (size(|p| p.width()), size(|p| p.height()));
    if u64::from(width) * u64::from(height) > 1 << 28 {
        return Err(fail!("{width} x {height} pixels are too many"));
    }
    let at = |picture: &Option<image::GrayImage>, x: u32, y: u32| {
        picture.as_ref().map_or(255, |p| {
            let scale = |v: u32, full: u32, own: u32| {
                (u64::from(v) * u64::from(own) / u64::from(full)) as u32
            };
            p.get_pixel(scale(x, width, p.width()), scale(y, height, p.height()))[0]
        })
    };
    let packed = image::RgbImage::from_fn(width, height, |x, y| {
        let rough = at(&roughness, x, y);
        // Without a picture the factor of the material counts alone.
        let rough = match glossiness && roughness.is_some() {
            true => 255 - rough,
            false => rough,
        };
        image::Rgb([255, rough, at(&metalness, x, y)])
    });
    png(&DynamicImage::ImageRgb8(packed))
}

/// Writes an opacity picture into the alpha channel of a colour picture, or
/// of a white one without `color`. Also tells whether the result is only
/// fully clear or fully opaque.
pub fn add_opacity(color: Option<&[u8]>, opacity: &[u8]) -> Result<(Vec<u8>, bool)> {
    let picture = decode(opacity)?;
    let mut color = match color {
        Some(color) => decode(color)?.to_rgba8(),
        None => {
            let white = image::Rgba([255; 4]);
            RgbaImage::from_pixel(picture.width(), picture.height(), white)
        }
    };
    // Some exporters link the alpha of the picture, others its brightness.
    let from_alpha =
        picture.color().has_alpha() && picture.to_rgba8().pixels().any(|pixel| pixel[3] < 255);
    let opacity = if from_alpha {
        let rgba = picture.to_rgba8();
        image::GrayImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            image::Luma([rgba.get_pixel(x, y)[3]])
        })
    } else {
        picture.to_luma8()
    };
    let (width, height) = color.dimensions();
    let mut between = 0u64;
    for (x, y, pixel) in color.enumerate_pixels_mut() {
        let scale =
            |v: u32, full: u32, own: u32| (u64::from(v) * u64::from(own) / u64::from(full)) as u32;
        let alpha = opacity.get_pixel(
            scale(x, width, opacity.width()),
            scale(y, height, opacity.height()),
        )[0];
        between += u64::from((16..240).contains(&alpha));
        pixel[3] = alpha;
    }
    let cut = between * 20 < u64::from(width) * u64::from(height);
    Ok((png(&DynamicImage::ImageRgba8(color))?, cut))
}

/// Whether a picture in a bump slot is really a normal map: mostly blue,
/// with red and green around the middle.
pub fn looks_like_normals(bytes: &[u8]) -> bool {
    let Ok(picture) = decode(bytes) else {
        return false;
    };
    let small = shrink(
        &picture.to_rgba8(),
        picture.width().min(16),
        picture.height().min(16),
        Role {
            color: false,
            normal: false,
            mixed_normal: false,
            alpha: false,
        },
    );
    let count = small.pixels().len() as f32;
    let mean = |c: usize| small.pixels().map(|p| f32::from(p[c])).sum::<f32>() / count;
    let near = |value: f32| (96.0..160.0).contains(&value);
    near(mean(0)) && near(mean(1)) && mean(2) > 180.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: Role = Role {
        color: false,
        normal: false,
        mixed_normal: false,
        alpha: false,
    };

    fn checker(a: [u8; 4], b: [u8; 4]) -> RgbaImage {
        RgbaImage::from_fn(8, 8, |x, y| {
            image::Rgba(if (x + y) % 2 == 0 { a } else { b })
        })
    }

    #[test]
    fn an_avif_picture_tells_its_size() {
        let avif = include_bytes!("../tests/data/small.avif");
        let picture = decode(avif).unwrap();
        let size = (picture.width(), picture.height());
        assert_eq!(dimensions(avif), Some(size));
        assert_eq!(dimensions(&avif[..40]), None);
    }

    #[test]
    fn too_many_large_layers_are_not_painted() {
        let small = png(&checker([255; 4], [0; 4]).into()).unwrap();
        // Says that it has 16384 x 16384 pixels, and holds only a few.
        let mut large = small.clone();
        for start in [16, 20] {
            large[start..start + 4].copy_from_slice(&16384u32.to_be_bytes());
        }
        let layers = |image: &[u8], count: usize| -> Vec<Layer<'static>> {
            let layer = || Layer {
                image: image.to_vec().into(),
                mode: 0,
                alpha: 1.0,
            };
            (0..count).map(|_| layer()).collect()
        };
        assert!(flatten(&layers(&small, 5)).unwrap().is_some());
        assert!(flatten(&layers(&large, 5)).unwrap().is_none());
    }

    #[test]
    fn shrinking_averages_light_not_numbers() {
        let picture = checker([255, 255, 255, 255], [0, 0, 0, 255]);
        let color = shrink(
            &picture,
            4,
            4,
            Role {
                color: true,
                ..DATA
            },
        );
        // Half the light is 188 in sRGB; averaging the numbers gives 128.
        assert_eq!(color.get_pixel(1, 1).0, [188, 188, 188, 255]);
        assert_eq!(
            shrink(&picture, 4, 4, DATA).get_pixel(1, 1).0,
            [128, 128, 128, 255]
        );
    }

    #[test]
    fn the_direction_of_normal_maps_is_seen() {
        let bumps = |sign: f32| {
            image::RgbImage::from_fn(64, 64, |x, y| {
                let slope = |along: u32, across: u32| {
                    (along as f32 * 0.4).cos() * (across as f32 * 0.4).sin() * 0.5
                };
                // Height is sin(x) sin(y); green points against its slope.
                let (a, b) = (-slope(x, y), sign * slope(y, x));
                let z = (1.0 - a * a - b * b).sqrt();
                image::Rgb([a, b, z].map(|v| ((v + 1.0) * 127.5).round() as u8))
            })
        };
        // Rows count downwards: up is where the row gets smaller.
        assert!(green_down(&bumps(1.0)).unwrap() < -0.9);
        assert!(green_down(&bumps(-1.0)).unwrap() > 0.9);
        assert_eq!(green_down(&image::RgbImage::new(64, 64)), None);
        let rows = image::RgbImage::from_fn(64, 64, |_, y| image::Rgb([128, y as u8 * 4, 200]));
        assert_eq!(green_down(&rows), Some(0.0));
    }

    #[test]
    fn names_tell_the_direction() {
        for (name, down) in [
            ("brick_wall_nor_gl_1k.jpg", Some(false)),
            ("Bricks012_1K-JPG_NormalDX.jpg", Some(true)),
            ("chair_Normal_DirectX.png", Some(true)),
            ("chair_Normal_OpenGL.png", Some(false)),
            ("mudguard_angle.png", None),
            ("normal.png", None),
        ] {
            assert_eq!(named_direction(name), down, "{name}");
        }
    }

    #[test]
    fn layers_cover_what_is_below() {
        let plain = |color: [u8; 4], size: u32| {
            DynamicImage::from(RgbaImage::from_pixel(size, size, image::Rgba(color)))
        };
        let layer = |picture: DynamicImage, mode, alpha| Layer {
            image: png(&picture).unwrap().into(),
            mode,
            alpha,
        };
        let of = |layers: &[Layer]| {
            let picture = decode(&flatten(layers).unwrap().unwrap()).unwrap();
            assert_eq!((picture.width(), picture.height()), (4, 4));
            picture.to_rgba8().get_pixel(1, 2).0
        };
        let bottom = || layer(plain([200, 100, 50, 255], 4), 0, 1.0);
        // Multiplied, then a half clear red over it at half strength.
        assert_eq!(
            of(&[bottom(), layer(plain([128, 128, 128, 255], 2), 2, 1.0)]),
            [100, 50, 25, 255]
        );
        assert_eq!(
            of(&[bottom(), layer(plain([255, 0, 0, 128], 4), 4, 0.5)]),
            [214, 75, 37, 255]
        );
        let hue = [bottom(), layer(plain([1, 2, 3, 255], 4), 26, 1.0)];
        assert!(flatten(&hue).unwrap().is_none());
    }

    #[test]
    fn heights_become_slopes() {
        // A ridge along the picture: brightest at row 16.
        let ridge = image::GrayImage::from_fn(32, 32, |_, y| {
            image::Luma([255 - 15 * y.abs_diff(16) as u8])
        });
        let map = heights_to_normals(&png(&ridge.into()).unwrap(), 0.05).unwrap();
        let map = decode(&map).unwrap().to_rgb8();
        // Above the ridge the surface faces up, below it down.
        let green = |y: u32| map.get_pixel(5, y).0[1];
        // 15 of 255 per pixel, at 32 pixels and a depth of 0.05: a slope of 0.094.
        assert!(green(8).abs_diff(139) < 2 && green(24).abs_diff(116) < 2);
        assert_eq!(map.get_pixel(5, 16).0, [128, 128, 255]);
    }

    #[test]
    fn two_channel_normal_maps_are_read() {
        let normal = |x: u32, y: u32| {
            let (a, b) = (x as f32 / 9.0 - 0.7, 0.5 - y as f32 / 12.0);
            [a, b, (1.0 - a * a - b * b).sqrt()].map(|v| ((v + 1.0) * 127.5).round() as u8)
        };
        let (width, height) = (10, 6);
        let pixels: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| [normal(x, y)[0], normal(x, y)[1]]))
            .collect();
        let view = texture_compressor::ImageView::rg8(&pixels, width, height, 20).unwrap();
        let settings = texture_compressor::Settings::new(
            texture_compressor::Format::Bc5,
            texture_compressor::Effort::Quality,
        );
        let blocks = texture_compressor::encode_parallel(view, &settings).unwrap();
        let mut file = vec![0; 128];
        file[..4].copy_from_slice(b"DDS ");
        file[12] = height as u8;
        file[16] = width as u8;
        file[84..88].copy_from_slice(b"ATI2");
        file.extend(blocks);
        let picture = decode(&file).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (width, height));
        for (x, y, pixel) in picture.enumerate_pixels() {
            for (found, wanted) in pixel.0.iter().zip(normal(x, y)) {
                assert!(found.abs_diff(wanted) < 12, "{x} {y}: {pixel:?} {wanted}");
            }
        }
        file.truncate(150);
        assert!(decode(&file).is_err());
    }

    #[test]
    fn hidden_colour_does_not_bleed_through_alpha() {
        let picture = checker([200, 0, 0, 255], [0, 255, 0, 0]);
        let role = Role {
            alpha: true,
            ..DATA
        };
        assert_eq!(
            shrink(&picture, 4, 4, role).get_pixel(0, 0).0,
            [200, 0, 0, 128]
        );
    }

    #[test]
    fn shrunk_normals_have_unit_length() {
        let picture = checker([255, 128, 128, 255], [128, 255, 128, 255]);
        let role = Role {
            normal: true,
            ..DATA
        };
        let pixel = shrink(&picture, 1, 1, role).get_pixel(0, 0).0;
        let length: f32 = pixel[..3]
            .iter()
            .map(|v| (f32::from(*v) / 127.5 - 1.0).powi(2))
            .sum::<f32>()
            .sqrt();
        assert!((length - 1.0).abs() < 0.02);
    }

    #[test]
    fn metalness_alone_leaves_the_roughness_to_the_material() {
        let metal = png(&RgbaImage::from_pixel(2, 2, image::Rgba([90, 90, 90, 255])).into());
        let packed = pack_roughness_metalness(None, true, Some(&metal.unwrap())).unwrap();
        let pixel = decode(&packed).unwrap().to_rgb8().get_pixel(0, 0).0;
        assert_eq!((pixel[1], pixel[2]), (255, 90));
    }

    #[test]
    fn huge_pictures_are_refused() {
        // The header of a grey TGA file, 20000 pixels wide and high.
        let mut file = [0; 18];
        (file[2], file[16]) = (3, 8);
        file[12..16].copy_from_slice(&[0x20, 0x4e, 0x20, 0x4e]);
        let error = decode(&file).unwrap_err().to_string();
        assert!(error.contains("20000 x 20000"), "{error}");
    }
}
