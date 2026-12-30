//! `bake`: a light model with textures that show the detail of a heavy one.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use clap::{ArgGroup, Args, ValueEnum};
use glam::Vec3;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::commands::{notes, Access, Cost, Reading};
use crate::edit::Opened;
use crate::error::{fail, Result};
use crate::geometry::{Geometries, Target};
use crate::lod;
use crate::scene::Scene;
use crate::surface::{parallel_chunks, Surface};
use crate::unwrap::{check_size, AtlasReport};

mod kinds;
mod light;
mod maps;
mod material;
mod normals;
mod source;
pub(crate) mod tree;

use maps::Settings;
use source::Source;
use tree::Only;

/// Points of each surface whose distance to the other is measured.
const POINTS: usize = 20_000;

/// The longest way to the original, as a share of its size, unless asked
/// otherwise. Past that, rays find other parts of the model.
const FAR: f32 = 0.1;

/// How far away things still take light, as a share of the size.
const SHADOW: f64 = 0.1;

/// A texture of the result.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    ValueEnum,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Map {
    /// The detail of the shape, as a normal map with green pointing up.
    Normal,
    /// Base colour, and alpha when the original has any.
    Color,
    /// Roughness and metalness.
    MetallicRoughness,
    /// Emitted light.
    Emissive,
    /// Ambient occlusion: how much of the light from around reaches a place.
    Occlusion,
    /// Clear coat and its roughness.
    ClearCoat,
    /// Colour and roughness of a sheen, as cloth has it.
    Sheen,
    /// How much light passes through glass, and how thick it is.
    Transmission,
    /// Strength and colour of highlights.
    Specular,
}

impl Map {
    const ALL: [Self; 9] = [
        Self::Normal,
        Self::Color,
        Self::MetallicRoughness,
        Self::Emissive,
        Self::Occlusion,
        Self::ClearCoat,
        Self::Sheen,
        Self::Transmission,
        Self::Specular,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Color => "color",
            Self::MetallicRoughness => "metallic-roughness",
            Self::Emissive => "emissive",
            Self::Occlusion => "occlusion",
            Self::ClearCoat => "clear-coat",
            Self::Sheen => "sheen",
            Self::Transmission => "transmission",
            Self::Specular => "specular",
        }
    }
}

/// Options of `bake`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
#[command(group(ArgGroup::new("light").required(true).args(["triangles", "ratio", "onto"])))]
pub struct Bake {
    /// The detailed model, such as a scan or a sculpt.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf with separate data, or .usdz.
    pub output: PathBuf,
    /// Simplify the model to this many triangles.
    #[arg(long, value_name = "COUNT")]
    #[serde(default)]
    pub triangles: Option<u64>,
    /// Simplify the model to this share of its triangles, for example 0.02.
    #[arg(long, value_name = "SHARE")]
    #[serde(default)]
    pub ratio: Option<f64>,
    /// Bake onto this light model instead of a simplified one. It must have
    /// the size and place of the original; its texture coordinates are
    /// replaced, its skeleton and morph targets stay.
    #[arg(long, value_name = "MODEL")]
    #[serde(default)]
    pub onto: Option<PathBuf>,
    /// Side of the textures, 2048 unless given.
    #[arg(long, value_name = "PIXELS")]
    #[serde(default)]
    pub size: Option<u32>,
    /// Pixels between pieces of the surface. Unless given, one for every 256
    /// pixels of the texture, fewer when most pieces are small, and at least 2.
    #[arg(long, value_name = "PIXELS")]
    #[serde(default)]
    pub padding: Option<u32>,
    /// The textures to make, all unless given. Those without information,
    /// such as a constant roughness, are left out either way.
    #[arg(long, value_enum, value_delimiter = ',', value_name = "MAP,...")]
    #[serde(default)]
    pub maps: Vec<Map>,
    /// How far from the light model the original is searched, in metres.
    /// Taken from the distance between the two unless given.
    #[arg(long, value_name = "METRES")]
    #[serde(default)]
    pub reach: Option<f64>,
    /// How the input is read. The model given with --onto is read as it is.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `bake`.
#[derive(Debug, Clone, Serialize)]
pub struct Baked {
    /// The file written.
    pub output: PathBuf,
    /// The original.
    pub before: Cost,
    /// The output.
    pub after: Cost,
    /// Largest distance between the surfaces of both, in metres.
    pub deviation: f32,
    /// How far the original was searched, in metres.
    pub reach: f32,
    /// Share of the texture samples that met the original within that; the
    /// others took the nearest point.
    pub found: f64,
    /// The textures made.
    pub maps: Vec<Map>,
    /// How the surface lies in them.
    #[serde(flatten)]
    pub atlas: AtlasReport,
    /// Remarks.
    pub notes: Vec<String>,
}

impl Bake {
    /// Bakes a model.
    pub fn run(&self, access: &Access) -> Result<Baked> {
        self.check()?;
        let size = self.size.unwrap_or(2048);
        check_size(size, self.padding)?;
        let maps = if self.maps.is_empty() {
            &Map::ALL[..]
        } else {
            &self.maps
        };

        let mut opened = Opened::new(access, &self.reading, &self.input, &self.output)?;
        let light = self
            .onto
            .as_ref()
            .map(|path| Opened::new(access, &Reading::default(), path, &self.output))
            .transpose()?;
        clear(&mut opened, "original")?;
        let mut scene = Scene::new(&opened.asset)?;
        check_meshes(&opened.asset, &scene, "original")?;
        let mut source = Source::new(&opened.asset, &scene)?;
        opened.notes.append(&mut source.notes);

        // From here on the asset is the light model.
        let same = light.is_none();
        if let Some(mut light) = light {
            clear(&mut light, "light model")?;
            opened.replace(light);
            scene = Scene::new(&opened.asset)?;
            check_meshes(&opened.asset, &scene, "light model")?;
        }
        let Opened { asset, notes, .. } = &mut opened;
        let kinds = light::strip(asset, &scene, same.then_some(&source.used), notes)?;
        if same {
            self.simplify(asset, &scene, notes)?;
        }
        let mut pieces = light::pieces(asset, &scene, &kinds)?;
        let mut searched = None;
        if !same && source.kinds.len() > 1 {
            // What each triangle shows decides its material.
            let (lights, surface) = light::pose(asset, &scene, &pieces, source.center, same)?;
            let layers = light::layers(&surface);
            let found = self.reach(&source, surface, notes)?;
            let shown = maps::shown(&source, &lights, &layers, found.0, size as usize);
            light::divide(asset, &mut pieces, &shown);
            searched = Some(found);
        }
        let atlas = light::unwrap(asset, &scene, &mut pieces, size, self.padding, notes)?;
        let (lights, surface) = light::pose(asset, &scene, &pieces, source.center, same)?;
        let layers = light::layers(&surface);
        let (reach, deviation) = match searched {
            Some(found) => found,
            None => self.reach(&source, surface, notes)?,
        };

        let shaded = maps.contains(&Map::Occlusion) && !source.materials.unlit;
        let settings = Settings {
            size: size as usize,
            reach,
            shadow: shaded.then_some((source.size * SHADOW) as f32),
        };
        let baked = maps::bake(&source, &lights, &layers, settings);
        if source.tree.is_crowded() || layers.is_crowded() {
            notes.push(
                "thousands of triangles lie on top of each other in places; not all of them were \
                 looked at there"
                    .into(),
            );
        }
        let Source {
            materials, kinds, ..
        } = source;
        drop((lights, layers));
        let found = baked.hits as f64 / baked.samples.max(1) as f64;
        if found < 0.9 {
            notes.push(format!(
                "only {:.0} % of the texture met the original within {reach:.4} m; the rest \
                 shows the nearest point. Compare both models, or give a larger --reach",
                found * 100.0
            ));
        }
        let used: BTreeSet<usize> = pieces.iter().map(|piece| piece.kind).collect();
        let looks = material::Looks {
            materials,
            kinds: &kinds,
            used: &used,
        };
        let (written, maps) = material::write(asset, baked, size, maps, looks, notes)?;
        for piece in &mut pieces {
            let material = written.get(&piece.kind).copied();
            let bent = material
                .and_then(|material| asset.document.get(material).ok())
                .is_some_and(|material| material.normal_texture.is_some());
            if !bent {
                piece.part.remove("TANGENT");
                piece.part.weld();
            }
            piece.part.write(asset, piece.mesh, piece.primitive)?;
            let mesh = &mut asset.document.meshes[piece.mesh];
            mesh.primitives[piece.primitive].material = material;
        }

        let (output, before, after, notes) = opened.save(access)?;
        Ok(Baked {
            output,
            before,
            after,
            deviation,
            reach,
            found,
            maps,
            atlas,
            notes,
        })
    }

    /// The command line refuses most of these by itself.
    fn check(&self) -> Result<()> {
        let ways = [
            self.triangles.is_some(),
            self.ratio.is_some(),
            self.onto.is_some(),
        ];
        if ways.into_iter().filter(|given| *given).count() != 1 {
            return Err(fail!("give one of triangles, ratio and onto"));
        }
        if self.triangles == Some(0) {
            return Err(fail!("--triangles must be above 0"));
        }
        if self
            .ratio
            .is_some_and(|ratio| !(ratio > 0.0 && ratio <= 1.0))
        {
            return Err(fail!("--ratio must be above 0 and at most 1"));
        }
        if self
            .reach
            .is_some_and(|reach| !(reach.is_finite() && reach > 0.0))
        {
            return Err(fail!("--reach must be above 0"));
        }
        Ok(())
    }

    fn simplify(
        &self,
        asset: &mut gltf_kit::Asset,
        scene: &Scene,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        let geometries = Geometries::new(asset, scene)?;
        let full = geometries.full();
        let share = self.ratio.unwrap_or(1.0) * full.triangles as f64;
        let target = Target {
            triangles: self.triangles.unwrap_or(share.round().max(1.0) as u64),
            max_deviation: 1.0,
        };
        let level = geometries.reduce(&full, target)?;
        if !target.is_reached(level.triangles) {
            notes.push(format!(
                "{} triangles are left, not {}: the parts cannot get simpler without vanishing",
                level.triangles, target.triangles
            ));
        }
        notes.extend(level.plate_notes());
        geometries.write(asset, &[level])?;
        Ok(())
    }

    /// How far to search, and the largest distance between the surfaces.
    fn reach(
        &self,
        source: &Source,
        surface: Vec<[Vec3; 3]>,
        notes: &mut Vec<String>,
    ) -> Result<(f32, f32)> {
        let surface = Surface::new(surface);
        let there = parallel_chunks(&surface.samples(POINTS), |points| {
            let hits = points
                .iter()
                .map(|p| source.tree.closest(*p, None, Only::ALL));
            hits.map(|hit| hit.map_or(0.0, |hit| hit.distance))
                .collect()
        });
        let triangles = &source.tree.triangles;
        let step = triangles.len().div_ceil(POINTS).max(1);
        let points: Vec<Vec3> = triangles
            .iter()
            .step_by(step)
            .map(|t| t.corner + (t.sides[0] + t.sides[1]) / 3.0)
            .collect();
        let mut back = surface.distances(&points);
        back.sort_unstable_by(f32::total_cmp);
        let there = there.into_iter().fold(0.0, f32::max);
        let deviation = back.last().copied().unwrap_or(0.0).max(there);
        if let Some(reach) = self.reach {
            return Ok((reach as f32, deviation));
        }
        // The deepest spots of the original may be far from the light model,
        // such as the inside of a mouth: rays do not have to reach them.
        let most = back.get(back.len() * 99 / 100).copied().unwrap_or(0.0);
        let size = source.size as f32;
        let wanted = most.max(there) * 1.5 + size * 1e-4;
        let reach = wanted.min(size * FAR);
        if reach < wanted {
            notes.push(format!(
                "the light model is up to {:.4} m away from the original; do both have the same \
                 size and place?",
                most.max(there)
            ));
        }
        Ok((reach, deviation))
    }
}

/// Refuses nodes whose mesh is not in the file.
fn check_meshes(asset: &gltf_kit::Asset, scene: &Scene, which: &str) -> Result<()> {
    let count = asset.document.meshes.len();
    match scene.draws.iter().find(|draw| draw.mesh >= count) {
        Some(draw) => Err(fail!(
            "node {} of the {which} draws mesh {}, which does not exist",
            draw.node,
            draw.mesh
        )),
        None => Ok(()),
    }
}

/// Removes what does not fit a model with new materials.
fn clear(opened: &mut Opened, which: &str) -> Result<()> {
    let Opened { asset, notes, .. } = opened;
    asset.dequantize()?;
    if lod::remove(asset) {
        notes.push(format!("levels of detail of the {which} were left out"));
    }
    let doc = &mut asset.document;
    if doc
        .extensions
        .shift_remove("KHR_materials_variants")
        .is_some()
    {
        doc.forget_extension("KHR_materials_variants");
        for mesh in &mut doc.meshes {
            for primitive in &mut mesh.primitives {
                primitive.extensions.shift_remove("KHR_materials_variants");
            }
        }
        notes.push(format!(
            "the {which} has several sets of materials; the first look is used"
        ));
    }
    // Animations of materials have nothing left to change.
    let mut lost = 0;
    for animation in &mut doc.animations {
        let count = animation.channels.len();
        animation.channels.retain(|channel| {
            let pointer = channel.target.extensions.get("KHR_animation_pointer");
            let pointer = pointer.and_then(|p| p.get("pointer")?.as_str());
            !pointer.is_some_and(|pointer| {
                ["/materials/", "/textures/"]
                    .iter()
                    .any(|kind| pointer.starts_with(kind))
            })
        });
        lost += count - animation.channels.len();
    }
    if lost > 0 {
        doc.animations
            .retain(|animation| !animation.channels.is_empty());
        notes.push(format!(
            "{lost} animations of materials in the {which} were left out"
        ));
    }
    Ok(())
}

/// Does work item by item on up to `threads` threads; the results keep their
/// order.
fn each<R: Send>(count: usize, threads: usize, work: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let run = || {
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                return done;
            }
            done.push((index, work(index)));
        }
    };
    let mut results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(count)).map(|_| scope.spawn(run)).collect();
        let results = workers.into_iter().flat_map(|worker| match worker.join() {
            Ok(done) => done,
            Err(panic) => std::panic::resume_unwind(panic),
        });
        results.collect::<Vec<_>>()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

impl fmt::Display for Baked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (a, b) = (&self.before, &self.after);
        writeln!(f, "wrote {}", self.output.display())?;
        writeln!(f, "triangles   {} -> {}", a.triangles, b.triangles)?;
        writeln!(f, "vertices    {} -> {}", a.vertices, b.vertices)?;
        writeln!(f, "draw calls  {} -> {}", a.draw_calls, b.draw_calls)?;
        writeln!(f, "deviation   {:.4} m", self.deviation)?;
        writeln!(
            f,
            "found       {:.1} % within {:.4} m",
            self.found * 100.0,
            self.reach
        )?;
        let maps: Vec<&str> = self.maps.iter().map(|map| map.name()).collect();
        let maps = match maps.is_empty() {
            true => "none, the original looks the same everywhere".to_owned(),
            false => maps.join(", "),
        };
        writeln!(f, "textures    {maps}")?;
        write!(f, "{}", self.atlas)?;
        notes(f, &self.notes)
    }
}
