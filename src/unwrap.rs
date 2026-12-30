//! `unwrap`: texture coordinates without overlaps, for all meshes in one
//! picture.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use clap::Args;
use glam::{Vec2, Vec3};
use gltf_kit::{Asset, Material, Primitive};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uvunwrap::{Density, MeshInput, Options, Packing};

use crate::commands::{notes, Access, Cost, Reading};
use crate::edit::{is_flat, mesh_scales, places, Opened, Part, Slot};
use crate::error::{fail, Result};
use crate::scene::Scene;

/// The largest picture, in pixels on a side.
pub(crate) const MAX_SIZE: u32 = 8192;

/// Options of `unwrap`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Unwrap {
    /// The model to read.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf with separate data, or .usdz.
    pub output: PathBuf,
    /// Side of the square picture the coordinates are made for, 1024 unless
    /// given.
    #[arg(long, value_name = "PIXELS")]
    #[serde(default)]
    pub size: Option<u32>,
    /// Empty pixels around each piece of the surface. Unless given, one for
    /// every 256 pixels of the picture, fewer when most pieces are small, and
    /// at least 2.
    #[arg(long, value_name = "PIXELS")]
    #[serde(default)]
    pub padding: Option<u32>,
    /// The set to write in every part: 0 for textures, 1 for light maps.
    /// Without it, parts that have no coordinates get set 0; when all have
    /// some, all get the first set from 1 on that no texture uses.
    #[arg(long, value_name = "SET", value_parser = clap::value_parser!(u8).range(0..=1))]
    #[serde(default)]
    pub uv: Option<u8>,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `unwrap`.
#[derive(Debug, Clone, Serialize)]
pub struct Unwrapped {
    /// The file written.
    pub output: PathBuf,
    /// The input.
    pub before: Cost,
    /// The output.
    pub after: Cost,
    /// The set of texture coordinates written.
    pub uv: u8,
    /// Parts that got new coordinates.
    pub parts: usize,
    /// Parts that kept what they had.
    pub parts_kept: usize,
    /// How they lie in the picture.
    #[serde(flatten)]
    pub atlas: AtlasReport,
    /// Remarks.
    pub notes: Vec<String>,
}

/// How a surface lies in a picture.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct AtlasReport {
    /// Pixels on a side.
    pub size: u32,
    /// Empty pixels around each piece.
    pub padding: u32,
    /// Pieces the surface was cut into.
    pub charts: u32,
    /// Share of the picture they cover.
    pub coverage: f32,
    /// Pixels along one metre of the surface.
    pub pixels_per_metre: f32,
}

impl fmt::Display for AtlasReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "atlas       {} px, {} pieces with {} px around them, {:.0} % covered, {:.1} px per metre",
            self.size,
            self.charts,
            self.padding,
            self.coverage * 100.0,
            self.pixels_per_metre
        )
    }
}

impl Unwrap {
    /// Unwraps a model.
    pub fn run(&self, access: &Access) -> Result<Unwrapped> {
        if self.uv.is_some_and(|set| set > 1) {
            return Err(fail!("the set of texture coordinates must be 0 or 1"));
        }
        let size = self.size.unwrap_or(1024);
        check_size(size, self.padding)?;
        let mut opened = Opened::new(access, &self.reading, &self.input, &self.output)?;
        let asset = &mut opened.asset;
        // Meshes that nothing draws would take room and be gone on saving.
        asset.prune()?;
        let scene = Scene::new(asset)?;
        let scales = mesh_scales(asset, &scene)?;

        let mut parts: Vec<(usize, usize, Part)> = Vec::new();
        for (mesh, shape) in asset.document.meshes.iter().enumerate() {
            for (index, primitive) in shape.primitives.iter().enumerate() {
                if let Some(part) = Part::read(asset, primitive)? {
                    parts.push((mesh, index, part));
                }
            }
        }
        let has = |part: &Part, set: u8| {
            let slot = Slot::attribute(&format!("TEXCOORD_{set}"));
            part.streams.iter().any(|stream| stream.slot == slot)
        };
        let all = parts.len();
        let missing = parts.iter().any(|(.., part)| !has(part, 0));
        if self.uv.is_none() && missing {
            parts.retain(|(.., part)| !has(part, 0));
        }
        if parts.is_empty() {
            return Err(fail!("the model has no triangles to unwrap"));
        }
        // What the textures of each part use, and its normal maps.
        let mut used = Vec::with_capacity(parts.len());
        for (mesh, index, _) in &parts {
            let primitive = &asset.document.meshes[*mesh].primitives[*index];
            let materials = materials(asset, primitive);
            let mut normals = sets_used(&materials, true)?;
            if normals.is_empty() {
                normals.insert(0);
            }
            used.push((sets_used(&materials, false)?, normals));
        }
        let is_used = |set: u8| {
            let users = used.iter();
            users
                .filter(|(all, _)| all.contains(&u32::from(set)))
                .count()
        };
        let set = match self.uv {
            Some(set) => set,
            None if missing => 0,
            None => (1..=u8::MAX)
                .find(|set| is_used(*set) == 0)
                .ok_or_else(|| fail!("textures use all sets of coordinates"))?,
        };
        let shapes: Vec<Shape> = parts
            .iter()
            .map(|(mesh, _, part)| Shape {
                positions: &part.positions,
                indices: &part.indices,
                scale: scales[*mesh] as f32,
                seams: None,
            })
            .collect();
        let atlas = lay_out(&shapes, size, self.padding)?;

        let mut replaced = false;
        let layouts = atlas.layouts.iter().zip(&used);
        for ((mesh, index, part), (layout, (_, normals))) in parts.iter_mut().zip(layouts) {
            replaced |= has(part, set);
            let vertices: Vec<u32> = layout.vertices.iter().map(|(vertex, _)| *vertex).collect();
            let coordinates: Vec<[f32; 2]> = layout.vertices.iter().map(|(_, uv)| *uv).collect();
            part.pick(&vertices);
            part.indices.clone_from(&layout.indices);
            if normals.contains(&u32::from(set)) {
                // Tangents follow the coordinates that are gone.
                part.remove("TANGENT");
            }
            // glTF does not allow a set without those before it.
            for lower in 0..=set {
                if lower == set || !has(part, lower) {
                    part.set(Slot::attribute(&format!("TEXCOORD_{lower}")), &coordinates);
                }
            }
            part.write(asset, *mesh, *index)?;
        }

        let mut remarks = atlas.notes;
        if replaced {
            remarks.push(
                "coordinates that were there were replaced; textures made for them no longer fit"
                    .into(),
            );
        }
        if is_used(set) > 0 && self.uv.is_some() {
            remarks.push(format!(
                "textures of {} parts use set {set}, which is now a different one",
                is_used(set)
            ));
        }
        if self.uv.is_none() && set > 1 {
            remarks.push(format!(
                "textures use the sets up to {}, so the new coordinates are set {set}",
                set - 1
            ));
        }
        let mut drawn = vec![0usize; asset.document.meshes.len()];
        for draw in &scene.draws {
            drawn[draw.mesh] += 1;
        }
        let shared = parts
            .iter()
            .map(|part| part.0)
            .filter(|mesh| drawn[*mesh] > 1);
        let shared: std::collections::BTreeSet<usize> = shared.collect();
        if !shared.is_empty() {
            remarks.push(format!(
                "{} meshes are drawn several times; their copies share one place in the picture, \
                 so a light map needs an offset for each copy",
                shared.len()
            ));
        }
        opened.notes.extend(remarks);
        let written = parts.len();
        let (output, before, after, notes) = opened.save(access)?;
        Ok(Unwrapped {
            output,
            before,
            after,
            uv: set,
            parts: written,
            parts_kept: all - written,
            atlas: atlas.report,
            notes,
        })
    }
}

impl fmt::Display for Unwrapped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "wrote {}", self.output.display())?;
        write!(f, "coordinates set {} of {} parts", self.uv, self.parts)?;
        match self.parts_kept {
            0 => writeln!(f)?,
            kept => writeln!(f, ", {kept} parts kept theirs")?,
        }
        write!(f, "{}", self.atlas)?;
        let (a, b) = (&self.before, &self.after);
        writeln!(f, "vertices    {} -> {}", a.vertices, b.vertices)?;
        notes(f, &self.notes)
    }
}

/// Refuses sizes that make no picture, or one of gigabytes.
pub(crate) fn check_size(size: u32, padding: Option<u32>) -> Result<()> {
    if !(16..=MAX_SIZE).contains(&size) {
        return Err(fail!("the size must be from 16 to {MAX_SIZE} pixels"));
    }
    if padding.is_some_and(|padding| padding > size / 8) {
        return Err(fail!("the padding must be at most an eighth of the size"));
    }
    Ok(())
}

/// Triangles to lay flat.
#[derive(Clone, Copy)]
pub(crate) struct Shape<'a> {
    pub positions: &'a [[f32; 3]],
    pub indices: &'a [u32],
    /// Scale it is drawn at.
    pub scale: f32,
    /// Edges to cut, from each corner to the next.
    pub seams: Option<&'a [[bool; 3]]>,
}

/// A shape laid flat: the same triangles with other vertices.
pub(crate) struct Layout {
    /// The vertex each one comes from, and its texture coordinates.
    pub vertices: Vec<(u32, [f32; 2])>,
    pub indices: Vec<u32>,
}

/// The sets of coordinates the textures of some materials use; of all their
/// textures or only the normal maps.
fn sets_used(materials: &[&Material], only_normals: bool) -> Result<BTreeSet<u32>> {
    fn walk(value: &Value, only_normals: bool, sets: &mut BTreeSet<u32>) {
        for (name, value) in value.as_object().into_iter().flatten() {
            let is_texture = name.ends_with("Texture") && value.get("index").is_some();
            if !is_texture {
                if name != "extras" {
                    walk(value, only_normals, sets);
                }
            } else if !only_normals || name.to_lowercase().ends_with("normaltexture") {
                let moved = value.pointer("/extensions/KHR_texture_transform/texCoord");
                let set = moved.or(value.get("texCoord")).and_then(Value::as_u64);
                sets.extend(u32::try_from(set.unwrap_or(0)));
            }
        }
    }
    let mut sets = BTreeSet::new();
    for material in materials {
        let value = serde_json::to_value(material);
        let value = value.map_err(|error| fail!("a material cannot be read: {error}"))?;
        walk(&value, only_normals, &mut sets);
    }
    Ok(sets)
}

/// The materials of a primitive, those of its variants too.
fn materials<'a>(asset: &'a Asset, primitive: &Primitive) -> Vec<&'a Material> {
    let own = primitive.material.map(|index| index.raw() as usize);
    let variants = primitive.extensions.get("KHR_materials_variants");
    let mappings = variants.and_then(|variants| variants.get("mappings")?.as_array());
    let mapped = mappings.into_iter().flatten();
    let mapped = mapped.filter_map(|mapping| mapping.get("material")?.as_u64());
    let all = own
        .into_iter()
        .chain(mapped.map(|material| material as usize));
    all.filter_map(|index| asset.document.materials.get(index))
        .collect()
}

/// Shapes in one picture.
pub(crate) struct Atlas {
    pub layouts: Vec<Layout>,
    pub report: AtlasReport,
    pub notes: Vec<String>,
}

/// The one with the most pixels per metre of those that fit in one picture.
fn densest(atlases: &[Option<uvunwrap::Atlas>]) -> Option<&uvunwrap::Atlas> {
    let fitting = atlases.iter().flatten();
    let fitting = fitting.filter(|atlas| atlas.page_count <= 1);
    fitting.reduce(|best, atlas| {
        if atlas.texels_per_unit > best.texels_per_unit {
            atlas
        } else {
            best
        }
    })
}

/// Unwraps meshes with `generate`. The solver breaks on very few pieces, which
/// depends on the order of their triangles, so they are tried in the opposite
/// order then.
fn steadily(
    meshes: &[MeshInput],
    generate: impl Fn(&[MeshInput]) -> Result<uvunwrap::Atlas>,
) -> Result<uvunwrap::Atlas> {
    let run = |meshes: &[MeshInput]| catch_unwind(AssertUnwindSafe(|| generate(meshes)));
    if let Ok(result) = run(meshes) {
        return result;
    }
    type Turned = (Vec<u32>, Option<Vec<[bool; 3]>>);
    let turned: Vec<Turned> = meshes
        .iter()
        .map(|mesh| {
            let triangles = mesh.indices.as_chunks::<3>().0.iter().rev();
            let seams = mesh.seams.map(|s| s.iter().rev().copied().collect());
            (triangles.flatten().copied().collect(), seams)
        })
        .collect();
    let again: Vec<MeshInput> = meshes
        .iter()
        .zip(&turned)
        .map(|(mesh, (indices, seams))| MeshInput {
            indices,
            seams: seams.as_deref(),
            ..*mesh
        })
        .collect();
    let failed = |_| Err(fail!("the surface could not be laid flat"));
    let mut atlas = run(&again).unwrap_or_else(failed)?;
    for mesh in &mut atlas.meshes {
        let triangles = mesh.indices.as_chunks::<3>().0.iter().rev();
        mesh.indices = triangles.flatten().copied().collect();
    }
    Ok(atlas)
}

/// Sorts the triangles of a shape into layers, such as the front and the back
/// of a sheet: where more than two triangles share an edge, the solver would
/// cut them all apart. Those that go on from each other with the same facing
/// stay together. Gives the layer of each triangle; empty when there is one.
fn layers(shape: &Shape) -> Vec<usize> {
    /// An edge, a triangle at it, the corner across, and whether the triangle
    /// runs along the edge or against it.
    type User = ((u32, u32), usize, u32, bool);
    fn root(parents: &mut [usize], mut index: usize) -> usize {
        while parents[index] != index {
            parents[index] = parents[parents[index]];
            index = parents[index];
        }
        index
    }
    let first = places(shape.positions);
    let triangles = shape.indices.as_chunks::<3>().0;
    let corner = |vertex: u32| Vec3::from_array(shape.positions[vertex as usize]);
    let mut users: Vec<User> = Vec::with_capacity(shape.indices.len());
    for (index, corners) in triangles.iter().enumerate() {
        let [a, b, c] = corners.map(|vertex| first[vertex as usize]);
        if is_flat([a, b, c].map(corner)) {
            continue;
        }
        for (from, to, across) in [(a, b, c), (b, c, a), (c, a, b)] {
            users.push(((from.min(to), from.max(to)), index, across, from < to));
        }
    }
    users.sort_unstable();
    let edges = || users.chunk_by(|a, b| a.0 == b.0);
    // A fan of very many would come to as many layers, and stays as it is.
    let crowded = || edges().filter(|users| (3..=64).contains(&users.len()));
    if crowded().next().is_none() {
        return Vec::new();
    }
    // The way each triangle leaves the edge.
    let away = |((from, to), _, across, _): User| {
        let along = (corner(to) - corner(from)).as_dvec3();
        let way = (corner(across) - corner(from)).as_dvec3();
        way.reject_from(along).normalize_or_zero()
    };
    let mut parents: Vec<usize> = (0..triangles.len()).collect();
    for users in edges() {
        if let [a, b] = users {
            // A sheet may turn back into its other side here.
            if away(*a).dot(away(*b)) < 0.99 {
                let (a, b) = (root(&mut parents, a.1), root(&mut parents, b.1));
                parents[a.max(b)] = a.min(b);
            }
        }
    }
    for users in crowded() {
        let ways: Vec<_> = users.iter().map(|user| away(*user)).collect();
        let mut pairs = Vec::new();
        for (i, a) in users.iter().enumerate() {
            for (j, b) in users.iter().enumerate().skip(i + 1) {
                let bend = ways[i].dot(ways[j]);
                if a.3 != b.3 && bend < 0.5 {
                    pairs.push((bend, i, j));
                }
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
        let mut taken = vec![false; users.len()];
        for (_, i, j) in pairs {
            if !taken[i] && !taken[j] {
                (taken[i], taken[j]) = (true, true);
                let (a, b) = (
                    root(&mut parents, users[i].1),
                    root(&mut parents, users[j].1),
                );
                parents[a.max(b)] = a.min(b);
            }
        }
    }
    // Pieces that meet at such an edge go into different layers.
    let mut others: HashMap<usize, HashSet<usize>> = HashMap::new();
    for users in crowded() {
        let mut pieces: Vec<usize> = users
            .iter()
            .map(|user| root(&mut parents, user.1))
            .collect();
        pieces.sort_unstable();
        pieces.dedup();
        for (i, a) in pieces.iter().enumerate() {
            // Each needs to know only those before it.
            others.entry(*a).or_default().extend(&pieces[..i]);
        }
    }
    let mut layers = vec![0; triangles.len()];
    for index in 0..triangles.len() {
        let piece = root(&mut parents, index);
        if piece < index {
            layers[index] = layers[piece];
        } else if let Some(others) = others.get(&index) {
            let taken: HashSet<usize> = others.iter().map(|other| layers[*other]).collect();
            layers[index] = (0..).find(|layer| !taken.contains(layer)).unwrap_or(0);
        }
    }
    if layers.iter().all(|layer| *layer == 0) {
        layers.clear();
    }
    layers
}

/// One layer of a shape as a shape of its own.
struct Sheet {
    /// The vertices and triangles of the shape it consists of.
    vertices: Vec<u32>,
    triangles: Vec<usize>,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    seams: Option<Vec<[bool; 3]>>,
}

impl Sheet {
    fn new(shape: &Shape, triangles: Vec<usize>) -> Self {
        let corners = shape.indices.as_chunks::<3>().0;
        let mut numbers: HashMap<u32, u32> = HashMap::new();
        let mut vertices = Vec::new();
        let indices = triangles.iter().flat_map(|index| corners[*index]);
        let indices = indices.map(|vertex| {
            *numbers.entry(vertex).or_insert_with(|| {
                vertices.push(vertex);
                vertices.len() as u32 - 1
            })
        });
        let indices: Vec<u32> = indices.collect();
        let seams = shape.seams;
        let seams = seams.map(|seams| triangles.iter().map(|index| seams[*index]).collect());
        Self {
            positions: vertices
                .iter()
                .map(|vertex| shape.positions[*vertex as usize])
                .collect(),
            vertices,
            triangles,
            indices,
            seams,
        }
    }
}

/// Lays shapes flat in one square picture without overlaps.
pub(crate) fn lay_out(shapes: &[Shape], size: u32, padding: Option<u32>) -> Result<Atlas> {
    let sheets: Vec<Vec<Sheet>> = shapes
        .iter()
        .map(|shape| {
            let layers = layers(shape);
            let count = layers.iter().max().map_or(0, |last| last + 1);
            let mut lists = vec![Vec::new(); count];
            for (index, layer) in layers.into_iter().enumerate() {
                lists[layer].push(index);
            }
            let lists = lists.into_iter();
            lists.map(|list| Sheet::new(shape, list)).collect()
        })
        .collect();
    if sheets.iter().all(Vec::is_empty) {
        return lay_out_layers(shapes, size, padding);
    }
    let mut all = Vec::new();
    for (shape, sheets) in shapes.iter().zip(&sheets) {
        if sheets.is_empty() {
            all.push(*shape);
        }
        all.extend(sheets.iter().map(|sheet| Shape {
            positions: &sheet.positions,
            indices: &sheet.indices,
            scale: shape.scale,
            seams: sheet.seams.as_deref(),
        }));
    }
    let atlas = lay_out_layers(&all, size, padding)?;
    let mut done = atlas.layouts.into_iter();
    let mut layouts = Vec::with_capacity(shapes.len());
    for (shape, sheets) in shapes.iter().zip(&sheets) {
        if sheets.is_empty() {
            layouts.extend(done.next());
            continue;
        }
        let mut whole = Layout {
            vertices: Vec::new(),
            indices: vec![0; shape.indices.len()],
        };
        for (sheet, layout) in sheets.iter().zip(done.by_ref()) {
            let start = whole.vertices.len() as u32;
            let vertices = layout.vertices.iter();
            let vertices = vertices.map(|(vertex, uv)| (sheet.vertices[*vertex as usize], *uv));
            whole.vertices.extend(vertices);
            let corners = layout.indices.as_chunks::<3>().0;
            for (index, corners) in sheet.triangles.iter().zip(corners) {
                let place = &mut whole.indices[index * 3..index * 3 + 3];
                place.copy_from_slice(&corners.map(|corner| start + corner));
            }
        }
        layouts.push(whole);
    }
    Ok(Atlas { layouts, ..atlas })
}

/// Triangles that have an area but got less than a pixel of the picture.
fn lost(shapes: &[Shape], atlas: &uvunwrap::Atlas) -> usize {
    let page = Vec2::new(atlas.width as f32, atlas.height as f32);
    let mut areas = vec![0.0; atlas.chart_count as usize];
    let mut own = Vec::new();
    for (shape, mesh) in shapes.iter().zip(&atlas.meshes) {
        let corners = shape.indices.as_chunks::<3>().0;
        for (corners, places) in corners.iter().zip(mesh.indices.as_chunks::<3>().0) {
            let points = corners.map(|vertex| Vec3::from_array(shape.positions[vertex as usize]));
            if is_flat(points) {
                continue;
            }
            let [a, b, c] = places.map(|place| {
                let place = &mesh.vertices[place as usize];
                (Vec2::from_array(place.uv) * page, place.chart)
            });
            let area = f64::from((b.0 - a.0).perp_dot(c.0 - a.0).abs()) / 2.0;
            let chart = a.1.map(|chart| chart as usize);
            let chart = chart.filter(|chart| *chart < areas.len());
            if let Some(chart) = chart {
                areas[chart] += area;
            }
            own.push((chart, area));
        }
    }
    let is_lost = |(chart, area): &&(Option<usize>, f64)| {
        *area == 0.0 || chart.is_none_or(|chart| areas[chart] < 1.0)
    };
    own.iter().filter(is_lost).count()
}

/// [`lay_out`] for shapes that are one layer each.
fn lay_out_layers(shapes: &[Shape], size: u32, padding: Option<u32>) -> Result<Atlas> {
    /// Fitting pieces into the gaps between others takes time with every one.
    const MANY: u32 = 2000;
    /// With more triangles only the likelier way to cut is tried.
    const LARGE: usize = 200_000;
    let mut notes = Vec::new();
    // Vertices at one place become one: where they are split for a texture
    // seam or a hard edge, the surface need not be cut. The shape decides,
    // and `seams`. Now and then the split ones make pieces that fit better.
    let welded: Vec<Vec<u32>> = shapes
        .iter()
        .map(|shape| {
            let first = places(shape.positions);
            let corners = shape.indices.iter();
            corners.map(|index| first[*index as usize]).collect()
        })
        .collect();
    let split: Vec<Vec<u32>> = shapes.iter().map(|shape| shape.indices.to_vec()).collect();
    let triangles: usize = split.iter().map(|indices| indices.len() / 3).sum();
    let mut ways = vec![&welded];
    if triangles <= LARGE && split != welded {
        ways.push(&split);
    }
    let lay = |corners: &Vec<Vec<u32>>, packing, padding, with_seams| {
        let meshes: Vec<MeshInput> = shapes
            .iter()
            .zip(corners)
            .map(|(shape, indices)| MeshInput {
                scale: shape.scale,
                seams: shape.seams.filter(|_| with_seams),
                ..MeshInput::new(shape.positions, indices)
            })
            .collect();
        let options = Options {
            density: Density::Auto { page_size: size },
            padding,
            packing,
            ..Options::default()
        };
        steadily(&meshes, |meshes| {
            uvunwrap::generate(meshes, &options).map_err(|error| fail!("{error}"))
        })
    };
    // Several ways at the same time; `None` for one that fails.
    let compare = |ways: &[&Vec<Vec<u32>>], packing, padding, with_seams| {
        let results = std::thread::scope(|scope| {
            let start = |way| scope.spawn(move || lay(way, packing, padding, with_seams));
            let runs: Vec<_> = ways.iter().copied().map(start).collect();
            let results = runs.into_iter().map(|run| run.join());
            let failed = |_| Err(fail!("the surface could not be laid flat"));
            let results = results.map(|result| result.unwrap_or_else(failed));
            results.collect::<Vec<_>>()
        });
        let mut atlases = Vec::with_capacity(results.len());
        let mut reason = None;
        for result in results {
            match result {
                Ok(atlas) => atlases.push(Some(atlas)),
                Err(error) => {
                    atlases.push(None);
                    reason = Some(error);
                }
            }
        }
        match reason {
            Some(error) if atlases.iter().all(Option::is_none) => Err(error),
            _ => Ok(atlases),
        }
    };

    let wanted = padding.unwrap_or((size / 256).max(2));
    let mut around = wanted;
    let mut with_seams = shapes.iter().any(|shape| shape.seams.is_some());
    let mut atlas = loop {
        let atlases = compare(&ways, Packing::Fast, around, with_seams)?;
        let pieces = atlases.iter().flatten().map(|atlas| atlas.chart_count);
        let pieces = pieces.min();
        let count = |atlas: &Option<_>| atlas.as_ref().map(|a: &uvunwrap::Atlas| a.chart_count);
        let mut counts = atlases.iter().map(count);
        if let Some(atlas) = densest(&atlases) {
            let atlas = atlas.clone();
            let many = atlas.chart_count > MANY;
            ways.retain(|_| {
                let count = counts.next().flatten();
                count.is_some_and(|n| n <= MANY || (many && n == atlas.chart_count))
            });
            break atlas;
        }
        // Too many pieces for one picture.
        if with_seams {
            with_seams = false;
        } else if padding.is_none() && around > 1 {
            around /= 2;
        } else {
            return Err(fail!(
                "the surface falls into {} pieces, too many for {size} pixels with {around} \
                 around each; simplify the model, repair it, or give a larger size{}",
                pieces.unwrap_or(0),
                if around > 1 {
                    " or a smaller padding"
                } else {
                    ""
                }
            ));
        }
    };
    // Around small pieces the gaps would take more of the picture than the
    // pieces do.
    let covered = f64::from(atlas.utilization) * f64::from(atlas.width) * f64::from(atlas.height);
    let side = (covered / f64::from(atlas.chart_count.max(1))).sqrt();
    let narrow = ((side / 4.0) as u32).max(2);
    let small = padding.is_none() && around == wanted && narrow < wanted;
    if around < wanted {
        notes.push(format!(
            "only {around} px are left around each piece, {wanted} did not fit"
        ));
    }
    let many = atlas.chart_count > MANY;
    if small || !many {
        let packing = if many { Packing::Fast } else { Packing::Shape };
        let next = if small { narrow } else { around };
        let atlases = compare(&ways, packing, next, with_seams)?;
        // The slower way is not always the denser one.
        let other = densest(&atlases);
        if let Some(other) = other.filter(|a| a.texels_per_unit > atlas.texels_per_unit) {
            atlas = other.clone();
            if small {
                around = narrow;
                notes.push(format!(
                    "most pieces are small, so {around} px are left around each instead of \
                     {wanted}; --padding sets the number"
                ));
            }
        }
    }

    if atlas.chart_count == 0 {
        return Err(fail!(
            "the triangles have no area, or too little for the size of the model, so there is \
             nothing to unwrap"
        ));
    }
    let lost = lost(shapes, &atlas);
    if lost > 0 {
        notes.push(format!(
            "{lost} triangles are too small to show in {size} pixels"
        ));
    }

    // The page is cut to the height in use, the picture is square.
    let height = atlas.height as f32 / size as f32;
    let width = atlas.width as f32 / size as f32;
    let layouts = atlas.meshes.iter().zip(shapes).map(|(mesh, shape)| {
        // Back to the vertices that were there before.
        let mut numbers: HashMap<(u32, u32), u32> = HashMap::with_capacity(mesh.vertices.len());
        let mut vertices = Vec::with_capacity(mesh.vertices.len());
        let corners = shape.indices.iter().zip(&mesh.indices);
        let indices = corners.map(|(vertex, place)| {
            *numbers.entry((*vertex, *place)).or_insert_with(|| {
                let [u, v] = mesh.vertices[*place as usize].uv;
                vertices.push((*vertex, [u * width, v * height]));
                vertices.len() as u32 - 1
            })
        });
        let indices = indices.collect();
        Layout { vertices, indices }
    });
    Ok(Atlas {
        layouts: layouts.collect(),
        report: AtlasReport {
            size,
            padding: around,
            charts: atlas.chart_count,
            coverage: atlas.utilization * width * height,
            pixels_per_metre: atlas.texels_per_unit,
        },
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_solver_gets_another_order() {
        // Triangles of different sizes, so that each can be told by its own.
        let corner = |x: u32| [x as f32, 0.0, 0.0];
        let mut positions = Vec::new();
        for i in 1..6 {
            let x = i * 10;
            positions.extend([corner(x), corner(x + i), [x as f32, 1.0, 0.0]]);
        }
        let indices: Vec<u32> = (0..15).collect();
        let options = Options::default();
        let tries = std::cell::Cell::new(0);
        let atlas = steadily(&[MeshInput::new(&positions, &indices)], |meshes| {
            tries.set(tries.get() + 1);
            assert!(tries.get() > 1, "the first try fails");
            uvunwrap::generate(meshes, &options).map_err(|error| fail!("{error}"))
        })
        .unwrap();
        assert_eq!(tries.get(), 2);
        let mesh = &atlas.meshes[0];
        for (i, corners) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
            let points = corners.map(|corner| {
                let [u, v] = mesh.vertices[corner as usize].uv;
                glam::vec2(u * atlas.width as f32, v * atlas.height as f32)
            });
            let long = points[0].distance(points[1]) / atlas.texels_per_unit;
            assert!((long - (i + 1) as f32).abs() < 0.05, "{i} {long}");
        }
    }
}
