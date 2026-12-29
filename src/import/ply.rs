//! PLY: text and binary, with normals, colours and texture coordinates.

use gltf_kit::{Mesh, Node, Primitive};

use super::soup::{add_primitive, triangulate, unit, Corners, Points};
use super::{linear, Context};
use crate::error::{fail, Result};

#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Text,
    Little,
    Big,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl Kind {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "char" | "int8" => Self::I8,
            "uchar" | "uint8" => Self::U8,
            "short" | "int16" => Self::I16,
            "ushort" | "uint16" => Self::U16,
            "int" | "int32" => Self::I32,
            "uint" | "uint32" => Self::U32,
            "float" | "float32" => Self::F32,
            "double" | "float64" => Self::F64,
            _ => return Err(fail!("unknown property type {name}")),
        })
    }

    fn size(self) -> usize {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    /// What 1.0 is stored as in a colour.
    fn full(self) -> f64 {
        match self {
            Self::U8 | Self::I8 => 255.0,
            Self::U16 | Self::I16 => 65535.0,
            _ => 1.0,
        }
    }
}

struct Property {
    name: String,
    kind: Kind,
    /// The type of the length when this is a list.
    list: Option<Kind>,
}

struct Element {
    name: String,
    count: usize,
    properties: Vec<Property>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    encoding: Encoding,
}

impl Reader<'_> {
    fn value(&mut self, kind: Kind) -> Result<f64> {
        if self.encoding == Encoding::Text {
            let start = self
                .bytes
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .ok_or_else(|| fail!("the file is cut off"))?;
            let rest = &self.bytes[start..];
            let end = rest
                .iter()
                .position(u8::is_ascii_whitespace)
                .unwrap_or(rest.len());
            self.bytes = &rest[end..];
            let word = String::from_utf8_lossy(&rest[..end]);
            return word.parse().map_err(|_| fail!("{word:?} is not a number"));
        }
        let Some((value, rest)) = self.bytes.split_at_checked(kind.size()) else {
            return Err(fail!("the file is cut off"));
        };
        self.bytes = rest;
        let mut raw = [0u8; 8];
        raw[..value.len()].copy_from_slice(value);
        if self.encoding == Encoding::Big {
            raw[..value.len()].reverse();
        }
        let [a, b, c, d, ..] = raw;
        Ok(match kind {
            Kind::I8 => f64::from(a as i8),
            Kind::U8 => f64::from(a),
            Kind::I16 => f64::from(i16::from_le_bytes([a, b])),
            Kind::U16 => f64::from(u16::from_le_bytes([a, b])),
            Kind::I32 => f64::from(i32::from_le_bytes([a, b, c, d])),
            Kind::U32 => f64::from(u32::from_le_bytes([a, b, c, d])),
            Kind::F32 => f64::from(f32::from_le_bytes([a, b, c, d])),
            Kind::F64 => f64::from_le_bytes(raw),
        })
    }
}

/// What the header tells, and the data after it.
struct Header<'a> {
    encoding: Encoding,
    elements: Vec<Element>,
    /// The picture some programs name in a comment.
    texture: Option<String>,
    body: &'a [u8],
}

fn header(bytes: &[u8]) -> Result<Header<'_>> {
    const END: &[u8] = b"\nend_header";
    if !bytes.starts_with(b"ply") {
        return Err(fail!("not a PLY file"));
    }
    let end = bytes
        .windows(END.len())
        .position(|window| window == END)
        .ok_or_else(|| fail!("the header has no end"))?;
    let after = &bytes[end + END.len()..];
    let line = after
        .iter()
        .position(|b| *b == b'\n')
        .ok_or_else(|| fail!("the file is cut off"))?;
    let mut encoding = None;
    let mut texture = None;
    let mut elements: Vec<Element> = Vec::new();
    for line in String::from_utf8_lossy(&bytes[..end]).lines() {
        let words: Vec<&str> = line.split_ascii_whitespace().collect();
        match words.as_slice() {
            ["format", name, ..] => {
                encoding = Some(match *name {
                    "ascii" => Encoding::Text,
                    "binary_little_endian" => Encoding::Little,
                    "binary_big_endian" => Encoding::Big,
                    _ => return Err(fail!("unknown format {name}")),
                });
            }
            ["comment", "TextureFile", name @ ..] => texture = Some(name.join(" ")),
            ["element", name, count] => elements.push(Element {
                name: (*name).to_owned(),
                count: count.parse().map_err(|_| fail!("bad count {count}"))?,
                properties: Vec::new(),
            }),
            ["property", rest @ ..] => {
                let property = match rest {
                    ["list", length, kind, name] => Property {
                        name: (*name).to_owned(),
                        kind: Kind::parse(kind)?,
                        list: Some(Kind::parse(length)?),
                    },
                    [kind, name] => Property {
                        name: (*name).to_owned(),
                        kind: Kind::parse(kind)?,
                        list: None,
                    },
                    _ => return Err(fail!("cannot read {line:?}")),
                };
                match elements.last_mut() {
                    Some(element) => element.properties.push(property),
                    None => return Err(fail!("a property without an element")),
                }
            }
            _ => {}
        }
    }
    let encoding = encoding.ok_or_else(|| fail!("the header names no format"))?;
    Ok(Header {
        encoding,
        elements,
        texture,
        body: &after[line + 1..],
    })
}

pub(super) fn load(bytes: &[u8], context: &mut Context) -> Result<()> {
    let Header {
        encoding,
        elements,
        texture,
        body,
    } = header(bytes)?;
    let mut reader = Reader {
        bytes: body,
        encoding,
    };
    if elements.iter().filter(|e| e.name == "vertex").count() > 1 {
        return Err(fail!("the file has more than one list of vertices"));
    }
    let mut points = Points::default();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut coordinates: Vec<[f32; 2]> = Vec::new();
    let mut colors: Vec<[f32; 4]> = Vec::new();
    let mut corners = Corners::default();
    let mut corner_coordinates: Vec<[f32; 2]> = Vec::new();
    // The corners of all faces and how many each has. The faces may come
    // before the vertices.
    let (mut faces, mut sizes): (Vec<f64>, Vec<usize>) = (Vec::new(), Vec::new());
    // Texture coordinates of the same corners, if any face has them.
    let mut face_coordinates: Vec<Option<[f32; 2]>> = Vec::new();
    for element in &elements {
        // Without properties there is nothing to read, however many there are.
        if element.properties.is_empty() {
            continue;
        }
        let find = |names: &[&str]| {
            element.properties.iter().position(|property| {
                property.list.is_none() && names.contains(&property.name.as_str())
            })
        };
        if element.name == "vertex" {
            if find(&["f_dc_0"]).is_some() && find(&["rot_0"]).is_some() {
                return Err(fail!("this is a Gaussian splat, not a mesh"));
            }
            let (Some(x), Some(y), Some(z)) = (find(&["x"]), find(&["y"]), find(&["z"])) else {
                return Err(fail!("the vertices have no x, y and z"));
            };
            let normal = [find(&["nx"]), find(&["ny"]), find(&["nz"])];
            let coordinate = [
                find(&["s", "u", "texture_u", "s0"]),
                find(&["t", "v", "texture_v", "t0"]),
            ];
            let color = [
                find(&["red", "r", "diffuse_red"]),
                find(&["green", "g", "diffuse_green"]),
                find(&["blue", "b", "diffuse_blue"]),
            ];
            let alpha = find(&["alpha", "a", "diffuse_alpha"]);
            let mut row = vec![0.0; element.properties.len()];
            for _ in 0..element.count {
                read_row(&mut reader, element, &mut row, &mut |_, _| {})?;
                points
                    .positions
                    .push([row[x], row[y], row[z]].map(|v| v as f32));
                if let [Some(x), Some(y), Some(z)] = normal {
                    normals.push([row[x], row[y], row[z]].map(|v| v as f32));
                }
                if let [Some(u), Some(v)] = coordinate {
                    coordinates.push([row[u] as f32, 1.0 - row[v] as f32]);
                }
                if let [Some(r), Some(g), Some(b)] = color {
                    let value = |i: usize| (row[i] / element.properties[i].kind.full()) as f32;
                    let alpha = alpha.map_or(1.0, value);
                    colors.push([linear(value(r)), linear(value(g)), linear(value(b)), alpha]);
                }
            }
        } else {
            let mut row = vec![0.0; element.properties.len()];
            let is_face = element.name == "face";
            if is_face && find(&["red", "r", "diffuse_red"]).is_some() {
                context.note("the colours of whole faces were skipped");
            } else if !is_face && element.count > 0 {
                context.note(format!("the {} data was skipped", element.name));
            }
            for _ in 0..element.count {
                let (mut face, mut texture) = (Vec::new(), Vec::new());
                read_row(
                    &mut reader,
                    element,
                    &mut row,
                    &mut |name, value| match name {
                        "vertex_indices" | "vertex_index" => face.push(value),
                        "texcoord" => texture.push(value as f32),
                        _ => {}
                    },
                )?;
                if !is_face {
                    continue;
                }
                sizes.push(face.len());
                if !texture.is_empty() || !face_coordinates.is_empty() {
                    face_coordinates.resize(faces.len(), None);
                    let pairs = texture.as_chunks::<2>().0.iter();
                    face_coordinates
                        .extend(pairs.take(face.len()).map(|[u, v]| Some([*u, 1.0 - *v])));
                }
                faces.extend(face);
            }
        }
    }
    if points.positions.is_empty() {
        return Err(fail!("the file has no vertices"));
    }
    if faces.is_empty()
        && elements
            .iter()
            .any(|e| e.name == "tristrips" && e.count > 0)
    {
        return Err(fail!(
            "triangle strips are not supported; save the file with faces"
        ));
    }
    if let Some(texture) = texture {
        context.note(format!(
            "the texture {texture} was not applied: PLY has no materials"
        ));
    }
    face_coordinates.resize(faces.len(), None);
    let has_coordinates = face_coordinates.iter().any(Option::is_some);
    if has_coordinates && face_coordinates.iter().any(Option::is_none) {
        context.note("some faces have no texture coordinates; theirs are 0");
    }
    let mut start = 0;
    let mut places = Vec::new();
    for size in sizes {
        let face = start..start + size;
        start += size;
        places.clear();
        for index in &faces[face.clone()] {
            let known = (index.fract() == 0.0 && *index >= 0.0)
                .then(|| points.positions.get(*index as usize))
                .flatten();
            places.push(
                *known.ok_or_else(|| fail!("a face uses vertex {index}, which does not exist"))?,
            );
        }
        for corner in triangulate(&places).into_iter().flatten() {
            corners.points.push(faces[face.start + corner] as u32);
            if has_coordinates {
                corner_coordinates.push(face_coordinates[face.start + corner].unwrap_or_default());
            }
        }
    }

    let primitive = if corners.points.is_empty() {
        context.note("the file has points but no faces; they were kept as a point cloud");
        point_cloud(context, &points, &normals, &colors)?
    } else {
        let at = |point: &u32| *point as usize;
        corners.normals = corners
            .points
            .iter()
            .filter_map(|p| normals.get(at(p)).copied())
            .collect();
        if has_coordinates {
            corners.coordinates.push(corner_coordinates);
        } else if !coordinates.is_empty() {
            corners
                .coordinates
                .push(corners.points.iter().map(|p| coordinates[at(p)]).collect());
        }
        if !colors.is_empty() {
            corners
                .colors
                .push(corners.points.iter().map(|p| colors[at(p)]).collect());
        }
        add_primitive(&mut context.asset, &points, &corners, None)?
    };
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
    context.note("PLY has no unit or up axis: check the size, and use --scale and --z-up");
    Ok(())
}

/// Reads one element. Lists go to `item`, everything else into `row`.
fn read_row(
    reader: &mut Reader<'_>,
    element: &Element,
    row: &mut [f64],
    item: &mut dyn FnMut(&str, f64),
) -> Result<()> {
    for (property, slot) in element.properties.iter().zip(row) {
        match property.list {
            None => *slot = reader.value(property.kind)?,
            Some(length) => {
                let count = reader.value(length)?;
                if !(0.0..=1e9).contains(&count) {
                    return Err(fail!("a list of {count} items"));
                }
                for _ in 0..count as usize {
                    let value = reader.value(property.kind)?;
                    item(&property.name, value);
                }
            }
        }
    }
    Ok(())
}

fn point_cloud(
    context: &mut Context,
    points: &Points,
    normals: &[[f32; 3]],
    colors: &[[f32; 4]],
) -> Result<Option<Primitive>> {
    let finite = |values: &[f32; 3]| values.iter().all(|v| v.is_finite());
    if !points.positions.iter().all(finite) {
        return Err(fail!("a point is not finite"));
    }
    let asset = &mut context.asset;
    let vertex = Some(gltf_kit::ARRAY_BUFFER);
    let mut primitive = Primitive {
        mode: Some(0),
        ..Primitive::default()
    };
    let position = asset.add_vectors(&points.positions, vertex, true)?;
    primitive.attributes.insert("POSITION".into(), position);
    if !normals.is_empty() {
        let normals: Vec<[f32; 3]> = normals.iter().map(|normal| unit(*normal)).collect();
        let accessor = asset.add_vectors(&normals, vertex, false)?;
        primitive.attributes.insert("NORMAL".into(), accessor);
    }
    if !colors.is_empty() {
        let whole = |v: f32| if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
        let colors: Vec<[f32; 4]> = colors.iter().map(|color| color.map(whole)).collect();
        let accessor = asset.add_vectors(&colors, vertex, false)?;
        primitive.attributes.insert("COLOR_0".into(), accessor);
    }
    Ok(Some(primitive))
}
