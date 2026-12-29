//! STL: loose triangles, binary or text.

use std::collections::HashMap;

use gltf_kit::{Mesh, Node};

use super::soup::{add_primitive, triangulate, Corners, Points};
use super::Context;
use crate::error::{fail, Result};

pub(super) fn load(bytes: &[u8], context: &mut Context) -> Result<()> {
    // Some writers append data, and some start binary files with "solid" too.
    let is_text = bytes
        .trim_ascii_start()
        .to_ascii_lowercase()
        .starts_with(b"solid");
    let corners = match binary(bytes, is_text) {
        Some(corners) => corners,
        None => match (text(bytes, context), binary(bytes, false)) {
            (Ok(corners), _) if !corners.is_empty() => corners,
            (_, Some(corners)) => corners,
            (result, None) => result?,
        },
    };
    if corners.is_empty() {
        return Err(fail!("the file has no triangles"));
    }
    add_loose(context, &corners)
}

/// Adds triangles without connectivity, joining corners at the same place.
pub(super) fn add_loose(context: &mut Context, triangles: &[[f32; 3]]) -> Result<()> {
    let mut known: HashMap<[u32; 3], u32> = HashMap::new();
    let mut points = Points::default();
    let mut corners = Corners::default();
    for position in triangles {
        // Adding zero turns -0 into 0.
        let place = position.map(|v| (v + 0.0).to_bits());
        let next = points.positions.len() as u32;
        let point = *known.entry(place).or_insert(next);
        if point == next {
            points.positions.push(*position);
        }
        corners.points.push(point);
    }
    // No normals: glTF then shades each triangle flat, which is what STL means.
    let primitive = add_primitive(&mut context.asset, &points, &corners, None)?;
    let name = Some(context.name.clone());
    let doc = &mut context.asset.document;
    let mesh = doc.push(Mesh {
        name: name.clone(),
        primitives: primitive.into_iter().collect(),
        ..Mesh::default()
    });
    let node = doc.push(Node {
        name,
        mesh: Some(mesh),
        ..Node::default()
    });
    context.finish(vec![node])?;
    context.note("STL has no unit and is often Z-up: check the size, and use --scale and --z-up");
    Ok(())
}

/// 80 bytes of comment, a count, and 50 bytes per triangle. An `exact` file
/// has nothing after them.
fn binary(bytes: &[u8], exact: bool) -> Option<Vec<[f32; 3]>> {
    let count = u32::from_le_bytes(bytes.get(80..84)?.try_into().ok()?) as usize;
    let expected = count.checked_mul(50)?;
    let body = &bytes[84..];
    if body.len() < expected || (exact && body.len() != expected) {
        return None;
    }
    let float = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    Some(
        body[..expected]
            .as_chunks::<50>()
            .0
            .iter()
            .flat_map(|triangle| triangle[12..48].as_chunks::<12>().0)
            .map(|corner| [float(corner), float(&corner[4..]), float(&corner[8..])])
            .collect(),
    )
}

fn text(bytes: &[u8], context: &mut Context) -> Result<Vec<[f32; 3]>> {
    let text = String::from_utf8_lossy(bytes);
    if !text.trim_start().to_lowercase().starts_with("solid") {
        return Err(fail!("not an STL file, or cut off"));
    }
    let mut corners = Vec::new();
    // The corners of the current face.
    let mut face: Vec<[f32; 3]> = Vec::new();
    let mut complete = false;
    for (number, line) in text.lines().enumerate() {
        let mut words = line.split_ascii_whitespace();
        let first = words.next().unwrap_or_default().to_ascii_lowercase();
        match first.as_str() {
            "vertex" => {
                let mut value = || words.next().and_then(|word| word.parse::<f32>().ok());
                match (value(), value(), value()) {
                    (Some(x), Some(y), Some(z)) => face.push([x, y, z]),
                    _ => return Err(fail!("line {}: not a vertex", number + 1)),
                }
            }
            "facet" | "outer" | "endloop" | "endfacet" | "endsolid" => {
                if matches!(face.len(), 1 | 2) {
                    return Err(fail!(
                        "line {}: a face with {} corners",
                        number + 1,
                        face.len()
                    ));
                }
                for triangle in triangulate(&face) {
                    corners.extend(triangle.map(|corner| face[corner]));
                }
                face.clear();
                complete = first == "endsolid";
            }
            _ => {}
        }
    }
    if !face.is_empty() {
        return Err(fail!("the file is cut off"));
    }
    if !complete && !corners.is_empty() {
        context.note("the file does not end with endsolid; it may be cut off");
    }
    Ok(corners)
}
