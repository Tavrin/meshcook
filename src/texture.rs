//! Reading, resizing and encoding textures.

use std::collections::BTreeMap;
use std::io::Cursor;

use clap::ValueEnum;
use gltf_kit::{Asset, Document, Image, Index, Texture};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, RgbaImage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{fail, Result};
use crate::ktx;
use crate::surface::parallel_chunks;

/// The file format of textures in the output.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum TextureFormat {
    /// As they are; resized ones keep their format.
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
    /// Tangent-space normals.
    pub normal: bool,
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
                let role = roles.entry(image.get()).or_insert(Role {
                    color,
                    normal: true,
                    alpha: false,
                });
                role.color |= color;
                role.normal &= name.to_lowercase().contains("normal");
                role.alpha |= packed || (base && blended);
            }
        });
    }
    roles
}

/// Refuses pictures that would take gigabytes; a blank one is a tiny file.
fn check_size(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 1 << 28 {
        return Err(fail!(
            "a picture of {width} x {height} pixels is not supported"
        ));
    }
    Ok(())
}

/// Decodes any supported picture, refusing absurd sizes.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    if gltf_kit::sniff_image(bytes) == Some("image/ktx2") {
        return ktx::decode(bytes);
    }
    if let Some(image) = decode_channels(bytes)? {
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

/// Decodes DDS files with one or two channels (BC4 and BC5), which games use
/// for normal maps and the `image` crate does not read. Two channels are the
/// x and y of a normal; its z follows from them.
fn decode_channels(bytes: &[u8]) -> Result<Option<DynamicImage>> {
    let word = |offset: usize| {
        let bytes = bytes.get(offset..offset + 4)?;
        bytes.first_chunk::<4>().map(|b| u32::from_le_bytes(*b))
    };
    if !bytes.starts_with(b"DDS ") {
        return Ok(None);
    }
    let code = word(84).unwrap_or(0).to_le_bytes();
    let (channels, start) = match (&code, word(128)) {
        (b"ATI1" | b"BC4U", _) => (1, 128),
        (b"ATI2" | b"BC5U", _) => (2, 128),
        // The unsigned variants of the DXGI formats.
        (b"DX10", Some(79 | 80)) => (1, 148),
        (b"DX10", Some(82 | 83)) => (2, 148),
        _ => return Ok(None),
    };
    let (Some(height), Some(width)) = (word(12), word(16)) else {
        return Err(fail!("the DDS file is cut off"));
    };
    check_size(width, height)?;
    let columns = width.div_ceil(4) as usize;
    let size = columns * height.div_ceil(4) as usize * channels * 8;
    let Some(blocks) = bytes.get(start..).and_then(|data| data.get(..size)) else {
        return Err(fail!("the DDS file is cut off"));
    };
    let value = |x: u32, y: u32, channel: usize| {
        let block = (y / 4) as usize * columns + (x / 4) as usize;
        let data = &blocks[(block * channels + channel) * 8..][..8];
        let (a, b) = (u32::from(data[0]), u32::from(data[1]));
        let bits = data[2..]
            .iter()
            .rev()
            .fold(0, |bits, byte| bits << 8 | u64::from(*byte));
        let code = (bits >> ((y % 4 * 4 + x % 4) * 3)) as u32 & 7;
        let mix = |step: u32, steps: u32| ((steps - step) * a + step * b + steps / 2) / steps;
        (match (code, a > b) {
            (0, _) => a,
            (1, _) => b,
            (_, true) => mix(code - 1, 7),
            (6, _) => 0,
            (7, _) => 255,
            (_, false) => mix(code - 1, 5),
        }) as u8
    };
    Ok(Some(if channels == 1 {
        image::GrayImage::from_fn(width, height, |x, y| image::Luma([value(x, y, 0)])).into()
    } else {
        image::RgbImage::from_fn(width, height, |x, y| {
            let normal = [value(x, y, 0), value(x, y, 1)];
            let [a, b] = normal.map(|v| f32::from(v) / 127.5 - 1.0);
            let z = (1.0 - a * a - b * b).max(0.0).sqrt();
            image::Rgb([normal[0], normal[1], ((z + 1.0) * 127.5).round() as u8])
        })
        .into()
    }))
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

fn to_linear(value: u8) -> f32 {
    let v = f32::from(value) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(value: f32) -> f32 {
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
fn dds(image: &RgbaImage, role: Role) -> Result<Vec<u8>> {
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

/// Tells where the green channel of a normal map points: towards 1 when it
/// points down in the picture (DirectX), towards -1 when it points up (OpenGL
/// and glTF), around 0 when the picture does not tell. On a bumpy surface the
/// change of x along y equals the change of y along x, or its opposite.
fn green_down(picture: &image::RgbImage) -> f64 {
    let (width, height) = picture.dimensions();
    if width < 3 || height < 3 {
        return 0.0;
    }
    let at = |x: u32, y: u32, channel: usize| f64::from(picture.get_pixel(x, y).0[channel]);
    // A quarter million samples are plenty.
    let step = (u64::from(width) * u64::from(height)).div_ceil(1 << 18) as usize;
    let (mut both, mut xs, mut ys) = (0.0, 0.0, 0.0);
    for y in (1..height - 1).step_by(step) {
        for x in 1..width - 1 {
            let a = at(x, y + 1, 0) - at(x, y - 1, 0);
            let b = at(x + 1, y, 1) - at(x - 1, y, 1);
            both += a * b;
            xs += a * a;
            ys += b * b;
        }
    }
    if xs > 0.0 && ys > 0.0 {
        both / (xs * ys).sqrt()
    } else {
        0.0
    }
}

/// Turns normal maps made for DirectX the way glTF wants them. For formats
/// that do not say which way theirs point. Returns a remark when it did.
pub fn turn_normal_maps(asset: &mut Asset) -> Result<Option<String>> {
    /// Below this the direction of a single picture is a guess.
    const CLEAR: f64 = 0.2;
    let roles = roles(&asset.document);
    let mut maps = Vec::new();
    for (image, _) in roles.iter().filter(|(_, role)| role.normal) {
        let bytes = asset.image_bytes(Index::new(*image as u32))?;
        let Ok(picture) = decode(&bytes) else {
            continue;
        };
        let picture = picture.to_rgb8();
        maps.push((*image, green_down(&picture), picture));
    }
    let down = maps.iter().filter(|map| map.1 > CLEAR).count();
    let up = maps.iter().filter(|map| map.1 < -CLEAR).count();
    let mut turned = 0;
    for (image, direction, mut picture) in maps {
        // Weak signs count when most clear ones agree.
        if direction > CLEAR || (direction > 0.02 && down > 2 * up) {
            for pixel in picture.pixels_mut() {
                pixel.0[1] = 255 - pixel.0[1];
            }
            let bytes = png(&picture.into())?;
            asset.set_image(Index::new(image as u32), "image/png", &bytes)?;
            turned += 1;
        }
    }
    Ok((turned > 0).then(|| {
        format!(
            "{turned} normal maps looked made for DirectX; their green channel was turned for glTF"
        )
    }))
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
        if matches!(mime, "image/avif" | "image/vnd-ms.dds") {
            notes.push(format!(
                "{name} was left as it is: {mime} cannot be converted"
            ));
            continue;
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
            if common != mime {
                for (kind, extension) in [
                    ("image/webp", "EXT_texture_webp"),
                    ("image/ktx2", ktx::EXTENSION),
                ] {
                    if mime == kind {
                        use_as_source(&mut asset.document, index, extension);
                    }
                }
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
            let encoded = dds(&rgba, role)?;
            add_dds(asset, index, &encoded);
        }
    }
    basis_pictures.finish(asset)?;
    Ok(notes)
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
        alpha: false,
    };

    fn checker(a: [u8; 4], b: [u8; 4]) -> RgbaImage {
        RgbaImage::from_fn(8, 8, |x, y| {
            image::Rgba(if (x + y) % 2 == 0 { a } else { b })
        })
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
        assert!(green_down(&bumps(1.0)) < -0.9);
        assert!(green_down(&bumps(-1.0)) > 0.9);
        assert_eq!(green_down(&image::RgbImage::new(64, 64)), 0.0);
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
