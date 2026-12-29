//! Measuring a model.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use glam::Vec3;
use gltf_kit::{image_size, sniff_image, Asset, Index, Severity};
use schemars::JsonSchema;
use serde::Serialize;

use crate::error::{fail, Result};
use crate::scene::{bounds, mesh_primitives, Scene};
use crate::texture;

/// The most vertices posed to find the size of a model, so that instances
/// in a small file cannot keep the program busy for hours.
const MAX_VERTICES: u64 = 1 << 32;

/// What a model consists of and costs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct Stats {
    /// Triangles the scene draws, each instance counted.
    pub triangles: u64,
    /// Vertices the scene draws, each instance counted.
    pub vertices: u64,
    /// Triangles in the file, each mesh counted once, levels of detail included.
    pub stored_triangles: u64,
    /// Parts drawn one by one: a mesh with two materials counts twice, and
    /// instances (EXT_mesh_gpu_instancing) count once.
    pub draw_calls: u64,
    /// Nodes in the file.
    pub nodes: usize,
    /// Meshes in the file.
    pub meshes: usize,
    /// Materials in the file.
    pub materials: usize,
    /// Size of the posed model along x, y and z, in metres.
    pub size: [f32; 3],
    /// Lowest corner of the posed model.
    pub min: [f32; 3],
    /// Pictures in the file.
    pub images: Vec<ImageStats>,
    /// Skeletons: joints of each.
    pub skins: Vec<usize>,
    /// Morph targets of the mesh with the most.
    pub morph_targets: usize,
    /// Animation clips.
    pub animations: Vec<ClipStats>,
    /// Triangles drawn at each further level of detail (MSFT_lod).
    pub levels: Vec<u64>,
    /// Parts drawn without texture coordinates although their material has textures.
    pub parts_without_coordinates: usize,
    /// Triangles without area.
    pub flat_triangles: u64,
    /// Edges with a triangle on one side only: holes, or the rim of a sheet.
    pub open_edges: u64,
    /// Separate pieces: groups of triangles that share no point.
    pub pieces: usize,
    /// glTF extensions in use.
    pub extensions: Vec<String>,
}

/// One picture.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ImageStats {
    /// Its name or file.
    pub name: String,
    /// Media type, such as `image/png`.
    pub format: String,
    /// Width in pixels, 0 when unknown.
    pub width: u32,
    /// Height in pixels, 0 when unknown.
    pub height: u32,
    /// Encoded size.
    pub bytes: u64,
    /// Whether a material uses it.
    pub used: bool,
}

/// One animation clip.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct ClipStats {
    /// Its name.
    pub name: String,
    /// Length in seconds.
    pub seconds: f64,
    /// Animated properties.
    pub channels: usize,
}

impl Stats {
    /// Measures an asset; compressed geometry is decoded first.
    pub fn new(asset: &Asset) -> Result<Self> {
        let decoded;
        let asset = if asset.is_compressed() {
            let mut copy = asset.clone();
            copy.decompress()?;
            decoded = copy;
            &decoded
        } else {
            asset
        };
        let doc = &asset.document;
        let scene = Scene::new(asset)?;
        let mut stats = Self {
            nodes: doc.nodes.len(),
            meshes: doc.meshes.len(),
            materials: doc.materials.len(),
            skins: doc.skins.iter().map(|skin| skin.joints.len()).collect(),
            extensions: doc.extensions_used.clone(),
            ..Self::default()
        };

        let roles = texture::roles(doc);
        for (index, image) in doc.images.iter().enumerate() {
            let bytes = asset.image_bytes(Index::new(index as u32));
            let bytes = bytes.as_deref().unwrap_or_default();
            let (width, height) = image_size(bytes).unwrap_or_default();
            let name = image.name.clone().or_else(|| {
                let uri = image.uri.as_ref()?;
                (!uri.starts_with("data:")).then(|| uri.clone())
            });
            stats.images.push(ImageStats {
                name: name.unwrap_or_else(|| format!("image {index}")),
                format: sniff_image(bytes).unwrap_or("unknown").to_owned(),
                width,
                height,
                bytes: bytes.len() as u64,
                used: roles.contains_key(&index),
            });
        }

        for (index, clip) in doc.animations.iter().enumerate() {
            let mut seconds: f64 = 0.0;
            for sampler in &clip.samplers {
                let last = asset.read_floats(sampler.input)?;
                seconds = seconds.max(f64::from(last.last().copied().unwrap_or(0.0)));
            }
            stats.animations.push(ClipStats {
                name: clip
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("animation {index}")),
                seconds,
                channels: clip.channels.len(),
            });
        }

        // Triangles and vertices of each primitive, and the shape of each mesh.
        let mut counts: Vec<Vec<(u64, u64)>> = Vec::with_capacity(doc.meshes.len());
        let mut shapes: Vec<Shape> = Vec::with_capacity(doc.meshes.len());
        for mesh in &doc.meshes {
            let mut shape = Shape::default();
            let mut own = Vec::with_capacity(mesh.primitives.len());
            for primitive in &mesh.primitives {
                let indices = asset.read_triangles(primitive)?.unwrap_or_default();
                let vertices = match primitive.attributes.get("POSITION") {
                    Some(position) => {
                        if !indices.is_empty() {
                            shape.add(&asset.read_vectors::<3>(*position)?, &indices);
                        }
                        match indices.is_empty() {
                            true => doc.get(*position)?.count,
                            // Primitives often share one list of vertices.
                            false => indices.iter().collect::<HashSet<_>>().len() as u64,
                        }
                    }
                    None => 0,
                };
                stats.stored_triangles += indices.len() as u64 / 3;
                stats.morph_targets = stats.morph_targets.max(primitive.targets.len());
                own.push((indices.len() as u64 / 3, vertices));
            }
            counts.push(own);
            shapes.push(shape);
        }

        let mut corners = None;
        // Triangles of each draw at its first and its further levels.
        let mut drawn: Vec<(u64, Vec<u64>)> = Vec::new();
        // All instances of a node follow each other.
        let mut last_node = None;
        for draw in &scene.draws {
            let Some(own) = counts.get(draw.mesh) else {
                continue;
            };
            if last_node.replace(draw.node) != Some(draw.node) {
                stats.draw_calls += own.len() as u64;
            }
            let triangles: u64 = own.iter().map(|(triangles, _)| triangles).sum();
            stats.triangles += triangles;
            stats.vertices += own.iter().map(|(_, vertices)| vertices).sum::<u64>();
            if stats.vertices > MAX_VERTICES {
                return Err(fail!("the scene draws more than {MAX_VERTICES} vertices"));
            }
            let shape = &mut shapes[draw.mesh];
            stats.flat_triangles += shape.flat;
            let (open, pieces) = shape.topology();
            stats.open_edges += open;
            stats.pieces += pieces;

            let levels = lods(asset, draw.node);
            let levels = levels.iter().map(|mesh| {
                let own = mesh.and_then(|mesh| counts.get(mesh));
                own.map_or(0, |own| own.iter().map(|(triangles, _)| triangles).sum())
            });
            drawn.push((triangles, levels.collect::<Vec<u64>>()));

            for primitive in mesh_primitives(doc, draw.mesh) {
                let material = primitive.material.and_then(|m| doc.materials.get(m.get()));
                let textured = material.is_some_and(|material| {
                    serde_json::to_string(material).is_ok_and(|text| text.contains("Texture\":{"))
                });
                if textured && !primitive.attributes.contains_key("TEXCOORD_0") {
                    stats.parts_without_coordinates += 1;
                }
                let points = scene.posed(asset, draw, primitive)?;
                if let Some((low, high)) = bounds(points) {
                    let (l, h) = corners.unwrap_or((low, high));
                    corners = Some((low.min(l), high.max(h)));
                }
            }
        }
        let most = drawn.iter().map(|(_, levels)| levels.len()).max();
        stats.levels = (0..most.unwrap_or(0))
            .map(|level| {
                // A mesh with fewer levels stays at its last one.
                let at = |(first, levels): &(u64, Vec<u64>)| {
                    levels
                        .get(level)
                        .or(levels.last())
                        .copied()
                        .unwrap_or(*first)
                };
                drawn.iter().map(at).sum()
            })
            .collect();
        if let Some((low, high)) = corners {
            stats.min = low.to_array();
            stats.size = (high - low).to_array();
        }
        Ok(stats)
    }

    /// The longest side of the largest picture a material uses.
    pub fn largest_texture(&self) -> u32 {
        let used = self.images.iter().filter(|image| image.used);
        used.map(|image| image.width.max(image.height))
            .max()
            .unwrap_or(0)
    }
}

/// The meshes of the further levels of detail of a node.
fn lods(asset: &Asset, node: usize) -> Vec<Option<usize>> {
    let doc = &asset.document;
    let ids = doc.nodes[node]
        .extensions
        .get("MSFT_lod")
        .and_then(|payload| payload.get("ids")?.as_array());
    ids.into_iter()
        .flatten()
        .filter_map(|id| doc.nodes.get(id.as_u64()? as usize))
        .map(|node| node.mesh.map(Index::get))
        .collect()
}

/// The triangles of a mesh by place, so that seams in texture coordinates do
/// not count as holes.
#[derive(Default)]
struct Shape {
    points: HashMap<[u32; 3], u32>,
    triangles: Vec<[u32; 3]>,
    flat: u64,
    topology: Option<(u64, usize)>,
}

impl Shape {
    fn add(&mut self, positions: &[[f32; 3]], indices: &[u32]) {
        for corners in indices.as_chunks::<3>().0 {
            let mut triangle = [0; 3];
            for (slot, index) in triangle.iter_mut().zip(corners) {
                let Some(position) = positions.get(*index as usize) else {
                    return;
                };
                let next = self.points.len() as u32;
                let place = position.map(|v| (v + 0.0).to_bits());
                *slot = *self.points.entry(place).or_insert(next);
            }
            let [a, b, c] = triangle;
            if a == b || b == c || c == a {
                self.flat += 1;
                continue;
            }
            self.triangles.push(triangle);
            // Three corners in a line have no area either, but they do close
            // the gap between their neighbours.
            let [a, b, c] =
                corners.map(|index| Vec3::from_array(positions[index as usize]).as_dvec3());
            let longest = (b - a).length().max((c - b).length()).max((a - c).length());
            if (b - a).cross(c - a).length() <= longest * longest * 1e-7 {
                self.flat += 1;
            }
        }
    }

    /// Open edges and separate pieces.
    fn topology(&mut self) -> (u64, usize) {
        if let Some(known) = self.topology {
            return known;
        }
        let mut edges: HashMap<(u32, u32), u32> = HashMap::new();
        for [a, b, c] in &self.triangles {
            for (x, y) in [(a, b), (b, c), (c, a)] {
                *edges.entry((*x.min(y), *x.max(y))).or_default() += 1;
            }
        }
        let open = edges.values().filter(|count| **count == 1).count() as u64;
        let labels = pieces(self.points.len(), self.triangles.iter().copied());
        let used: BTreeSet<u32> = self
            .triangles
            .iter()
            .map(|t| labels[t[0] as usize])
            .collect();
        self.topology = Some((open, used.len()));
        (open, used.len())
    }
}

/// Labels points so that points connected by triangles share a label.
pub(crate) fn pieces(points: usize, triangles: impl Iterator<Item = [u32; 3]>) -> Vec<u32> {
    fn find(parents: &mut [u32], mut point: u32) -> u32 {
        while parents[point as usize] != point {
            let parent = parents[point as usize];
            parents[point as usize] = parents[parent as usize];
            point = parent;
        }
        point
    }
    let mut parents: Vec<u32> = (0..points as u32).collect();
    for [a, b, c] in triangles {
        for (x, y) in [(a, b), (b, c)] {
            let (x, y) = (find(&mut parents, x), find(&mut parents, y));
            parents[x.max(y) as usize] = x.min(y);
        }
    }
    (0..points as u32)
        .map(|point| find(&mut parents, point))
        .collect()
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [x, y, z] = self.size;
        writeln!(
            f,
            "triangles   {} drawn, {} stored",
            self.triangles, self.stored_triangles
        )?;
        writeln!(f, "vertices    {}", self.vertices)?;
        writeln!(f, "draw calls  {}", self.draw_calls)?;
        writeln!(f, "size        {x:.3} x {y:.3} x {z:.3} m")?;
        writeln!(
            f,
            "contents    {} nodes, {} meshes, {} materials",
            self.nodes, self.meshes, self.materials
        )?;
        writeln!(
            f,
            "surface     {} pieces, {} open edges, {} flat triangles",
            self.pieces, self.open_edges, self.flat_triangles
        )?;
        if !self.levels.is_empty() {
            let levels: Vec<String> = self.levels.iter().map(u64::to_string).collect();
            writeln!(f, "levels      {} triangles", levels.join(", "))?;
        }
        if !self.skins.is_empty() {
            let joints: Vec<String> = self.skins.iter().map(usize::to_string).collect();
            writeln!(f, "skins       {} joints", joints.join(", "))?;
        }
        if self.morph_targets > 0 {
            writeln!(f, "morphs      {} targets", self.morph_targets)?;
        }
        for clip in &self.animations {
            writeln!(
                f,
                "animation   {} ({:.2} s, {} channels)",
                clip.name, clip.seconds, clip.channels
            )?;
        }
        for image in self.images.iter().take(12) {
            writeln!(
                f,
                "image       {} ({} x {} {}, {}{})",
                image.name,
                image.width,
                image.height,
                image.format.trim_start_matches("image/"),
                size(image.bytes),
                if image.used { "" } else { ", unused" }
            )?;
        }
        if let more @ 1.. = self.images.len().saturating_sub(12) {
            writeln!(f, "image       {more} more, shown with --json")?;
        }
        if !self.extensions.is_empty() {
            writeln!(f, "extensions  {}", self.extensions.join(", "))?;
        }
        Ok(())
    }
}

/// A byte count for people.
pub fn size(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} B"),
        1000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        _ => format!("{:.2} MB", bytes as f64 / 1e6),
    }
}

/// The problems of the validator worth showing, worst first: errors and
/// warnings, repeated ones counted.
pub fn problems(asset: &Asset) -> (usize, Vec<String>) {
    let report = asset.validate();
    let errors = report.count(Severity::Error);
    let mut seen: Vec<(String, String, usize)> = Vec::new();
    for severity in [Severity::Error, Severity::Warning] {
        for issue in report
            .issues
            .iter()
            .filter(|issue| issue.severity == severity)
        {
            match seen.iter_mut().find(|(code, ..)| code == issue.code) {
                Some((.., count)) => *count += 1,
                None => seen.push((issue.code.to_owned(), issue.to_string(), 1)),
            }
        }
    }
    let texts = seen
        .into_iter()
        .map(|(_, text, count)| match count {
            1 => text,
            _ => format!("{text} (and {} more)", count - 1),
        })
        .collect();
    (errors, texts)
}
