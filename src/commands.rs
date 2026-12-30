//! The commands: options in, a report out. The command line and the MCP
//! server run the same functions.

use std::fmt;
use std::path::{Path, PathBuf};

use clap::Args;
use gltf_kit::{Asset, CompressOptions, Index, JoinOptions, Node, Severity};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::collider::{self, Collider, Shape};
use crate::damage::{damaged, unreadable};
use crate::error::{fail, About as _, Result};
use crate::geometry::{Geometries, Target};
use crate::import::{extension, load_below, load_blend, need_scene, wrap, Choices, Loaded, CURVES};
use crate::scene::{world_triangles, Scene};
use crate::stats::{problems, size, Stats};
use crate::surface::Surface;
use crate::texture::{self, NormalMaps, TextureFormat};
use crate::{leave, lod, quantize, usdz};

/// Where commands may read and write.
#[derive(Debug, Clone, Default)]
pub struct Access {
    root: Option<PathBuf>,
    /// Whether Blender must not be started for `.blend` files.
    no_blender: bool,
}

impl Access {
    /// No limits, for a person at a terminal.
    pub fn anywhere() -> Self {
        Self::default()
    }

    /// Only below `root`, links resolved.
    pub fn below(root: &Path) -> Result<Self> {
        Ok(Self {
            root: Some(root.canonicalize().about(root)?),
            no_blender: true,
        })
    }

    /// Lets the commands start Blender to read `.blend` files. Blender may
    /// read files outside the folder that such a file refers to.
    #[must_use]
    pub fn with_blender(mut self) -> Self {
        self.no_blender = false;
        self
    }

    pub(crate) fn input(&self, path: &Path) -> Result<PathBuf> {
        let Some(root) = &self.root else {
            return Ok(path.to_owned());
        };
        let outside = || fail!("{} is outside {}", path.display(), root.display());
        let full = root.join(path);
        match full.canonicalize() {
            Ok(full) if full.starts_with(root) => Ok(full),
            Ok(_) => Err(outside()),
            Err(error) => {
                // Whether something exists outside must not show.
                let mut above = full.ancestors().skip(1);
                let above = above.find_map(|folder| folder.canonicalize().ok());
                Err(match above.is_some_and(|folder| folder.starts_with(root)) {
                    true => fail!("{}: {error}", path.display()),
                    false => outside(),
                })
            }
        }
    }

    pub(crate) fn output(&self, path: &Path, inputs: &[&Path]) -> Result<PathBuf> {
        let name = path
            .file_name()
            .ok_or_else(|| fail!("{} is not a file name", path.display()))?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let full = match &self.root {
            Some(_) => self.input(parent)?.join(name),
            None => path.to_owned(),
        };
        if !matches!(extension(path).as_str(), "glb" | "gltf" | "usdz") {
            return Err(fail!("{} must end in .glb, .gltf or .usdz", path.display()));
        }
        // A link could lead outside, or back to an input.
        self.stays_inside(&full)?;
        if let Ok(existing) = full.canonicalize() {
            for input in inputs {
                if input.canonicalize().is_ok_and(|input| input == existing) {
                    return Err(fail!(
                        "{} is also the input; choose another output",
                        path.display()
                    ));
                }
            }
        }
        Ok(full)
    }

    /// Refuses a link that leads outside, or nowhere yet: writing would
    /// create the file it names.
    fn stays_inside(&self, path: &Path) -> Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        match path.canonicalize() {
            Ok(real) if real.starts_with(root) => Ok(()),
            Err(_) if path.symlink_metadata().is_err() => Ok(()),
            _ => Err(fail!("{} links to a place outside", path.display())),
        }
    }

    fn load(
        &self,
        path: &Path,
        resources: Option<&Path>,
        blender: Option<&Path>,
        choices: Choices,
    ) -> Result<Loaded> {
        if let Some(levels) = choices.subdivide {
            if levels > 4 {
                return Err(fail!("--subdivide goes from 0 to 4"));
            }
            if !is_usd(path) {
                return Err(fail!(
                    "{}: --subdivide is for USD files; other formats have no subdivision surfaces",
                    path.display()
                ));
            }
        }
        if extension(path) != "blend" {
            return load_below(path, resources, self.root.as_deref(), choices);
        }
        if self.no_blender {
            return Err(fail!(
                "{}: reading .blend files starts Blender, which this server may only do when it \
                 was started with --allow-blender",
                path.display()
            ));
        }
        load_blend(path, blender, resources, choices)
    }

    /// Makes sure that saving `asset` only writes files of its own: a `.gltf`
    /// puts its data beside it. `read` are the files the input refers to.
    pub(crate) fn prepare(&self, asset: &mut Asset, output: &Path, read: &[PathBuf]) -> Result<()> {
        let known = output.canonicalize();
        if known.is_ok_and(|known| read.contains(&known)) {
            return Err(fail!(
                "{} belongs to the input; choose another output",
                output.display()
            ));
        }
        if extension(output) != "gltf" {
            return Ok(());
        }
        // Named after the output, or else a model that keeps the name of its
        // data would replace that of its input.
        for buffer in &mut asset.document.buffers {
            if !buffer
                .uri
                .as_deref()
                .unwrap_or("data:")
                .starts_with("data:")
            {
                buffer.uri = None;
            }
        }
        let folder = match output.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        let name = output.file_stem().unwrap_or_default().to_string_lossy();
        for (file, bytes) in asset.to_gltf(&name)?.files {
            let target = folder.join(&file);
            let known = target.canonicalize();
            if known.is_ok_and(|known| read.contains(&known))
                && std::fs::read(&target).is_ok_and(|found| found != bytes)
            {
                return Err(fail!(
                    "{} belongs to the input; choose another output",
                    target.display()
                ));
            }
            for place in target.ancestors().take_while(|place| *place != folder) {
                self.stays_inside(place)?;
            }
            // A name that is taken gets a number, which could be a link too.
            let stem = target.file_stem().unwrap_or_default().to_string_lossy();
            let beside = target.parent().and_then(|p| std::fs::read_dir(p).ok());
            for entry in beside.into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with(&*stem) {
                    self.stays_inside(&entry.path())?;
                }
            }
        }
        Ok(())
    }
}

fn is_usd(path: &Path) -> bool {
    matches!(&*extension(path), "usd" | "usda" | "usdc" | "usdz")
}

/// The choices for one of several models, of which only USD files are rounded.
fn rounding(path: &Path, subdivide: Option<u8>) -> Choices {
    Choices {
        subdivide: subdivide.filter(|_| is_usd(path)),
        ..Choices::default()
    }
}

/// Refuses to round when none of several models is a USD file.
fn rounds_any<'a>(
    subdivide: Option<u8>,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<()> {
    if subdivide.is_some() && !paths.into_iter().any(|path| is_usd(path)) {
        return Err(fail!("--subdivide is for USD files, and none is given"));
    }
    Ok(())
}

/// How the input is read.
#[derive(Debug, Clone, Default, Args, Deserialize, JsonSchema)]
pub struct Reading {
    /// Multiply all sizes, for example 0.01 for a model in centimetres.
    #[arg(long, value_name = "FACTOR")]
    #[serde(default)]
    pub scale: Option<f64>,
    /// The model has Z up; turn it so that Y is up.
    #[arg(long)]
    #[serde(default)]
    pub z_up: bool,
    /// Also look for textures below this folder, not only beside the model.
    #[arg(long, value_name = "DIR")]
    #[serde(default)]
    pub resource_root: Option<PathBuf>,
    /// Which way normal maps point; `directx` turns them all.
    #[arg(long, value_enum, value_name = "KIND", default_value_t)]
    #[serde(default)]
    pub normal_maps: NormalMaps,
    /// Keep up to eight joints for each point of a skinned model instead of
    /// four. Not every engine reads the second set.
    #[arg(long)]
    #[serde(default)]
    pub more_joints: bool,
    /// Round USD subdivision surfaces this many times, 0 to 4. Each level
    /// gives four times as many triangles.
    #[arg(long, value_name = "LEVELS", value_parser = clap::value_parser!(u8).range(..=4))]
    #[serde(default)]
    #[schemars(range(max = 4))]
    pub subdivide: Option<u8>,
    /// The most triangles all curves of a USD file get together, such as hair
    /// and ropes, at most 2000000; 0 leaves curves out [default: 200000].
    #[arg(long, value_name = "TRIANGLES", value_parser = clap::value_parser!(u32).range(..=2_000_000))]
    #[serde(default)]
    #[schemars(range(max = 2_000_000))]
    pub curves: Option<u32>,
    /// The Blender program that reads .blend files [default: the variable
    /// MESHCOOK_BLENDER, then blender in the PATH].
    #[arg(long, value_name = "PATH")]
    #[serde(skip)]
    #[schemars(skip)]
    pub blender: Option<PathBuf>,
}

impl Reading {
    pub(crate) fn load(&self, access: &Access, path: &Path) -> Result<Loaded> {
        let resources = self.resource_root.as_deref();
        let resources = resources.map(|path| access.input(path)).transpose()?;
        let choices = Choices {
            normal_maps: self.normal_maps,
            more_joints: self.more_joints,
            subdivide: self.subdivide,
            curves: self.curves,
        };
        if let Some(curves) = self.curves {
            if curves > 2_000_000 {
                return Err(fail!("--curves goes from 0 to 2000000"));
            }
            if curves != CURVES && !is_usd(path) {
                return Err(fail!(
                    "{}: --curves is for USD files; other formats have no curves",
                    path.display()
                ));
            }
        }
        let blender = self.blender.as_deref();
        let mut loaded = access.load(path, resources.as_deref(), blender, choices)?;
        loaded.notes.extend(damaged(&loaded.asset));
        if let Some(scale) = self.scale {
            if !(scale.is_finite() && scale > 0.0) {
                return Err(fail!("the scale must be above 0"));
            }
        }
        let scale = self.scale.unwrap_or(1.0);
        if scale != 1.0 || self.z_up {
            wrap(&mut loaded.asset, scale, self.z_up);
        }
        Ok(loaded)
    }
}

/// Options of `inspect`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Inspect {
    /// The model to measure.
    pub input: PathBuf,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `inspect`.
#[derive(Debug, Clone, Serialize)]
pub struct Inspected {
    /// Size in bytes, the separate data of a `.gltf` file included.
    pub bytes: u64,
    /// The measurements.
    #[serde(flatten)]
    pub stats: Stats,
    /// Violations of the glTF format.
    pub errors: usize,
    /// Errors and warnings of the glTF validator.
    pub problems: Vec<String>,
    /// Remarks about reading the file.
    pub notes: Vec<String>,
}

/// The size of a model: of the file, or for `.gltf`, whose data lies in other
/// files, of everything in one file.
pub(crate) fn total_bytes(path: &Path, asset: &Asset) -> Result<u64> {
    Ok(match extension(path).as_str() {
        "gltf" => asset.to_glb()?.len() as u64,
        _ => std::fs::metadata(path).about(path)?.len(),
    })
}

impl Inspect {
    /// Measures a model.
    pub fn run(&self, access: &Access) -> Result<Inspected> {
        let path = access.input(&self.input)?;
        let loaded = self.reading.load(access, &path)?;
        let (errors, problems) = problems(&loaded.asset);
        Ok(Inspected {
            bytes: total_bytes(&path, &loaded.asset)?,
            stats: Stats::new(&loaded.asset)?,
            errors,
            problems,
            notes: loaded.notes,
        })
    }
}

impl fmt::Display for Inspected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "file        {}", size(self.bytes))?;
        write!(f, "{}", self.stats)?;
        for problem in &self.problems {
            writeln!(f, "{problem}")?;
        }
        notes(f, &self.notes)
    }
}

pub(crate) fn notes(f: &mut fmt::Formatter<'_>, notes: &[String]) -> fmt::Result {
    /// More would push the numbers out of sight.
    const SHOWN: usize = 12;
    for note in notes.iter().take(SHOWN) {
        writeln!(f, "note: {note}")?;
    }
    match notes.len().saturating_sub(SHOWN) {
        0 => Ok(()),
        more => writeln!(f, "note: {more} more, shown with --json"),
    }
}

/// Options of `convert`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Convert {
    /// The model to read: .glb, .gltf, .fbx, .obj, .stl, .ply, .usd, .usda,
    /// .usdc, .usdz or .blend.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf with separate data, or .usdz.
    pub output: PathBuf,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `convert` and `merge`.
#[derive(Debug, Clone, Serialize)]
pub struct Converted {
    /// The file written.
    pub output: PathBuf,
    /// Size in bytes, separate data included.
    pub bytes: u64,
    /// Triangles the scene draws.
    pub triangles: u64,
    /// Size along x, y and z, in metres.
    pub size: [f32; 3],
    /// What was changed, skipped or not found.
    pub notes: Vec<String>,
}

impl Convert {
    /// Converts a model without changing its content.
    pub fn run(&self, access: &Access) -> Result<Converted> {
        let input = access.input(&self.input)?;
        let output = access.output(&self.output, &[&input])?;
        let loaded = self.reading.load(access, &input)?;
        Converted::save(access, loaded.asset, output, loaded.notes, &loaded.files)
    }
}

impl Converted {
    fn save(
        access: &Access,
        mut asset: Asset,
        output: PathBuf,
        mut notes: Vec<String>,
        read: &[PathBuf],
    ) -> Result<Self> {
        note_errors(&asset, &mut notes);
        access.prepare(&mut asset, &output, read)?;
        save(&asset, &output, &mut notes)?;
        let stats = Stats::new(&asset)?;
        Ok(Self {
            bytes: total_bytes(&output, &asset)?,
            output,
            triangles: stats.triangles,
            size: stats.size,
            notes,
        })
    }
}

/// Writes a model in the format its name asks for, and adds what that format
/// cannot hold to the notes.
pub(crate) fn save(asset: &Asset, path: &Path, notes: &mut Vec<String>) -> Result<()> {
    let (bytes, lost) = match extension(path).as_str() {
        // This has files beside it, and takes care of those that are there.
        "gltf" => return Ok(asset.save(path)?),
        "usdz" => usdz::write(asset)?,
        _ => (asset.to_glb()?, Vec::new()),
    };
    leave::write(path, &bytes)?;
    for note in lost {
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
    Ok(())
}

/// Tells when a file is written although it breaks the glTF format.
pub(crate) fn note_errors(asset: &Asset, notes: &mut Vec<String>) {
    let (errors, problems) = problems(asset);
    if errors > 0 {
        notes.push("the file does not follow the glTF format:".into());
        notes.extend(problems);
    }
}

impl fmt::Display for Converted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [x, y, z] = self.size;
        writeln!(
            f,
            "wrote {} ({}, {} triangles, {x:.3} x {y:.3} x {z:.3} m)",
            self.output.display(),
            size(self.bytes),
            self.triangles
        )?;
        notes(f, &self.notes)
    }
}

/// How far simplification may change the shape by default. Models that need
/// more, such as a box, fall apart instead of getting simpler.
const MAX_ERROR: f64 = 0.05;

/// Keyframes that change nothing by more than this share are dropped.
const KEY_TOLERANCE: f32 = 1e-5;

/// Meshes that appear less often are joined when that is asked for and they
/// are small.
const INSTANCES: usize = 5;

fn share_of(count: u64, share: f64) -> u64 {
    (count as f64 * share).round() as u64
}

/// Options of `optimize`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Optimize {
    /// The model to read: .glb, .gltf, .fbx, .obj, .stl, .ply, .usd, .usda,
    /// .usdc, .usdz or .blend.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf with separate data, or .usdz.
    pub output: PathBuf,
    /// Simplify to this many triangles, counted as the scene draws them.
    #[arg(long, value_name = "N", conflicts_with = "ratio")]
    #[serde(default)]
    pub triangles: Option<u64>,
    /// Simplify to this share of the triangles, between 0 and 1.
    #[arg(long, value_name = "SHARE")]
    #[serde(default)]
    pub ratio: Option<f64>,
    /// Stop simplifying a mesh when its shape is off by this share of its
    /// size, even if there are still too many triangles [default: 0.05].
    /// Further levels of detail may be off by more, as they are seen smaller.
    #[arg(long, value_name = "SHARE")]
    #[serde(default)]
    pub max_error: Option<f64>,
    /// Further levels of detail as shares of the triangles, such as 0.5,0.2,0.05.
    #[arg(long, value_name = "SHARES", value_delimiter = ',')]
    #[serde(default)]
    pub lods: Vec<f64>,
    /// Write each level to a file of its own (name.lod1.glb, ...) instead of
    /// into the output with MSFT_lod, which few engines read.
    #[arg(long, requires = "lods")]
    #[serde(default)]
    pub lod_files: bool,
    /// Shrink textures to this many pixels on their longer side.
    #[arg(long, value_name = "PIXELS")]
    #[serde(default)]
    pub max_texture: Option<u32>,
    /// Format of the textures.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub textures: TextureFormat,
    /// Make a collision shape.
    #[arg(long, value_enum, value_name = "SHAPE")]
    #[serde(default)]
    pub collider: Option<Shape>,
    /// Put the collision shape into the output, as nodes named
    /// ...-convcolonly, instead of into name.collision.glb.
    #[arg(long, requires = "collider")]
    #[serde(default)]
    pub embed_collider: bool,
    /// Store normals, colours and weights in fewer bytes
    /// (KHR_mesh_quantization, read by all major engines).
    #[arg(long)]
    #[serde(default)]
    pub quantize: bool,
    /// Compress geometry (EXT_meshopt_compression); also quantizes. The
    /// program that loads the file must support it.
    #[arg(long)]
    #[serde(default)]
    pub compress: bool,
    /// Join still meshes that share a material, so that they take one draw
    /// call. The joined parts cannot be moved or hidden on their own any more.
    #[arg(long)]
    #[serde(default)]
    pub join: bool,
    /// Draw meshes that appear several times with one draw call
    /// (EXT_mesh_gpu_instancing). The program that loads the file must
    /// support it.
    #[arg(long)]
    #[serde(default)]
    pub instance: bool,
    /// Drop tangents and texture coordinates that no material uses. Leave
    /// this out when a program adds textures or light maps later.
    #[arg(long)]
    #[serde(default)]
    pub drop_unused: bool,
    /// Store morph targets without the vertices they do not move; good for
    /// faces with many small targets.
    #[arg(long)]
    #[serde(default)]
    pub sparse_morphs: bool,
    /// Remove a glTF extension this tool does not know; repeatable.
    #[arg(long, value_name = "NAME")]
    #[serde(default)]
    pub drop_extension: Vec<String>,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `optimize`.
#[derive(Debug, Clone, Serialize)]
pub struct Optimized {
    /// The file written.
    pub output: PathBuf,
    /// The input.
    pub before: Cost,
    /// The output.
    pub after: Cost,
    /// Largest distance of a mesh to its original, in metres.
    pub deviation: f64,
    /// Largest distance of a mesh to its original as a share of its own size.
    pub deviation_share: f64,
    /// Further levels of detail.
    pub levels: Vec<LevelReport>,
    /// The collision shape.
    pub collider: Option<ColliderReport>,
    /// What was changed, skipped or not found.
    pub notes: Vec<String>,
}

/// What a file costs.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Cost {
    /// Size in bytes, separate data included.
    pub bytes: u64,
    /// Triangles the scene draws.
    pub triangles: u64,
    /// Vertices the scene draws.
    pub vertices: u64,
    /// Parts drawn one by one.
    pub draw_calls: u64,
    /// Separate pieces of the surface.
    pub pieces: usize,
    /// Longest side of the largest texture.
    pub largest_texture: u32,
}

/// One further level of detail.
#[derive(Debug, Clone, Serialize)]
pub struct LevelReport {
    /// Its file, when it has one of its own.
    pub file: Option<PathBuf>,
    /// Triangles the scene draws.
    pub triangles: u64,
    /// Largest distance of a mesh to its original as a share of its own size.
    pub deviation_share: f64,
}

/// A collision shape.
#[derive(Debug, Clone, Serialize)]
pub struct ColliderReport {
    /// Its file, when it has one of its own.
    pub file: Option<PathBuf>,
    /// Convex shapes.
    pub hulls: usize,
    /// Triangles of all shapes.
    pub triangles: usize,
    /// The largest distance from the shape to the model, in metres.
    pub gap: f32,
}

impl Cost {
    pub(crate) fn new(asset: &Asset, bytes: u64) -> Result<Self> {
        let stats = Stats::new(asset)?;
        Ok(Self {
            bytes,
            triangles: stats.triangles,
            vertices: stats.vertices,
            draw_calls: stats.draw_calls,
            pieces: stats.pieces,
            largest_texture: stats.largest_texture(),
        })
    }
}

pub(crate) fn error_codes(asset: &Asset) -> Vec<&'static str> {
    let issues = asset.validate().issues;
    let errors = issues.iter().filter(|i| i.severity == Severity::Error);
    errors.map(|issue| issue.code).collect()
}

/// `dir/name.glb` with `label` as `dir/name.label.glb`.
fn beside(path: &Path, label: &str) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let kind = path.extension().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{stem}.{label}.{kind}"))
}

impl Optimize {
    /// Makes a model cheaper to store and draw.
    pub fn run(&self, access: &Access) -> Result<Optimized> {
        for (name, share) in [("ratio", self.ratio), ("max-error", self.max_error)] {
            if share.is_some_and(|share| !(share > 0.0 && share <= 1.0)) {
                return Err(fail!("--{name} must be above 0 and at most 1"));
            }
        }
        if !self
            .lods
            .iter()
            .all(|share| (0.0..1.0).contains(share) && *share > 0.0)
            || !self.lods.is_sorted_by(|a, b| a > b)
        {
            return Err(fail!("--lods must be falling shares between 0 and 1"));
        }
        // The command line refuses these by itself.
        if self.triangles.is_some() && self.ratio.is_some() {
            return Err(fail!("give either triangles or ratio, not both"));
        }
        if self.lod_files && self.lods.is_empty() {
            return Err(fail!("lod_files needs lods"));
        }
        if self.embed_collider && self.collider.is_none() {
            return Err(fail!("embed_collider needs collider"));
        }
        if (self.join || self.instance) && !self.lods.is_empty() && !self.lod_files {
            return Err(fail!(
                "levels of detail inside the file belong to single objects; use --lod-files \
                 to join or instance them"
            ));
        }
        if extension(&self.output) == "usdz" {
            self.fits_usdz()?;
        }
        let input = access.input(&self.input)?;
        let output = access.output(&self.output, &[&input])?;
        let Loaded {
            mut asset,
            mut notes,
            files: read,
        } = self.reading.load(access, &input)?;
        let known_errors = error_codes(&asset);
        let bytes = total_bytes(&input, &asset)?;

        drop_extensions(&mut asset, &self.drop_extension)?;
        let unknown = asset.document.unknown_index_extensions();
        if !unknown.is_empty() {
            return Err(fail!(
                "the file uses {}, which may refer to parts that would be renumbered; \
                 remove it with --drop-extension",
                unknown.join(", ")
            ));
        }
        asset.decompress()?;
        let before = Cost::new(&asset, bytes)?;
        if !self.lods.is_empty() && lod::remove(&mut asset) {
            notes.push("the levels of detail in the file were replaced".into());
        }
        asset.dedup()?;
        if self.drop_unused {
            let dropped = asset.drop_unused_attributes()?;
            notes.push(format!(
                "{dropped} vertex attributes that no material uses were dropped"
            ));
        }
        asset.thin_animations(KEY_TOLERANCE)?;
        notes.extend(texture::process(
            &mut asset,
            self.max_texture,
            self.textures,
        )?);

        let scene = Scene::new(&asset)?;
        let geometries = Geometries::new(&asset, &scene)?;
        let full = geometries.triangles();
        let share = |share: f64| share_of(full, share);
        let limit = self.max_error.unwrap_or(MAX_ERROR);
        let wanted = self.triangles.or(self.ratio.map(share));
        let whole = geometries.full();
        let target = Target {
            triangles: wanted.unwrap_or(0),
            max_deviation: limit,
        };
        let first = match (wanted, self.max_error) {
            (None, None) => whole,
            _ => geometries.reduce(&whole, target)?,
        };
        if let Some(wanted) = wanted {
            if !target.is_reached(first.triangles) {
                notes.push(format!(
                    "{wanted} triangles were asked for, but only {} could be reached without \
                     changing the shape of a mesh by more than {} % of its size; --max-error sets \
                     that limit",
                    first.triangles,
                    limit * 100.0
                ));
            }
        }
        notes.extend(first.plate_notes());
        let mut levels = vec![first.clone()];
        let mut coverage = Vec::new();
        let mut level_reports: Vec<LevelReport> = Vec::new();
        for ratio in &self.lods {
            // A level for a smaller picture may be off by more: on the screen
            // it looks the same.
            let target = Target {
                triangles: share_of(first.triangles, *ratio),
                max_deviation: (limit / ratio.sqrt()).min(1.0),
            };
            let level = geometries.reduce(&first, target)?;
            if level.triangles >= levels.last().map_or(0, |level| level.triangles) {
                notes.push(format!(
                    "the level with {ratio} of the triangles was left out: it would have as many \
                     as the one before"
                ));
                continue;
            }
            // Height on the screen at which it has as many triangles per
            // pixel as the first one has at full height.
            coverage.push(ratio.sqrt());
            let plates = level.plate_notes();
            notes.extend(plates.map(|note| format!("level with {ratio} of the triangles: {note}")));
            level_reports.push(LevelReport {
                file: None,
                triangles: level.triangles,
                deviation_share: level.deviation_share,
            });
            levels.push(level);
        }

        let collider = match self.collider {
            Some(shape) => Some(Collider::new(
                &asset,
                collider::Options {
                    shape,
                    corners: 64,
                    hulls: 32,
                },
            )?),
            None => None,
        };
        let name = output
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut collider_report = collider.as_ref().map(|collider| ColliderReport {
            file: None,
            hulls: collider.hulls.len(),
            triangles: collider.triangles(),
            gap: collider.gap,
        });

        // Prepare every file before writing the first.
        let mut files: Vec<(PathBuf, Asset)> = Vec::new();
        if self.lod_files {
            for (index, level) in levels[1..].iter().enumerate() {
                let path = access.output(
                    &beside(&self.output, &format!("lod{}", index + 1)),
                    &[&input],
                )?;
                let mut copy = asset.clone();
                geometries.write(&mut copy, std::slice::from_ref(level))?;
                self.batch(&mut copy)?;
                self.finish(&mut copy, &known_errors)?;
                level_reports[index].file = Some(path.clone());
                files.push((path, copy));
            }
            levels.truncate(1);
        }
        let further = geometries.write(&mut asset, &levels)?;
        if !further.is_empty() {
            coverage.push(0.0);
            lod::attach(&mut asset, &further, &coverage)?;
        }
        self.batch(&mut asset)?;
        if let (Some(collider), Some(report)) = (&collider, &mut collider_report) {
            if self.embed_collider {
                collider.embed(&mut asset, &name)?;
            } else {
                let path = access.output(&beside(&self.output, "collision"), &[&input])?;
                files.push((path.clone(), collider.to_asset(&name)?));
                report.file = Some(path);
            }
        }
        self.finish(&mut asset, &known_errors)?;
        note_errors(&asset, &mut notes);
        files.push((output.clone(), asset));
        for (path, asset) in &mut files {
            access.prepare(asset, path, &read)?;
        }
        for (path, asset) in &files {
            save(asset, path, &mut notes)?;
        }

        let Some((_, asset)) = files.last() else {
            return Err(fail!("nothing was written"));
        };
        let bytes = total_bytes(&output, asset)?;
        Ok(Optimized {
            after: Cost::new(asset, bytes)?,
            output,
            before,
            deviation: first.deviation,
            deviation_share: first.deviation_share,
            levels: level_reports,
            collider: collider_report,
            notes,
        })
    }

    /// Refuses options that only glTF files can hold.
    fn fits_usdz(&self) -> Result<()> {
        let textures = matches!(self.textures, TextureFormat::Dds | TextureFormat::Ktx2);
        let option = [
            (self.compress, "--compress"),
            (self.quantize, "--quantize"),
            (self.instance, "--instance"),
            (self.sparse_morphs, "--sparse-morphs"),
            (self.embed_collider, "--embed-collider"),
            (
                !self.lods.is_empty() && !self.lod_files,
                "--lods without --lod-files",
            ),
            (textures, "this format of --textures"),
        ];
        match option.iter().find(|(given, _)| *given) {
            Some((_, name)) => Err(fail!(
                "{name} makes something only glTF files can hold; leave it out for .usdz, or \
                 write .glb"
            )),
            None => Ok(()),
        }
    }

    /// Brings down the number of draw calls.
    fn batch(&self, asset: &mut Asset) -> Result<()> {
        if self.join {
            if self.instance {
                asset.instance_meshes(INSTANCES)?;
            }
            asset.join_meshes(&JoinOptions::default())?;
        }
        if self.instance {
            asset.instance_meshes(2)?;
        }
        Ok(())
    }

    /// Removes what is unused, compresses, and refuses to hand out a file
    /// with errors the input did not have.
    fn finish(&self, asset: &mut Asset, known_errors: &[&str]) -> Result<()> {
        if self.quantize || self.compress {
            quantize::quantize(asset)?;
        }
        if self.sparse_morphs {
            asset.sparsify_morphs()?;
        }
        asset.dedup()?;
        asset.prune()?;
        if self.compress {
            asset.compress(&CompressOptions::default())?;
        }
        let report = asset.validate();
        let mut errors = report
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Error);
        match errors.find(|issue| !known_errors.contains(&issue.code)) {
            Some(issue) => Err(fail!(
                "the result would be invalid, nothing was written: {issue}"
            )),
            None => Ok(()),
        }
    }
}

fn drop_extensions(asset: &mut Asset, names: &[String]) -> Result<()> {
    for name in names {
        let mut found = asset.document.extensions.shift_remove(name).is_some();
        asset.document.visit_extensions(&mut |extensions, _| {
            found |= extensions.shift_remove(name).is_some();
        });
        if !found && !asset.document.extensions_used.contains(name) {
            return Err(fail!("the file does not use {name}"));
        }
        asset.document.forget_extension(name);
    }
    Ok(())
}

impl fmt::Display for Optimized {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "wrote {}", self.output.display())?;
        let (a, b) = (&self.before, &self.after);
        writeln!(f, "size        {} -> {}", size(a.bytes), size(b.bytes))?;
        writeln!(f, "triangles   {} -> {}", a.triangles, b.triangles)?;
        writeln!(f, "vertices    {} -> {}", a.vertices, b.vertices)?;
        writeln!(f, "draw calls  {} -> {}", a.draw_calls, b.draw_calls)?;
        if a.pieces != b.pieces {
            writeln!(f, "pieces      {} -> {}", a.pieces, b.pieces)?;
        }
        if a.largest_texture > 0 {
            writeln!(
                f,
                "textures    up to {} -> {} px",
                a.largest_texture, b.largest_texture
            )?;
        }
        if self.deviation > 0.0 {
            writeln!(
                f,
                "deviation   {:.3} % of a mesh's size, {:.4} m at most",
                self.deviation_share * 100.0,
                self.deviation
            )?;
        }
        for (index, level) in self.levels.iter().enumerate() {
            write!(
                f,
                "level {}     {} triangles, deviation {:.3} %",
                index + 1,
                level.triangles,
                level.deviation_share * 100.0
            )?;
            match &level.file {
                Some(file) => writeln!(f, ", {}", file.display())?,
                None => writeln!(f)?,
            }
        }
        if let Some(collider) = &self.collider {
            write!(f, "{collider}")?;
        }
        notes(f, &self.notes)
    }
}

impl fmt::Display for ColliderReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "collider    {} shapes, {} triangles, up to {:.3} m away from the model",
            self.hulls, self.triangles, self.gap
        )?;
        match &self.file {
            Some(file) => writeln!(f, ", {}", file.display()),
            None => writeln!(f),
        }
    }
}

/// Options of `collider`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct MakeCollider {
    /// The model to read.
    pub input: PathBuf,
    /// The file to write: .glb, .gltf or .usdz.
    pub output: PathBuf,
    /// Kind of shape.
    #[arg(long, value_enum, default_value = "hull")]
    #[serde(default = "hull")]
    pub shape: Shape,
    /// Most corners of a hull, 4 to 255.
    #[arg(long, value_name = "N", default_value_t = 64)]
    #[serde(default = "corners")]
    pub corners: usize,
    /// Most hulls for the shapes with several; the smallest pieces or parts
    /// join their neighbours.
    #[arg(long, value_name = "N", default_value_t = 32)]
    #[serde(default = "hulls")]
    pub hulls: usize,
    /// How the input is read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

fn hull() -> Shape {
    Shape::Hull
}

fn corners() -> usize {
    64
}

fn hulls() -> usize {
    32
}

impl MakeCollider {
    /// Writes a collision shape for a model.
    pub fn run(&self, access: &Access) -> Result<ColliderReport> {
        let input = access.input(&self.input)?;
        let output = access.output(&self.output, &[&input])?;
        let loaded = self.reading.load(access, &input)?;
        let mut asset = loaded.asset;
        asset.decompress()?;
        let options = collider::Options {
            shape: self.shape,
            corners: self.corners,
            hulls: self.hulls,
        };
        let collider = Collider::new(&asset, options)?;
        let name = output.file_stem().unwrap_or_default().to_string_lossy();
        let mut shape = collider.to_asset(&name)?;
        access.prepare(&mut shape, &output, &loaded.files)?;
        save(&shape, &output, &mut Vec::new())?;
        Ok(ColliderReport {
            file: Some(output),
            hulls: collider.hulls.len(),
            triangles: collider.triangles(),
            gap: collider.gap,
        })
    }
}

/// Limits a model has to keep. The same names work in a budget file.
#[derive(Debug, Clone, Default, PartialEq, Args, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Budget {
    /// Most triangles the scene may draw.
    #[arg(long, value_name = "N")]
    pub max_triangles: Option<u64>,
    /// Most vertices the scene may draw.
    #[arg(long, value_name = "N")]
    pub max_vertices: Option<u64>,
    /// Most parts drawn one by one.
    #[arg(long, value_name = "N")]
    pub max_draw_calls: Option<u64>,
    /// Most materials.
    #[arg(long, value_name = "N")]
    pub max_materials: Option<u64>,
    /// Largest texture side in pixels.
    #[arg(long, value_name = "PIXELS")]
    pub max_texture: Option<u64>,
    /// Most joints in a skeleton.
    #[arg(long, value_name = "N")]
    pub max_joints: Option<u64>,
    /// Most morph targets on a mesh.
    #[arg(long, value_name = "N")]
    pub max_morph_targets: Option<u64>,
    /// Most open edges; 0 asks for a closed surface.
    #[arg(long, value_name = "N")]
    pub max_open_edges: Option<u64>,
    /// Most separate pieces.
    #[arg(long, value_name = "N")]
    pub max_pieces: Option<u64>,
    /// Largest size in megabytes, separate data included.
    #[arg(long, value_name = "MB")]
    pub max_megabytes: Option<f64>,
    /// Longest side of the model at most, in metres.
    #[arg(long, value_name = "METRES")]
    pub max_size: Option<f64>,
    /// Longest side of the model at least, in metres; catches wrong units.
    #[arg(long, value_name = "METRES")]
    pub min_size: Option<f64>,
    /// Fewest further levels of detail.
    #[arg(long, value_name = "N")]
    pub min_levels: Option<u64>,
}

/// Options of `check`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Check {
    /// The models to check.
    #[arg(required = true)]
    pub inputs: Vec<PathBuf>,
    /// A JSON file with limits, such as {"max_triangles": 5000}. Limits given
    /// directly win.
    #[arg(long, value_name = "FILE")]
    #[serde(default)]
    pub budget: Option<PathBuf>,
    /// The limits.
    #[command(flatten)]
    #[serde(flatten)]
    pub limits: Budget,
    /// How the inputs are read.
    #[command(flatten)]
    #[serde(flatten)]
    pub reading: Reading,
}

/// Report of `check`.
#[derive(Debug, Clone, Serialize)]
pub struct Checked {
    /// Whether every model keeps every limit.
    pub passed: bool,
    /// One result per model.
    pub files: Vec<CheckedFile>,
}

/// The result of one model.
#[derive(Debug, Clone, Serialize)]
pub struct CheckedFile {
    /// The model.
    pub file: PathBuf,
    /// What is wrong; empty when it passed.
    pub failures: Vec<String>,
    /// Other remarks.
    pub notes: Vec<String>,
}

impl Budget {
    fn read(path: &Path) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).about(path)?).about(path)?;
        let known = serde_json::to_value(Self::default())?;
        // A misspelt limit must not pass silently.
        let Some(limits) = value.as_object() else {
            return Err(fail!("{} holds no JSON object", path.display()));
        };
        for name in limits.keys() {
            if known.get(name).is_none() {
                return Err(fail!("{}: there is no limit named {name}", path.display()));
            }
        }
        serde_json::from_value(value).about(path)
    }

    /// These limits, and those of `other` where none is set.
    fn or(self, other: Self) -> Result<Self> {
        let mut merged = serde_json::to_value(other)?;
        if let (Some(merged), serde_json::Value::Object(own)) =
            (merged.as_object_mut(), serde_json::to_value(self)?)
        {
            merged.extend(own.into_iter().filter(|(_, value)| !value.is_null()));
        }
        Ok(serde_json::from_value(merged)?)
    }

    fn failures(&self, stats: &Stats, bytes: u64) -> Vec<String> {
        let mut failures = Vec::new();
        let counts = [
            ("triangles", stats.triangles, self.max_triangles),
            ("vertices", stats.vertices, self.max_vertices),
            ("draw calls", stats.draw_calls, self.max_draw_calls),
            ("materials", stats.materials as u64, self.max_materials),
            (
                "pixels in the largest texture",
                u64::from(stats.largest_texture()),
                self.max_texture,
            ),
            (
                "joints in a skeleton",
                stats.skins.iter().copied().max().unwrap_or(0) as u64,
                self.max_joints,
            ),
            (
                "morph targets",
                stats.morph_targets as u64,
                self.max_morph_targets,
            ),
            ("open edges", stats.open_edges, self.max_open_edges),
            ("separate pieces", stats.pieces as u64, self.max_pieces),
        ];
        for (what, value, limit) in counts {
            if let Some(limit) = limit.filter(|limit| value > *limit) {
                failures.push(format!("{value} {what}, at most {limit} allowed"));
            }
        }
        let megabytes = bytes as f64 / 1e6;
        if let Some(limit) = self.max_megabytes.filter(|limit| megabytes > *limit) {
            failures.push(format!("{megabytes:.2} MB, at most {limit} allowed"));
        }
        let longest = f64::from(stats.size.into_iter().fold(0.0, f32::max));
        if let Some(limit) = self.max_size.filter(|limit| longest > *limit) {
            failures.push(format!("{longest:.3} m long, at most {limit} allowed"));
        }
        if let Some(limit) = self.min_size.filter(|limit| longest < *limit) {
            failures.push(format!("{longest:.3} m long, at least {limit} expected"));
        }
        let levels = stats.levels.len() as u64;
        if let Some(limit) = self.min_levels.filter(|limit| levels < *limit) {
            failures.push(format!(
                "{levels} further levels of detail, at least {limit} expected"
            ));
        }
        failures
    }
}

impl Check {
    /// Compares models with limits and the glTF format. A model that cannot
    /// be read counts as failed.
    pub fn run(&self, access: &Access) -> Result<Checked> {
        let budget = match &self.budget {
            Some(path) => self
                .limits
                .clone()
                .or(Budget::read(&access.input(path)?)?)?,
            None => self.limits.clone(),
        };
        rounds_any(self.reading.subdivide, &self.inputs)?;
        // Nothing is larger or smaller than "nan".
        let sizes = [budget.max_megabytes, budget.max_size, budget.min_size];
        if sizes.into_iter().flatten().any(f64::is_nan) {
            return Err(fail!("a limit is not a number"));
        }
        let check = |path: &Path| -> Result<(Vec<String>, Vec<String>)> {
            let full = access.input(path)?;
            let mut reading = self.reading.clone();
            if !is_usd(path) {
                (reading.subdivide, reading.curves) = (None, None);
            }
            let loaded = reading.load(access, &full)?;
            let bytes = total_bytes(&full, &loaded.asset)?;
            let mut failures = budget.failures(&Stats::new(&loaded.asset)?, bytes);
            let mut notes = loaded.notes;
            let (errors, problems) = problems(&loaded.asset);
            // Files with missing textures would show wrong in a game.
            let missing = notes.extract_if(.., |note| note.contains("is missing"));
            failures.extend(missing.collect::<Vec<_>>());
            failures.extend(unreadable(&loaded.asset));
            notes.retain(|note| !failures.contains(note));
            let (broken, others): (Vec<_>, Vec<_>) = problems
                .into_iter()
                .partition(|text| errors > 0 && text.starts_with("error"));
            failures.extend(broken);
            notes.extend(others);
            Ok((failures, notes))
        };
        let files: Vec<CheckedFile> = self
            .inputs
            .iter()
            .map(|path| {
                let (failures, notes) =
                    check(path).unwrap_or_else(|error| (vec![error.to_string()], Vec::new()));
                CheckedFile {
                    file: path.clone(),
                    failures,
                    notes,
                }
            })
            .collect();
        Ok(Checked {
            passed: files.iter().all(|file| file.failures.is_empty()),
            files,
        })
    }
}

impl fmt::Display for Checked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for file in &self.files {
            let verdict = if file.failures.is_empty() {
                "ok"
            } else {
                "FAILED"
            };
            writeln!(f, "{verdict:<7} {}", file.file.display())?;
            for failure in &file.failures {
                writeln!(f, "        {failure}")?;
            }
            for note in &file.notes {
                writeln!(f, "        note: {note}")?;
            }
        }
        Ok(())
    }
}

/// Options of `diff`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Diff {
    /// The first model.
    pub a: PathBuf,
    /// The second model.
    pub b: PathBuf,
    /// Fail when the surfaces are further apart than this share of the size
    /// of the first, for example 0.01.
    #[arg(long, value_name = "SHARE")]
    #[serde(default)]
    pub max_distance: Option<f64>,
    /// Round USD subdivision surfaces this many times, 0 to 4. Each level
    /// gives four times as many triangles.
    #[arg(long, value_name = "LEVELS", value_parser = clap::value_parser!(u8).range(..=4))]
    #[serde(default)]
    #[schemars(range(max = 4))]
    pub subdivide: Option<u8>,
}

/// Report of `diff`.
#[derive(Debug, Clone, Serialize)]
pub struct Difference {
    /// Whether the distance is within the limit, if one was given.
    pub passed: bool,
    /// Counts that differ, with both values.
    pub changed: Vec<Change>,
    /// Largest distance between the surfaces, in metres; absent when one of
    /// the models has no triangles.
    pub distance: Option<f32>,
    /// Mean distance between the surfaces, in metres.
    pub mean_distance: Option<f32>,
    /// The largest distance as a share of the size of the first model.
    pub distance_share: Option<f64>,
}

/// A count that differs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    /// What was counted.
    pub what: String,
    /// The value in the first model.
    pub a: String,
    /// The value in the second model.
    pub b: String,
}

impl Diff {
    /// Compares two models: counts, and the distance between their surfaces
    /// measured at tens of thousands of points in both directions.
    pub fn run(&self, access: &Access) -> Result<Difference> {
        rounds_any(self.subdivide, [&self.a, &self.b])?;
        let read = |path: &Path| -> Result<(Stats, Asset)> {
            let choices = rounding(path, self.subdivide);
            let mut asset = access
                .load(&access.input(path)?, None, None, choices)?
                .asset;
            asset.decompress()?;
            Ok((Stats::new(&asset)?, asset))
        };
        let ((a, asset_a), (b, asset_b)) = (read(&self.a)?, read(&self.b)?);
        let length = |stats: &Stats| {
            stats
                .animations
                .iter()
                .map(|clip| clip.seconds)
                .sum::<f64>()
        };
        let metres = |v: [f32; 3]| format!("{:.3} x {:.3} x {:.3} m", v[0], v[1], v[2]);
        let rows = [
            (
                "triangles",
                a.triangles.to_string(),
                b.triangles.to_string(),
            ),
            ("vertices", a.vertices.to_string(), b.vertices.to_string()),
            (
                "draw calls",
                a.draw_calls.to_string(),
                b.draw_calls.to_string(),
            ),
            ("nodes", a.nodes.to_string(), b.nodes.to_string()),
            ("meshes", a.meshes.to_string(), b.meshes.to_string()),
            (
                "materials",
                a.materials.to_string(),
                b.materials.to_string(),
            ),
            (
                "images",
                a.images.len().to_string(),
                b.images.len().to_string(),
            ),
            (
                "largest texture",
                a.largest_texture().to_string(),
                b.largest_texture().to_string(),
            ),
            ("skins", format!("{:?}", a.skins), format!("{:?}", b.skins)),
            (
                "morph targets",
                a.morph_targets.to_string(),
                b.morph_targets.to_string(),
            ),
            (
                "animations",
                a.animations.len().to_string(),
                b.animations.len().to_string(),
            ),
            (
                "animation length",
                format!("{:.2} s", length(&a)),
                format!("{:.2} s", length(&b)),
            ),
            (
                "levels",
                format!("{:?}", a.levels),
                format!("{:?}", b.levels),
            ),
            ("size", metres(a.size), metres(b.size)),
            ("lowest corner", metres(a.min), metres(b.min)),
            (
                "open edges",
                a.open_edges.to_string(),
                b.open_edges.to_string(),
            ),
            (
                "extensions",
                a.extensions.join(", "),
                b.extensions.join(", "),
            ),
        ];
        let changed = rows
            .into_iter()
            .filter(|(_, a, b)| a != b)
            .map(|(what, a, b)| Change {
                what: what.to_owned(),
                a,
                b,
            })
            .collect();

        let surface_a = Surface::new(world_triangles(&asset_a)?);
        let surface_b = Surface::new(world_triangles(&asset_b)?);
        let mut report = Difference {
            passed: true,
            changed,
            distance: None,
            mean_distance: None,
            distance_share: None,
        };
        let Some((largest, mean)) = surface_a.separation(&surface_b, 30_000) else {
            let equal = surface_a.is_empty() && surface_b.is_empty();
            report.passed = self.max_distance.is_none() || equal;
            return Ok(report);
        };
        let diagonal = a
            .size
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt();
        let share = f64::from(largest) / diagonal.max(1e-12);
        report.distance = Some(largest);
        report.mean_distance = Some(mean);
        report.distance_share = Some(share);
        report.passed = self.max_distance.is_none_or(|limit| share <= limit);
        Ok(report)
    }
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for Change { what, a, b } in &self.changed {
            writeln!(f, "{what:<17} {a} -> {b}")?;
        }
        if self.changed.is_empty() {
            writeln!(f, "all counts are equal")?;
        }
        match (self.distance, self.mean_distance, self.distance_share) {
            (Some(largest), Some(mean), Some(share)) => writeln!(
                f,
                "surface distance  {largest:.5} m at most ({:.3} % of the size), {mean:.6} m on average{}",
                share * 100.0,
                if self.passed { "" } else { ": TOO FAR" }
            ),
            _ => writeln!(f, "surface distance  not measured: a model has no triangles"),
        }
    }
}

/// Options of `merge`.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct Merge {
    /// The models to put into one file, at least two.
    #[arg(required = true, num_args = 2..)]
    pub inputs: Vec<PathBuf>,
    /// The file to write: .glb, .gltf or .usdz.
    #[arg(short, long)]
    pub output: PathBuf,
    /// Round USD subdivision surfaces this many times, 0 to 4. Each level
    /// gives four times as many triangles.
    #[arg(long, value_name = "LEVELS", value_parser = clap::value_parser!(u8).range(..=4))]
    #[serde(default)]
    #[schemars(range(max = 4))]
    pub subdivide: Option<u8>,
}

impl Merge {
    /// Puts several models into one scene, each below a node named after its
    /// file. Shared data is stored once.
    pub fn run(&self, access: &Access) -> Result<Converted> {
        if self.inputs.len() < 2 {
            return Err(fail!("merging needs at least two models"));
        }
        let inputs = self
            .inputs
            .iter()
            .map(|path| access.input(path))
            .collect::<Result<Vec<_>>>()?;
        rounds_any(self.subdivide, &inputs)?;
        let borrowed: Vec<&Path> = inputs.iter().map(PathBuf::as_path).collect();
        let output = access.output(&self.output, &borrowed)?;
        let mut merged: Option<Asset> = None;
        let (mut all_notes, mut read) = (Vec::new(), Vec::new());
        for path in &inputs {
            let Loaded {
                mut asset,
                notes,
                files,
            } = access.load(path, None, None, rounding(path, self.subdivide))?;
            read.extend(files);
            need_scene(&mut asset);
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            all_notes.extend(notes.into_iter().map(|note| format!("{name}: {note}")));
            let doc = &mut asset.document;
            let scene = doc.scene.map_or(0, Index::get);
            if scene < doc.scenes.len() {
                // Only the default scene takes part.
                doc.scenes.swap(0, scene);
                doc.scenes.truncate(1);
                doc.scene = Some(Index::new(0));
                let children = std::mem::take(&mut doc.scenes[0].nodes);
                let node = doc.push(Node {
                    name: Some(name),
                    children,
                    ..Node::default()
                });
                doc.scenes[0].nodes = vec![node];
            }
            match &mut merged {
                Some(merged) => {
                    merged.merge(asset).about(path)?;
                }
                None => merged = Some(asset),
            }
        }
        let Some(mut asset) = merged else {
            return Err(fail!("nothing to merge"));
        };
        asset.join_scenes();
        asset.dedup()?;
        asset.prune()?;
        Converted::save(access, asset, output, all_notes, &read)
    }
}
