//! Damaged pictures.

use gltf_kit::{sniff_image, Asset, Image, Index};

use crate::surface::threads;
use crate::texture::{decode, dimensions};

/// What is wrong with a picture, as far as it shows without decoding it: a
/// checksum that does not match, or an end that is missing.
fn damage(bytes: &[u8]) -> Option<&'static str> {
    const EARLY: Option<&str> = Some("the file ends too early");
    match sniff_image(bytes) {
        Some("image/png") => {
            let mut rest = bytes.get(8..).unwrap_or_default();
            loop {
                let Some((length, after)) = rest.split_first_chunk::<4>() else {
                    return EARLY;
                };
                // The kind of the block belongs to what is checked.
                let length = (u32::from_be_bytes(*length) as usize).saturating_add(4);
                let Some((block, after)) = after.split_at_checked(length) else {
                    return EARLY;
                };
                let Some((sum, after)) = after.split_first_chunk::<4>() else {
                    return EARLY;
                };
                // A small first letter marks what a picture can do without.
                let needed = block.first().is_some_and(u8::is_ascii_uppercase);
                if needed && crc32fast::hash(block) != u32::from_be_bytes(*sum) {
                    return Some("a checksum does not match");
                }
                if block.starts_with(b"IEND") {
                    return None;
                }
                rest = after;
            }
        }
        Some("image/jpeg") => {
            // Mostly the last two bytes.
            let ends = bytes.windows(2).rev().any(|pair| pair == [0xff, 0xd9]);
            if ends {
                None
            } else {
                EARLY
            }
        }
        Some("image/webp") => {
            let length = bytes.get(4..).and_then(|rest| rest.first_chunk::<4>());
            let length = length.map(|length| u32::from_le_bytes(*length) as usize);
            let whole = length.is_some_and(|length| length <= bytes.len().saturating_sub(8));
            if whole {
                None
            } else {
                EARLY
            }
        }
        _ => None,
    }
}

/// The pictures of an asset with their names.
fn pictures(asset: &Asset) -> impl Iterator<Item = (Index<Image>, String)> + '_ {
    let images = asset.document.images.iter().enumerate();
    images.map(|(index, image)| {
        let name = image.name.clone();
        let name = name.unwrap_or_else(|| format!("image {index}"));
        (Index::new(index as u32), name)
    })
}

/// A sentence for each picture that is damaged.
pub(crate) fn damaged(asset: &Asset) -> Vec<String> {
    let found = pictures(asset).filter_map(|(index, name)| {
        // What cannot be reached is reported as missing.
        let what = damage(&asset.image_bytes(index).ok()?)?;
        Some(format!("the picture {name} is damaged: {what}"))
    });
    found.collect()
}

/// A sentence for each picture that cannot be shown. This decodes them all.
pub(crate) fn unreadable(asset: &Asset) -> Vec<String> {
    let look = |(index, name): &(Index<Image>, String)| {
        let bytes = asset.image_bytes(*index).ok()?;
        let kind = sniff_image(&bytes);
        let what = match (damage(&bytes), kind) {
            // Many programs show a photo or a WebP picture that lacks its end,
            // with a grey rest.
            (Some(what), Some("image/jpeg" | "image/webp")) => what.to_owned(),
            (what, Some("image/png" | "image/jpeg" | "image/webp" | "image/avif")) => {
                let error = decode(&bytes).err()?;
                what.map_or_else(|| error.to_string(), str::to_owned)
            }
            // Other kinds need an extension, and not all are known here.
            _ => return None,
        };
        Some(format!("the picture {name} is damaged: {what}"))
    };
    // Large ones one after another, as each may take a gigabyte.
    let (large, small): (Vec<_>, Vec<_>) = pictures(asset).partition(|(index, _)| {
        let bytes = asset.image_bytes(*index);
        let size = bytes.ok().and_then(|bytes| dimensions(&bytes));
        size.is_none_or(|(width, height)| u64::from(width) * u64::from(height) > 1 << 24)
    });
    let threads = threads().min(small.len()).max(1);
    let mut found = std::thread::scope(|scope| {
        let (look, small) = (&look, &small);
        let workers: Vec<_> = (0..threads)
            .map(|start| {
                let own = small.iter().skip(start).step_by(threads);
                scope.spawn(move || own.filter_map(look).collect::<Vec<_>>())
            })
            .collect();
        let results = workers.into_iter().map(|worker| match worker.join() {
            Ok(found) => found,
            Err(panic) => std::panic::resume_unwind(panic),
        });
        results.flatten().collect::<Vec<_>>()
    });
    found.extend(large.iter().filter_map(look));
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::png;

    #[test]
    fn damage_shows_without_decoding() {
        let picture = image::RgbImage::from_fn(40, 30, |x, y| image::Rgb([x as u8, y as u8, 7]));
        let whole = png(&picture.clone().into()).unwrap();
        assert_eq!(damage(&whole), None);
        let mut broken = whole.clone();
        let middle = broken.len() / 2;
        broken[middle] ^= 1;
        assert!(damage(&broken).is_some_and(|what| what.contains("checksum")));
        assert!(damage(&whole[..whole.len() - 20]).is_some_and(|what| what.contains("early")));

        for format in [image::ImageFormat::Jpeg, image::ImageFormat::WebP] {
            let mut file = std::io::Cursor::new(Vec::new());
            picture.write_to(&mut file, format).unwrap();
            let file = file.into_inner();
            assert_eq!(damage(&file), None);
            assert!(damage(&file[..file.len() - 9]).is_some_and(|what| what.contains("early")));
        }
    }
}
