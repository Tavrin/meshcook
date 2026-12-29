//! KTX2 textures with Basis Universal supercompression (`KHR_texture_basisu`):
//! small files that graphics cards can use without unpacking them to pixels.

use gltf_kit::{Asset, Image, Index};
use image::{DynamicImage, RgbaImage};
use imgio::basis::{BasisCodec, BasisEncodeOptions};
use imgio::ktx2::{encode_basis, BasisKtx2Options, Ktx2File};
use imgio::{Format, Surface};
use serde_json::json;

use crate::error::{fail, Result};
use crate::texture::Role;

/// The name of the glTF extension.
pub const EXTENSION: &str = "KHR_texture_basisu";

/// The result depends on the number of threads. It should be the same on every
/// computer, so this is a number nearly all of them have.
const THREADS: u32 = 4;

/// The extension only allows sides that are multiples of four.
pub fn whole_blocks(side: u32) -> u32 {
    (side / 4 * 4).max(4)
}

/// Encodes a picture and its mipmaps: colour as ETC1S, which is small, and
/// everything else as UASTC, as ETC1S makes normals and roughness blotchy.
fn encode(image: &RgbaImage, role: Role) -> Result<Vec<u8>> {
    let codec = if role.color {
        BasisCodec::Etc1s
    } else {
        BasisCodec::UastcLdr4x4
    };
    let options = BasisEncodeOptions {
        codec,
        srgb: role.color,
        etc1s_quality: 192,
        // Normals show every error in reflections. Other data becomes half as
        // large by giving up a little accuracy.
        uastc_level: u32::from(role.normal),
        uastc_rdo_lambda: if role.normal { 0.0 } else { 1.0 },
        mipmaps: true,
        threads: THREADS,
        ..BasisEncodeOptions::default()
    };
    let file = BasisKtx2Options {
        zstd: Some(15),
        ..BasisKtx2Options::default()
    };
    let (width, height) = image.dimensions();
    let surface = Surface::new(Format::Rgba8Unorm, width, height, image.as_raw())
        .map_err(|error| fail!("KTX2: {error}"))?;
    let bytes =
        encode_basis(&[surface], &options, &file).map_err(|error| fail!("KTX2: {error}"))?;
    Ok(bytes.to_vec())
}

/// Pictures waiting to be encoded, several at the same time.
#[derive(Default)]
pub struct Queue {
    pictures: Vec<(Index<Image>, RgbaImage, Role)>,
    pixels: u64,
}

impl Queue {
    /// Pixels worked on at the same time, unless one picture has more. Each
    /// takes about 100 bytes of memory.
    const PIXELS: u64 = 1 << 24;

    /// Adds a picture, and first makes room if there is none.
    pub fn push(
        &mut self,
        asset: &mut Asset,
        image: Index<Image>,
        picture: RgbaImage,
        role: Role,
    ) -> Result<()> {
        let pixels = u64::from(picture.width()) * u64::from(picture.height());
        if self.pixels + pixels > Self::PIXELS {
            self.finish(asset)?;
        }
        self.pixels += pixels;
        self.pictures.push((image, picture, role));
        Ok(())
    }

    /// Encodes what is waiting and puts it into the asset.
    pub fn finish(&mut self, asset: &mut Asset) -> Result<()> {
        self.pixels = 0;
        let pictures = std::mem::take(&mut self.pictures);
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let workers = (cores / THREADS as usize).clamp(1, 4);
        for group in pictures.chunks(workers) {
            let encoded: Vec<Result<Vec<u8>>> = std::thread::scope(|scope| {
                let running: Vec<_> = group
                    .iter()
                    .map(|(_, picture, role)| scope.spawn(move || encode(picture, *role)))
                    .collect();
                running
                    .into_iter()
                    .map(|worker| match worker.join() {
                        Ok(result) => result,
                        Err(panic) => std::panic::resume_unwind(panic),
                    })
                    .collect()
            });
            for ((image, ..), bytes) in group.iter().zip(encoded) {
                asset.set_image(*image, "image/ktx2", &bytes?)?;
                use_as_basis(asset, *image);
            }
        }
        Ok(())
    }
}

/// Reads the largest level of a KTX2 picture.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let bad = |error: imgio::Error| fail!("KTX2: {error}");
    let file = Ktx2File::parse(bytes).map_err(bad)?;
    let (width, height) = (file.width(), file.height());
    if width.max(height) > 32768 || u64::from(width) * u64::from(height) > 1 << 28 {
        return Err(fail!("KTX2: {width} x {height} pixels are too many"));
    }
    if file.layer_count() != 1 || file.face_count() != 1 || file.depth() > 1 {
        return Err(fail!("KTX2: only plain pictures can be read"));
    }
    let pixels = file
        .transcode_to_buffer(0, 0, 0, Format::Rgba8Unorm)
        .map_err(bad)?;
    let picture = RgbaImage::from_raw(width, height, pixels.to_vec())
        .ok_or_else(|| fail!("KTX2: the picture is incomplete"))?;
    let picture = DynamicImage::ImageRgba8(picture);
    Ok(if file.has_alpha() {
        picture
    } else {
        DynamicImage::ImageRgb8(picture.to_rgb8())
    })
}

/// Points the textures that show `image` at it through the extension, instead
/// of directly or through another one.
fn use_as_basis(asset: &mut Asset, image: Index<Image>) {
    let document = &mut asset.document;
    for texture in &mut document.textures {
        if !texture.images().any(|shown| shown == image) {
            continue;
        }
        texture.source = None;
        for other in ["EXT_texture_webp", "EXT_texture_avif", "MSFT_texture_dds"] {
            texture.extensions.shift_remove(other);
        }
        texture
            .extensions
            .insert(EXTENSION.into(), json!({ "source": image }));
    }
    document.use_extension(EXTENSION, true);
    for other in ["EXT_texture_webp", "EXT_texture_avif", "MSFT_texture_dds"] {
        let used = |texture: &gltf_kit::Texture| texture.extensions.contains_key(other);
        if !document.textures.iter().any(used) {
            document.forget_extension(other);
        }
    }
}
