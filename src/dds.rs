//! DDS pictures: the format games keep their textures in.

use image::{DynamicImage, GrayImage, RgbImage, RgbaImage};
use texture_compressor::DecodeFormat;

use crate::error::{fail, Result};
use crate::texture::{check_size, to_srgb};

/// How the pixels of a file are stored.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    /// Blocks of 4 by 4 pixels.
    Blocks(DecodeFormat),
    /// The same, with colours that were multiplied with their alpha.
    Premultiplied(DecodeFormat),
    /// BC3 whose red channel is in alpha, as Doom 3 stored normal maps.
    RedInAlpha,
    /// Plain pixels of `bits` each, with a mask for every channel. A channel
    /// without a mask is 0, or opaque for alpha.
    Masks { bits: u32, masks: [u32; 4] },
    /// One mask that means grey, with an optional one for alpha.
    Gray { bits: u32, masks: [u32; 2] },
    /// Two masks: the x and y of a normal.
    Pair { bits: u32, masks: [u32; 2] },
}

/// Reads the largest level of a DDS file, or gives nothing when the bytes are
/// another format. Of a cube, a volume or a list, the first picture is read.
///
/// Two channels become a normal map: they are the x and y of a normal, and its
/// z follows from them. Colours brighter than white are cut off.
pub fn decode(bytes: &[u8]) -> Result<Option<DynamicImage>> {
    let word = |offset: usize| {
        let bytes = bytes.get(offset..)?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*bytes))
    };
    if !bytes.starts_with(b"DDS ") {
        return Ok(None);
    }
    let cut_off = || fail!("the DDS file is cut off");
    let (Some(height), Some(width)) = (word(12), word(16)) else {
        return Err(cut_off());
    };
    check_size(width, height)?;
    let mut format = [0; 7];
    for (index, value) in format.iter_mut().enumerate() {
        *value = word(80 + index * 4).ok_or_else(cut_off)?;
    }
    let (layout, start) = if format[1].to_le_bytes() == *b"DX10" && format[0] & 0x4 != 0 {
        (modern(word(128).ok_or_else(cut_off)?)?, 148)
    } else {
        (legacy(format)?, 128)
    };
    let data = bytes.get(start..).ok_or_else(cut_off)?;
    let (bits, masks, kind) = match layout {
        Layout::Blocks(format) => return blocks(data, format, width, height).map(Some),
        Layout::Premultiplied(format) => {
            let mut pixels = plain(data, format, width, height)?;
            for [color @ .., alpha] in pixels.as_chunks_mut::<4>().0 {
                let alpha = u32::from(*alpha).max(1);
                *color = color.map(|v| (u32::from(v) * 255 / alpha).min(255) as u8);
            }
            return rgba(pixels, width, height).map(Some);
        }
        Layout::RedInAlpha => {
            let mut pixels = plain(data, DecodeFormat::Bc3, width, height)?;
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[0] = pixel[3];
                pixel[3] = 255;
            }
            return rgba(pixels, width, height).map(Some);
        }
        Layout::Masks { bits, masks } => (bits, masks, 4),
        Layout::Gray { bits, masks } => (bits, [masks[0], masks[0], masks[0], masks[1]], 1),
        Layout::Pair { bits, masks } => (bits, [masks[0], masks[1], 0, 0], 2),
    };
    let size = bits as usize / 8;
    if !matches!(size, 1..=4) || bits % 8 != 0 {
        return Err(fail!("DDS files with {bits} bits per pixel cannot be read"));
    }
    let row = width as usize * size;
    // Rows may be filled up to whole words. Other values of the header are
    // often wrong, and it is not known what they mean.
    let padded = row.next_multiple_of(4);
    let says_so = word(8).is_some_and(|flags| flags & 0x8 != 0)
        && word(20).is_some_and(|pitch| pitch as usize == padded);
    let step = if says_so && data.len() >= padded * height as usize {
        padded
    } else {
        row
    };
    if data.len() < step * (height as usize - 1) + row {
        return Err(cut_off());
    }
    let rows = data.chunks(step).take(height as usize);
    let pixels = rows.flat_map(|line| line[..row].chunks_exact(size));
    let pixels = pixels.flat_map(|pixel| {
        let value = pixel
            .iter()
            .rev()
            .fold(0, |all, byte| all << 8 | u32::from(*byte));
        let mut channels = masks.map(|mask| channel(value, mask));
        if masks[3] == 0 {
            channels[3] = 255;
        }
        channels
    });
    let pixels: Vec<u8> = pixels.collect();
    Ok(Some(match kind {
        2 => normals(
            pixels.as_chunks::<4>().0.iter().map(|p| [p[0], p[1]]),
            width,
            height,
        )?,
        1 if masks[3] == 0 => {
            let gray = pixels.iter().step_by(4).copied().collect();
            let gray = GrayImage::from_raw(width, height, gray).ok_or_else(cut_off)?;
            DynamicImage::ImageLuma8(gray)
        }
        _ => rgba(pixels, width, height)?,
    }))
}

/// The value of one channel, stretched to 8 bits.
fn channel(value: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let most = u64::from(mask >> shift);
    let value = u64::from((value & mask) >> shift);
    ((value * 255 + most / 2) / most) as u8
}

/// The formats of the header that Direct3D 10 added.
fn modern(format: u32) -> Result<Layout> {
    use DecodeFormat as F;
    let bytes = |masks| Layout::Masks { bits: 32, masks };
    Ok(match format {
        27..=29 => bytes([0xff, 0xff00, 0xff_0000, 0xff00_0000]),
        87 | 90 | 91 => bytes([0xff_0000, 0xff00, 0xff, 0xff00_0000]),
        88 | 92 | 93 => bytes([0xff_0000, 0xff00, 0xff, 0]),
        48 | 49 => Layout::Pair {
            bits: 16,
            masks: [0xff, 0xff00],
        },
        60 | 61 => Layout::Gray {
            bits: 8,
            masks: [0xff, 0],
        },
        70..=72 => Layout::Blocks(F::Bc1),
        73..=75 => Layout::Blocks(F::Bc2),
        76..=78 => Layout::Blocks(F::Bc3),
        79 | 80 => Layout::Blocks(F::Bc4),
        81 => Layout::Blocks(F::Bc4Snorm),
        82 | 83 => Layout::Blocks(F::Bc5),
        84 => Layout::Blocks(F::Bc5Snorm),
        85 => Layout::Masks {
            bits: 16,
            masks: [0xf800, 0x07e0, 0x001f, 0],
        },
        86 => Layout::Masks {
            bits: 16,
            masks: [0x7c00, 0x03e0, 0x001f, 0x8000],
        },
        94 | 95 => Layout::Blocks(F::Bc6hUf16),
        96 => Layout::Blocks(F::Bc6hSf16),
        97..=99 => Layout::Blocks(F::Bc7),
        115 => Layout::Masks {
            bits: 16,
            masks: [0x0f00, 0x00f0, 0x000f, 0xf000],
        },
        _ => {
            return Err(fail!(
                "DDS files of the DXGI format {format} cannot be read"
            ))
        }
    })
}

/// The formats of the original header: flags, code, bits and four masks.
fn legacy([flags, code, bits, r, g, b, a]: [u32; 7]) -> Result<Layout> {
    use DecodeFormat as F;
    let name = code.to_le_bytes();
    // Some programs forget the flag for the code.
    if flags & 0x4 != 0 || (flags & 0x2_0043 == 0 && code != 0) {
        return Ok(Layout::Blocks(match &name {
            b"DXT1" => F::Bc1,
            b"DXT2" => return Ok(Layout::Premultiplied(F::Bc2)),
            b"DXT3" => F::Bc2,
            b"DXT4" => return Ok(Layout::Premultiplied(F::Bc3)),
            b"DXT5" => F::Bc3,
            b"RXGB" => return Ok(Layout::RedInAlpha),
            b"ATI1" | b"BC4U" => F::Bc4,
            b"BC4S" => F::Bc4Snorm,
            b"ATI2" | b"BC5U" => F::Bc5,
            b"BC5S" => F::Bc5Snorm,
            _ => {
                return Err(if name.iter().all(u8::is_ascii_graphic) {
                    let name = String::from_utf8_lossy(&name).into_owned();
                    fail!("DDS files of the format {name} cannot be read")
                } else {
                    fail!("DDS files of the format {code} cannot be read")
                })
            }
        }));
    }
    let a = if flags & 0x3 != 0 { a } else { 0 };
    if flags & 0x2_0000 != 0 {
        return Ok(Layout::Gray {
            bits,
            masks: [r, a],
        });
    }
    if flags & 0x40 != 0 {
        return Ok(Layout::Masks {
            bits,
            masks: [r, g, b, a],
        });
    }
    Err(fail!("this kind of DDS file cannot be read"))
}

fn plain(data: &[u8], format: DecodeFormat, width: u32, height: u32) -> Result<Vec<u8>> {
    texture_compressor::decode_parallel(data, format, width, height)
        .map_err(|error| fail!("the DDS file cannot be read: {error}"))
}

fn blocks(data: &[u8], format: DecodeFormat, width: u32, height: u32) -> Result<DynamicImage> {
    use DecodeFormat as F;
    if matches!(format, F::Bc6hUf16 | F::Bc6hSf16) {
        let halves = texture_compressor::decode_hdr_parallel(data, format, width, height)
            .map_err(|error| fail!("the DDS file cannot be read: {error}"))?;
        let bytes = halves.into_iter().map(|half| {
            let light = half_to_float(half).clamp(0.0, 1.0);
            (to_srgb(light) * 255.0).round() as u8
        });
        return RgbImage::from_raw(width, height, bytes.collect())
            .map(DynamicImage::ImageRgb8)
            .ok_or_else(|| fail!("the DDS file is incomplete"));
    }
    let mut pixels = plain(data, format, width, height)?;
    if matches!(format, F::Bc4Snorm | F::Bc5Snorm) {
        for value in &mut pixels {
            // -127 to 127 becomes 0 to 255.
            let signed = i32::from(value.cast_signed()) + 127;
            *value = ((signed * 255 + 127) / 254) as u8;
        }
    }
    match format.channels() {
        1 => GrayImage::from_raw(width, height, pixels)
            .map(DynamicImage::ImageLuma8)
            .ok_or_else(|| fail!("the DDS file is incomplete")),
        2 => normals(pixels.as_chunks::<2>().0.iter().copied(), width, height),
        _ => rgba(pixels, width, height),
    }
}

/// A normal map from the x and y of its normals.
fn normals(pairs: impl Iterator<Item = [u8; 2]>, width: u32, height: u32) -> Result<DynamicImage> {
    let pixels = pairs.flat_map(|[x, y]| {
        let [a, b] = [x, y].map(|v| f32::from(v) / 127.5 - 1.0);
        let flat = a * a + b * b;
        let byte = |v: f32| ((v + 1.0) * 127.5).round() as u8;
        if flat > 1.0 {
            // Each channel is compressed on its own.
            return [a, b, 0.0].map(|v| byte(v / flat.sqrt()));
        }
        [x, y, byte((1.0 - flat).sqrt())]
    });
    RgbImage::from_raw(width, height, pixels.collect())
        .map(DynamicImage::ImageRgb8)
        .ok_or_else(|| fail!("the DDS file is incomplete"))
}

/// Colours with alpha, or without it when every pixel is opaque.
fn rgba(pixels: Vec<u8>, width: u32, height: u32) -> Result<DynamicImage> {
    let opaque = pixels.iter().skip(3).step_by(4).all(|alpha| *alpha == 255);
    let image = RgbaImage::from_raw(width, height, pixels)
        .map(DynamicImage::ImageRgba8)
        .ok_or_else(|| fail!("the DDS file is incomplete"))?;
    Ok(if opaque {
        image.to_rgb8().into()
    } else {
        image
    })
}

fn half_to_float(half: u16) -> f32 {
    let sign = if half >> 15 == 0 { 1.0 } else { -1.0 };
    let (exponent, fraction) = (i32::from(half >> 10 & 31), f32::from(half & 1023));
    sign * match exponent {
        0 => fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => f32::INFINITY,
        31 => 0.0,
        _ => (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of one level with the original header.
    fn file(size: [u32; 2], format: [u32; 7], data: &[u8]) -> Vec<u8> {
        let mut words = vec![124, 0x1007, size[1], size[0], 0, 0, 1];
        words.extend([0; 11]);
        words.push(32);
        words.extend(format);
        words.extend([0x1000, 0, 0, 0, 0]);
        let mut file = b"DDS ".to_vec();
        file.extend(words.iter().flat_map(|word| word.to_le_bytes()));
        assert_eq!(file.len(), 128);
        file.extend(data);
        file
    }

    fn named(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        file(
            [4, 4],
            [0x4, u32::from_le_bytes(*name), 0, 0, 0, 0, 0],
            data,
        )
    }

    fn first(bytes: &[u8]) -> [u8; 4] {
        decode(bytes).unwrap().unwrap().to_rgba8().get_pixel(0, 0).0
    }

    #[test]
    fn blocks_of_every_kind() {
        let red = [0x00, 0xf8, 0, 0, 0, 0, 0, 0];
        assert_eq!(first(&named(b"DXT1", &red)), [255, 0, 0, 255]);
        let faint = [&[0x88; 8][..], &red].concat();
        assert_eq!(first(&named(b"DXT3", &faint)), [255, 0, 0, 0x88]);
        let half = [&[0x80, 0, 0, 0, 0, 0, 0, 0][..], &red].concat();
        assert_eq!(first(&named(b"DXT5", &half)), [255, 0, 0, 0x80]);
        assert_eq!(first(&named(b"RXGB", &half)), [0x80, 0, 0, 255]);
        // Half of red with half of the light in it is a full red.
        let dark = [&[0x88; 8][..], &[0x00, 0x88, 0, 0, 0, 0, 0, 0]].concat();
        let [r, 0, 0, 0x88] = first(&named(b"DXT2", &dark)) else {
            panic!();
        };
        assert!(r > 250, "{r}");
        let gray = [200, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(first(&named(b"ATI1", &gray)), [200, 200, 200, 255]);
        // Signed zero is the middle, and a flat normal points up.
        assert_eq!(first(&named(b"BC5S", &[0; 16])), [128, 128, 255, 255]);
        // The newer header names the format by number.
        let modern = |number: u32, data: &[u8]| {
            let extra = [number, 3, 0, 1, 0].map(u32::to_le_bytes).concat();
            named(b"DX10", &[&extra, data].concat())
        };
        assert_eq!(first(&modern(72, &red)), [255, 0, 0, 255]);
        assert!(decode(&modern(10, &[0; 128])).is_err());
    }

    #[test]
    fn plain_pixels_follow_their_masks() {
        let bgr = [0x40, 0, 24, 0xff_0000, 0xff00, 0xff, 0];
        assert_eq!(first(&file([1, 1], bgr, &[1, 2, 3])), [3, 2, 1, 255]);
        let bgra = [0x41, 0, 32, 0xff_0000, 0xff00, 0xff, 0xff00_0000];
        assert_eq!(first(&file([1, 1], bgra, &[1, 2, 3, 4])), [3, 2, 1, 4]);
        let short = [0x40, 0, 16, 0xf800, 0x07e0, 0x001f, 0];
        assert_eq!(first(&file([1, 1], short, &[0xe0, 0x07])), [0, 255, 0, 255]);
        // Rows may be filled up to whole words.
        let rgb = [0x40, 0, 24, 0xff, 0xff00, 0xff_0000, 0];
        let mut padded = file([1, 2], rgb, &[255, 0, 0, 9, 0, 255, 0, 9]);
        padded[8..12].copy_from_slice(&0x100f_u32.to_le_bytes());
        padded[20..24].copy_from_slice(&4u32.to_le_bytes());
        let picture = decode(&padded).unwrap().unwrap().to_rgb8();
        assert_eq!(picture.into_raw(), [255, 0, 0, 0, 255, 0]);
        let gray = [0x2_0001, 0, 16, 0xff, 0, 0, 0xff00];
        assert_eq!(first(&file([1, 1], gray, &[9, 7])), [9, 9, 9, 7]);
    }

    #[test]
    fn broken_files_are_refused() {
        assert!(decode(b"PNG").unwrap().is_none());
        let whole = named(b"DXT5", &[0; 16]);
        for length in 4..whole.len() {
            assert!(decode(&whole[..length]).is_err(), "{length}");
        }
        let none = [0x40, 0, 0, 0, 0, 0, 0];
        assert!(decode(&file([1, 1], none, &[0; 8])).is_err());
        let huge = [0x40, 0, u32::MAX, 1, 1, 1, 1];
        assert!(decode(&file([1, 1], huge, &[0; 8])).is_err());
        assert!(decode(&file([1 << 20, 1 << 20], none, &[])).is_err());
    }

    #[test]
    fn halves_become_floats() {
        assert_eq!(half_to_float(0x3c00), 1.0);
        assert_eq!(half_to_float(0xc000), -2.0);
        assert_eq!(half_to_float(1), 2f32.powi(-24));
        assert_eq!(half_to_float(0x7c00), f32::INFINITY);
    }
}
