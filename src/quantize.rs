//! Storing vertex attributes in fewer bytes (`KHR_mesh_quantization`).

use std::collections::{HashMap, HashSet};

use gltf_kit::{Accessor, Asset, Component, Element, Format, Index, ARRAY_BUFFER};

use crate::error::Result;

/// Stores normals, tangents, colours, texture coordinates and skin weights as
/// small integers. Positions stay as they are, so nothing moves.
pub fn quantize(asset: &mut Asset) -> Result<()> {
    // An accessor may serve several primitives, but only one purpose.
    let mut purposes: HashMap<Index<Accessor>, HashSet<Purpose>> = HashMap::new();
    for primitive in asset
        .document
        .meshes
        .iter()
        .flat_map(|mesh| &mesh.primitives)
    {
        // Several sets of weights share one sum, which rounding must not change.
        let several = primitive.attributes.contains_key("WEIGHTS_1");
        for (name, accessor) in &primitive.attributes {
            let purpose = match Purpose::of(name) {
                Purpose::Weights if several => Purpose::Other,
                purpose => purpose,
            };
            purposes.entry(*accessor).or_default().insert(purpose);
        }
        for accessor in primitive.targets.iter().flat_map(|target| target.values()) {
            purposes
                .entry(*accessor)
                .or_default()
                .insert(Purpose::Other);
        }
    }
    let mut replaced: HashMap<Index<Accessor>, Index<Accessor>> = HashMap::new();
    let mut extension = false;
    let mut accessors: Vec<_> = purposes.into_iter().collect();
    accessors.sort_by_key(|(accessor, _)| *accessor);
    for (accessor, purposes) in accessors {
        let Some(purpose) = purposes.iter().next().filter(|_| purposes.len() == 1) else {
            continue;
        };
        if let Some((format, bytes)) = purpose.convert(asset, accessor)? {
            let new = asset.add_accessor(format, &bytes, Some(ARRAY_BUFFER), false)?;
            extension |= matches!(purpose, Purpose::Direction);
            replaced.insert(accessor, new);
        }
    }
    for primitive in asset
        .document
        .meshes
        .iter_mut()
        .flat_map(|mesh| &mut mesh.primitives)
    {
        for accessor in primitive.attributes.values_mut() {
            if let Some(new) = replaced.get(accessor) {
                *accessor = *new;
            }
        }
    }
    if extension {
        asset.document.use_extension("KHR_mesh_quantization", true);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Purpose {
    Direction,
    Coordinate,
    Color,
    Weights,
    Joints,
    Other,
}

impl Purpose {
    fn of(name: &str) -> Self {
        match name.split('_').next() {
            Some("NORMAL" | "TANGENT") => Self::Direction,
            Some("TEXCOORD") => Self::Coordinate,
            Some("COLOR") => Self::Color,
            Some("WEIGHTS") if name == "WEIGHTS_0" => Self::Weights,
            Some("JOINTS") => Self::Joints,
            _ => Self::Other,
        }
    }

    fn convert(
        self,
        asset: &Asset,
        accessor: Index<Accessor>,
    ) -> Result<Option<(Format, Vec<u8>)>> {
        let old = asset.format(accessor)?;
        let format = |component| Format {
            component,
            element: old.element,
            normalized: true,
        };
        if self == Self::Joints {
            let joints = asset.read_integers(accessor)?;
            let small = old.component != Component::U8 && joints.iter().all(|joint| *joint < 256);
            return Ok(small.then(|| {
                let bytes = joints.iter().map(|joint| *joint as u8).collect();
                (
                    Format {
                        normalized: false,
                        ..format(Component::U8)
                    },
                    bytes,
                )
            }));
        }
        if old.component != Component::F32 || self == Self::Other {
            return Ok(None);
        }
        let values = asset.read_floats(accessor)?;
        Ok(match self {
            Self::Direction => {
                let components = old.element.components();
                if components < 3 {
                    return Ok(None);
                }
                // The fourth component of a tangent is 1 or -1.
                let bytes = values.chunks_exact(components).flat_map(|value| {
                    let [x, y, z] = direction([value[0], value[1], value[2]]);
                    let sign = value.get(3).map(|v| v.signum() as i8 * 127);
                    [Some(x), Some(y), Some(z), sign].into_iter().flatten()
                });
                Some((format(Component::I8), bytes.map(|v| v as u8).collect()))
            }
            // Coordinates outside the picture have no normalized form.
            Self::Coordinate if values.iter().all(|v| (0.0..=1.0).contains(v)) => {
                let word = |v: &f32| ((v * 65535.0).round() as u16).to_le_bytes();
                Some((
                    format(Component::U16),
                    values.iter().flat_map(word).collect(),
                ))
            }
            Self::Color if values.iter().all(|v| (0.0..=1.0).contains(v)) => {
                let word = |v: &f32| ((v * 65535.0).round() as u16).to_le_bytes();
                Some((
                    format(Component::U16),
                    values.iter().flat_map(word).collect(),
                ))
            }
            Self::Weights if old.element == Element::Vec4 => {
                let bytes = values.as_chunks::<4>().0.iter().flat_map(weights).collect();
                Some((format(Component::U8), bytes))
            }
            _ => None,
        })
    }
}

/// A unit vector in signed bytes. Rounding all components the same way can
/// change its length by more than glTF allows; one of them then gives way.
fn direction(value: [f32; 3]) -> [i8; 3] {
    let length = value.iter().map(|v| v * v).sum::<f32>().sqrt();
    let value = match length.is_normal() {
        true => value.map(|v| v / length),
        false => value,
    };
    let bytes = value.map(|v| (v.clamp(-1.0, 1.0) * 127.0).round() as i8);
    let off = |bytes: [i8; 3]| {
        let squares = bytes.iter().map(|b| (f32::from(*b) / 127.0).powi(2));
        (squares.sum::<f32>().sqrt() - 1.0).abs()
    };
    if off(bytes) < 0.006 || value.iter().all(|v| *v == 0.0) {
        return bytes;
    }
    let mut best = bytes;
    for slot in 0..3 {
        for step in [-1, 1] {
            let mut other = bytes;
            other[slot] = other[slot].saturating_add(step).max(-127);
            if off(other) < off(best) {
                best = other;
            }
        }
    }
    best
}

/// Weights as bytes that add up to exactly 255.
fn weights(values: &[f32; 4]) -> [u8; 4] {
    let sum: f32 = values.iter().sum();
    if sum <= 0.0 {
        return [255, 0, 0, 0];
    }
    let exact = values.map(|v| v.max(0.0) / sum * 255.0);
    let mut bytes = exact.map(|v| v.floor() as u8);
    let mut missing = 255u32.saturating_sub(bytes.iter().map(|b| u32::from(*b)).sum());
    // The largest remainders round up.
    let mut order = [0, 1, 2, 3];
    order.sort_by(|a, b| exact[*b].fract().total_cmp(&exact[*a].fract()));
    for slot in order.into_iter().cycle().take(8) {
        if missing == 0 {
            break;
        }
        if exact[slot] > 0.0 && bytes[slot] < 255 {
            bytes[slot] += 1;
            missing -= 1;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::{direction, weights};

    #[test]
    fn directions_keep_their_length() {
        for step in 0..200_000 {
            // Points spread evenly over the sphere.
            let z = 1.0 - (step as f32 + 0.5) / 100_000.0;
            let turn = step as f32 * 2.399_963;
            let flat = (1.0 - z * z).sqrt();
            let wanted = [flat * turn.cos(), flat * turn.sin(), z];
            let found = direction(wanted).map(|v| f32::from(v) / 127.0);
            let length = found.iter().map(|v| v * v).sum::<f32>().sqrt();
            assert!((length - 1.0).abs() < 0.0065, "{wanted:?} {found:?}");
            for (a, b) in found.iter().zip(wanted) {
                assert!((a - b).abs() < 1.6 / 127.0, "{wanted:?} {found:?}");
            }
        }
    }

    #[test]
    fn long_vectors_become_unit_length() {
        assert_eq!(direction([3.0, 0.0, 0.0]), [127, 0, 0]);
        assert_eq!(direction([0.0, -5.0, 5.0]), direction([0.0, -0.5, 0.5]));
    }

    #[test]
    fn weights_add_up() {
        for values in [
            [1.0, 0.0, 0.0, 0.0],
            [0.25; 4],
            [0.334, 0.333, 0.333, 0.0],
            [0.999, 0.0004, 0.0003, 0.0003],
        ] {
            let bytes = weights(&values);
            assert_eq!(bytes.iter().map(|b| u32::from(*b)).sum::<u32>(), 255);
            for (byte, value) in bytes.iter().zip(values) {
                assert!((f32::from(*byte) / 255.0 - value).abs() < 1.0 / 255.0);
                assert!(value > 0.0 || *byte == 0);
            }
        }
    }
}
