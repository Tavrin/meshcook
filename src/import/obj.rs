//! Wavefront OBJ with MTL materials.

use std::collections::HashMap;

use glam::Vec3;
use gltf_kit::{Image, Index, Material, Mesh, Node, PbrMetallicRoughness, Texture, TextureInfo};

use super::soup::{add_primitive, triangulate, Corners, Points};
use super::{linear, named, Context};
use crate::error::{fail, Result};
use crate::texture;

/// The lists all faces of the file refer to.
#[derive(Default)]
struct Lists {
    points: Points,
    colors: Vec<Option<[f32; 3]>>,
    coordinates: Vec<[f32; 2]>,
    normals: Vec<[f32; 3]>,
}

/// Faces in a row with the same object and material.
#[derive(Default)]
struct Part {
    name: String,
    material: Option<Index<Material>>,
    corners: Vec<Corner>,
    /// How many corners each face has.
    sizes: Vec<usize>,
}

/// Places in the lists: point, texture coordinate, normal.
type Corner = (usize, Option<usize>, Option<usize>);

/// The lines of the file as first word and rest. A backslash continues a line.
fn statements(bytes: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(bytes)
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .split(['\n', '\r'])
        .filter_map(|line| {
            let line = line.trim();
            let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            (!word.is_empty() && !word.starts_with('#'))
                .then(|| (word.to_owned(), rest.trim().to_owned()))
        })
        .collect()
}

pub(super) fn load(bytes: &[u8], context: &mut Context) -> Result<()> {
    let statements = statements(bytes);
    let mut definitions = Vec::new();
    for (_, names) in statements.iter().filter(|(word, _)| word == "mtllib") {
        read_materials(names, context, &mut definitions);
    }
    let mut textures: HashMap<String, Option<Index<Image>>> = HashMap::new();
    let mut materials: HashMap<String, Index<Material>> = HashMap::new();
    for definition in &definitions {
        let material = material(context, definition, &mut textures)?;
        materials.insert(definition.name.clone(), material);
    }

    let mut lists = Lists::default();
    let mut parts = vec![Part {
        name: "unnamed_object".into(),
        ..Part::default()
    }];
    // The statements that make no triangles, and materials nobody defined.
    let (mut skipped, mut curved, mut unknown) = (0, false, Vec::new());
    for (word, rest) in &statements {
        let bad = || {
            fail!(
                "cannot read \"{word} {}\"",
                rest.chars().take(60).collect::<String>()
            )
        };
        let numbers = || -> Result<Vec<f32>> {
            let words = rest
                .split_whitespace()
                .take_while(|word| !word.starts_with('#'));
            words.map(|word| word.parse().map_err(|_| bad())).collect()
        };
        let Some(part) = parts.last_mut() else { break };
        // Faces that follow belong to a new part if this one has any.
        let next = |part: &mut Part| Part {
            name: part.name.clone(),
            material: part.material,
            ..Part::default()
        };
        match word.as_str() {
            "v" => {
                let (position, color) = match numbers()?[..] {
                    [x, y, z] | [x, y, z, _, _] => ([x, y, z], None),
                    [_, _, _, 0.0] => return Err(bad()),
                    [x, y, z, w] => ([x / w, y / w, z / w], None),
                    [x, y, z, r, g, b, ..] => ([x, y, z], Some([r, g, b])),
                    _ => return Err(bad()),
                };
                lists.points.positions.push(position);
                lists.colors.push(color);
            }
            "vt" => match numbers()?[..] {
                [u] => lists.coordinates.push([u, 1.0]),
                [u, v, ..] => lists.coordinates.push([u, 1.0 - v]),
                [] => return Err(bad()),
            },
            "vn" => match numbers()?[..] {
                [x, y, z, ..] => lists.normals.push([x, y, z]),
                _ => return Err(bad()),
            },
            "f" | "fo" => {
                let words = rest
                    .split_whitespace()
                    .take_while(|word| !word.starts_with('#'));
                let face = words
                    .map(|word| lists.corner(word).ok_or_else(bad))
                    .collect::<Result<Vec<_>>>()?;
                if face.len() < 3 {
                    skipped += 1;
                    continue;
                }
                part.sizes.push(face.len());
                part.corners.extend(face);
            }
            "l" | "p" => skipped += 1,
            "curv" | "curv2" | "surf" => curved = true,
            "o" | "g" => {
                let mut new = next(part);
                new.name = match rest.as_str() {
                    "" => "unnamed_object".into(),
                    name => name.to_owned(),
                };
                parts.push(new);
            }
            "usemtl" => {
                let material = materials.get(rest).copied();
                if material.is_none() && !unknown.contains(&rest) {
                    unknown.push(rest);
                }
                if material != part.material {
                    let mut new = next(part);
                    new.material = material;
                    parts.push(new);
                }
            }
            _ => {}
        }
    }
    if skipped > 0 {
        context.note(format!(
            "{skipped} points, lines or faces with two corners were skipped"
        ));
    }
    if curved {
        context.note("curves and curved surfaces were skipped");
    }
    if !unknown.is_empty() {
        let names: Vec<&str> = unknown.iter().take(5).map(|name| name.as_str()).collect();
        context.note(format!(
            "{} materials are not defined in a material file: {}",
            unknown.len(),
            names.join(", ")
        ));
    }

    // Parts of one object with different materials become one mesh.
    let mut meshes: Vec<Mesh> = Vec::new();
    let mut last = None;
    for part in parts.iter().filter(|part| !part.sizes.is_empty()) {
        let Some(primitive) = lists.convert(part, context)? else {
            continue;
        };
        match meshes.last_mut().filter(|_| last == Some(&part.name)) {
            Some(known) => known.primitives.push(primitive),
            None => meshes.push(Mesh {
                name: named(&part.name),
                primitives: vec![primitive],
                ..Mesh::default()
            }),
        }
        last = Some(&part.name);
    }
    if meshes.is_empty() {
        return Err(fail!("the file has no faces"));
    }
    let doc = &mut context.asset.document;
    let nodes = meshes
        .into_iter()
        .map(|mesh| {
            let name = mesh.name.clone();
            let mesh = doc.push(mesh);
            doc.push(Node {
                name,
                mesh: Some(mesh),
                ..Node::default()
            })
        })
        .collect();
    context.finish(nodes)?;
    context.note("OBJ has no unit: check the size, and use --scale");
    Ok(())
}

impl Lists {
    /// Reads `point/coordinate/normal`. Numbers count from 1, or backwards
    /// from the newest entry when negative.
    fn corner(&self, word: &str) -> Option<Corner> {
        let place = |number: &str, count: usize| -> Option<usize> {
            match number.parse::<i64>().ok()? {
                0 => None,
                back @ ..0 => count.checked_sub(usize::try_from(back.unsigned_abs()).ok()?),
                from_one => usize::try_from(from_one - 1).ok(),
            }
        };
        let mut numbers = word.split('/');
        let point = place(numbers.next()?, self.points.positions.len())?;
        let mut optional = |count: usize| match numbers.next() {
            None | Some("") => Some(None),
            Some(number) => place(number, count).map(Some),
        };
        let coordinate = optional(self.coordinates.len())?;
        Some((point, coordinate, optional(self.normals.len())?))
    }

    fn convert(&self, part: &Part, context: &mut Context) -> Result<Option<gltf_kit::Primitive>> {
        let missing = || fail!("a face uses a value that does not exist");
        let has_coordinates = part.corners.iter().any(|corner| corner.1.is_some());
        let has_normals = part.corners.iter().any(|corner| corner.2.is_some());
        let (mut corners, mut coordinates, mut colors) =
            (Corners::default(), Vec::new(), Vec::new());
        let mut colored = false;
        let mut places = Vec::new();
        let mut start = 0;
        for size in &part.sizes {
            let face = &part.corners[start..start + size];
            start += size;
            places.clear();
            for (point, _, _) in face {
                places.push(*self.points.positions.get(*point).ok_or_else(missing)?);
            }
            for triangle in triangulate(&places) {
                let [a, b, c] = triangle.map(|corner| Vec3::from(places[corner]));
                let flat = (b - a).cross(c - a).to_array();
                for (point, coordinate, normal) in triangle.map(|corner| face[corner]) {
                    corners.points.push(point as u32);
                    if has_coordinates {
                        coordinates.push(match coordinate {
                            Some(at) => *self.coordinates.get(at).ok_or_else(missing)?,
                            None => [0.0; 2],
                        });
                    }
                    if has_normals {
                        corners.normals.push(match normal {
                            Some(at) => *self.normals.get(at).ok_or_else(missing)?,
                            None => flat,
                        });
                    }
                    let color = self.colors[point];
                    colored |= color.is_some();
                    let [r, g, b] = color.unwrap_or([1.0; 3]).map(linear);
                    colors.push([r, g, b, 1.0]);
                }
            }
        }
        if has_coordinates && part.corners.iter().any(|corner| corner.1.is_none()) {
            context.note("some faces have no texture coordinates; theirs are 0");
        }
        if has_normals && part.corners.iter().any(|corner| corner.2.is_none()) {
            context.note("some faces have no normals; theirs are flat");
        }
        if has_coordinates {
            corners.coordinates.push(coordinates);
        }
        if colored {
            corners.colors.push(colors);
        }
        add_primitive(&mut context.asset, &self.points, &corners, part.material)
    }
}

/// The statements of one material by lowercase name.
#[derive(Default)]
struct Definition {
    name: String,
    values: HashMap<String, String>,
}

impl Definition {
    fn text(&self, name: &str) -> Option<&str> {
        let value = self.values.get(name)?;
        (!value.is_empty()).then_some(value.as_str())
    }

    fn number(&self, name: &str) -> Option<f64> {
        // `d` may start with the option -halo.
        let mut words = self.text(name)?.split_whitespace();
        let number = words.find_map(|word| word.parse::<f64>().ok())?;
        number.is_finite().then_some(number)
    }

    /// One number stands for all three channels.
    fn color(&self, name: &str) -> Option<[f64; 3]> {
        let words = self.text(name)?.split_whitespace();
        let numbers: Vec<f64> = words.map_while(|word| word.parse().ok()).collect();
        match numbers[..] {
            [v] => Some([v; 3]),
            [r, g, b, ..] => Some([r, g, b]),
            _ => None,
        }
        .map(|color| color.map(|v| if v > 0.0 { v.min(1.0) } else { 0.0 }))
    }
}

/// Reads the material files of one `mtllib` statement: a name that may hold
/// spaces, or several names.
fn read_materials(names: &str, context: &mut Context, definitions: &mut Vec<Definition>) {
    let mut files: Vec<&str> = vec![names];
    if context.find(names).is_none() {
        let several: Vec<&str> = names.split_whitespace().collect();
        if several.iter().any(|name| context.find(name).is_some()) {
            files = several;
        }
    }
    for name in files {
        let file = context.find(name).and_then(|path| context.open(&path));
        let Some(file) = file else {
            context.note(format!("the material file {name} is missing"));
            continue;
        };
        for (word, rest) in statements(&file) {
            if word == "newmtl" {
                definitions.push(Definition {
                    name: rest,
                    ..Definition::default()
                });
            } else if let Some(definition) = definitions.last_mut() {
                definition.values.insert(word.to_lowercase(), rest);
            }
        }
    }
}

fn material(
    context: &mut Context,
    source: &Definition,
    textures: &mut HashMap<String, Option<Index<Image>>>,
) -> Result<Index<Material>> {
    let dissolve = source
        .number("d")
        .or_else(|| source.number("tr").map(|clear| 1.0 - clear))
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let mut cut = false;
    let color_file = source.text("map_kd");
    let mut base = match color_file {
        Some(file) => picture(context, file, textures)?,
        None => None,
    };
    // A colour next to a texture is usually a leftover grey.
    let color = if base.is_some() {
        [1.0; 3]
    } else {
        source.color("kd").unwrap_or([0.8; 3])
    };
    let mut has_opacity = false;
    if let Some(file) = source.text("map_d") {
        if base.is_some() && color_file.map(file_name) == Some(file_name(file)) {
            has_opacity = true;
        } else if let Some(opacity) = picture(context, file, textures)? {
            // An opacity picture of its own goes into the alpha of the colour.
            let bytes = match base {
                Some(image) => Some(context.asset.image_bytes(image)?.into_owned()),
                None => None,
            };
            let opacity = context.asset.image_bytes(opacity)?.into_owned();
            match texture::add_opacity(bytes.as_deref(), &opacity) {
                Ok((packed, sharp)) => {
                    let name = file_name(color_file.unwrap_or(file));
                    base = Some(context.add_image(name, packed)?);
                    (cut, has_opacity) = (sharp, true);
                }
                Err(error) => context.note(format!("the opacity {file} was skipped: {error}")),
            }
        }
    }
    let roughness = source.number("pr").unwrap_or_else(|| {
        // The Blinn-Phong exponent as roughness.
        let shine = source.number("ns").unwrap_or(0.0).max(0.0);
        (2.0 / (shine + 2.0)).sqrt().sqrt()
    });
    let mut surface = PbrMetallicRoughness {
        base_color_factor: Some([color[0], color[1], color[2], dissolve]),
        metallic_factor: Some(source.number("pm").unwrap_or(0.0).clamp(0.0, 1.0)),
        roughness_factor: Some(roughness.clamp(0.0, 1.0)),
        ..PbrMetallicRoughness::default()
    };
    surface.base_color_texture = base.map(|image| texture_of(context, image));
    let (rough, metal) = (source.text("map_pr"), source.text("map_pm"));
    if rough.is_some() || metal.is_some() {
        let mut read = |file: Option<&str>| -> Result<Option<Vec<u8>>> {
            let Some(file) = file else { return Ok(None) };
            let image = picture(context, file, textures)?;
            Ok(match image {
                Some(image) => Some(context.asset.image_bytes(image)?.into_owned()),
                None => None,
            })
        };
        let (rough, metal) = (read(rough)?, read(metal)?);
        if rough.is_some() || metal.is_some() {
            match texture::pack_roughness_metalness(rough.as_deref(), false, metal.as_deref()) {
                Ok(packed) => {
                    let name = format!("{} roughness metalness", source.name);
                    let image = context.add_image(&name, packed)?;
                    surface.metallic_roughness_texture = Some(texture_of(context, image));
                    if rough.is_some() {
                        surface.roughness_factor = Some(1.0);
                    }
                    if metal.is_some() {
                        surface.metallic_factor = Some(1.0);
                    }
                }
                Err(error) => context.note(format!(
                    "the roughness and metalness of {} were skipped: {error}",
                    source.name
                )),
            }
        }
    }
    let mut result = Material {
        name: named(&source.name),
        pbr_metallic_roughness: Some(surface),
        ..Material::default()
    };
    // Cutting would remove a part that is half clear everywhere.
    if has_opacity && cut && dissolve >= 1.0 {
        result.alpha_mode = Some("MASK".into());
    } else if has_opacity || dissolve < 1.0 {
        result.alpha_mode = Some("BLEND".into());
    }
    let normal = source.text("norm");
    let bump = source.text("map_bump").or(source.text("bump"));
    if let Some(file) = normal.or(bump) {
        if let Some(image) = picture(context, file, textures)? {
            let bytes = context.asset.image_bytes(image)?.into_owned();
            if normal.is_some() || texture::looks_like_normals(&bytes) {
                result.normal_texture = Some(texture_of(context, image));
            } else {
                let depth = texture::BUMP_DEPTH * strength(file);
                match texture::heights_to_normals(&bytes, depth) {
                    Ok(normals) => {
                        let label = format!("{} normals from heights", source.name);
                        let image = context.add_image(&label, normals)?;
                        texture::mark_made(&mut context.asset.document[image]);
                        result.normal_texture = Some(texture_of(context, image));
                        context.note(format!(
                            "the height map {} became a normal map; its strength is a guess",
                            file_name(file)
                        ));
                    }
                    Err(error) => context.note(format!("{file} was skipped: {error}")),
                }
            }
        }
    }
    let mut glow = source.color("ke");
    if let Some(file) = source.text("map_ke") {
        if let Some(image) = picture(context, file, textures)? {
            result.emissive_texture = Some(texture_of(context, image));
            glow = Some([1.0; 3]);
        }
    }
    result.emissive_factor = glow.filter(|color| *color != [0.0; 3]);
    Ok(context.asset.document.push(result))
}

fn texture_of(context: &mut Context, image: Index<Image>) -> TextureInfo {
    let doc = &mut context.asset.document;
    let known = doc.textures.iter().position(|t| t.source == Some(image));
    let index = match known {
        Some(index) => Index::new(index as u32),
        None => doc.push(Texture {
            source: Some(image),
            ..Texture::default()
        }),
    };
    TextureInfo {
        index,
        ..TextureInfo::default()
    }
}

/// The file of a texture statement, which may start with options such as
/// `-bm 0.5`.
fn file_name(statement: &str) -> &str {
    let mut rest = statement.trim();
    while let Some(option) = rest.strip_prefix('-') {
        let mut words = option.splitn(2, char::is_whitespace);
        let name = words.next().unwrap_or_default();
        let mut after = words.next().unwrap_or_default().trim_start();
        let most = match name {
            "o" | "s" | "t" => 3,
            "mm" => 2,
            _ => 1,
        };
        for taken in 0..most {
            let (word, next) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
            // Offsets take one to three numbers.
            if taken > 0 && word.parse::<f32>().is_err() {
                break;
            }
            after = next.trim_start();
        }
        rest = after;
    }
    rest
}

/// The number after `-bm`: how much deeper or flatter a height map is.
fn strength(statement: &str) -> f32 {
    let options = &statement[..statement.len() - file_name(statement).len()];
    let mut words = options.split_whitespace();
    words.find(|word| *word == "-bm");
    let number = words.next().and_then(|word| word.parse().ok());
    number
        .filter(|number: &f32| number.is_finite())
        .unwrap_or(1.0)
}

fn picture(
    context: &mut Context,
    statement: &str,
    known: &mut HashMap<String, Option<Index<Image>>>,
) -> Result<Option<Index<Image>>> {
    let file = file_name(statement);
    let options = statement[..statement.len() - file.len()].trim();
    // Many programs write out `-s 1 1 1 -o 0 0 0`, which changes nothing.
    let mut still = None;
    let mut moves = false;
    for word in options.split_whitespace() {
        match (word, word.parse::<f32>(), still) {
            ("-s", ..) => still = Some(1.0),
            ("-o" | "-t", ..) => still = Some(0.0),
            (_, Ok(number), Some(still)) => moves |= number != still,
            _ => still = None,
        }
    }
    if moves {
        context.note(format!(
            "{file}: the texture options {options} were ignored"
        ));
    }
    if let Some(image) = known.get(file) {
        return Ok(*image);
    }
    let bytes = context.find(file).and_then(|path| context.open(&path));
    let image = match bytes.map(|bytes| context.add_image(file, bytes)) {
        Some(Ok(image)) => Some(image),
        Some(Err(error)) => {
            context.note(format!("the texture {file} cannot be read: {error}"));
            None
        }
        None => {
            context.note(format!("the texture {file} is missing"));
            None
        }
    };
    known.insert(file.to_owned(), image);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::{file_name, strength};

    #[test]
    fn texture_options_are_skipped() {
        assert_eq!(file_name("brick wall.png"), "brick wall.png");
        assert_eq!(file_name("-bm 0.5 bump.png"), "bump.png");
        assert_eq!(file_name("-s 2 2 -o 0.5 0 0 dir\\a.png"), "dir\\a.png");
        assert_eq!(strength("-s 2 2 -bm 0.5 bump.png"), 0.5);
        assert_eq!(strength("-s 2 2 bump.png"), 1.0);
    }
}
