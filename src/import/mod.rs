//! Reading model files of any supported format into a glTF asset.

mod blend;
mod fbx;
mod obj;
mod ply;
mod soup;
mod stl;
#[cfg(feature = "usd")]
mod usd;

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Component, Path, PathBuf};

pub(crate) use blend::load_blend;
use gltf_kit::{Asset, Directory, Image, Index, Limits, Node, Resolver, Scene};
use serde_json::Value;

use crate::error::{fail, About as _, Result};
use crate::scene::roots;
use crate::texture::{self, NormalMaps};

/// The file extensions [`load`] reads.
pub const FORMATS: &[&str] = &[
    "glb", "gltf", "fbx", "obj", "stl", "ply", "usd", "usda", "usdc", "usdz", "blend",
];

/// A loaded model and what a person should know about the conversion.
#[derive(Debug, Default)]
pub struct Loaded {
    /// The model as glTF.
    pub asset: Asset,
    /// Content that was changed, skipped or not found.
    pub notes: Vec<String>,
    /// What was read besides the file itself, links resolved.
    pub(crate) files: Vec<PathBuf>,
}

/// Loads a model by its file extension. Textures are read from the folder of
/// the file, or from anywhere below `resources` when given.
pub fn load(path: &Path, resources: Option<&Path>) -> Result<Loaded> {
    load_below(path, resources, None, Choices::default())
}

/// The most triangles all curves get together where nobody says otherwise.
pub(crate) const CURVES: u32 = 200_000;

/// What a person may decide about the reading of other formats.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Choices {
    pub normal_maps: NormalMaps,
    /// Keep eight joints for a point instead of four.
    pub more_joints: bool,
    /// How many times to round subdivision surfaces.
    pub subdivide: Option<u8>,
    /// The most triangles all curves get together, when a person says it.
    pub curves: Option<u32>,
}

/// What `stored` bytes may grow to. Formats repeat and leave out data, so a
/// file of a few bytes could ask for all memory; none that is meant to be used
/// comes near these numbers.
fn limits(stored: usize) -> Limits {
    let limits = Limits::default();
    Limits {
        max_decoded_bytes: stored
            .saturating_mul(64)
            .clamp(256 << 20, limits.max_decoded_bytes),
        ..limits
    }
}

/// [`load`], refusing what lies outside `root` once links are resolved.
pub(crate) fn load_below(
    path: &Path,
    resources: Option<&Path>,
    root: Option<&Path>,
    choices: Choices,
) -> Result<Loaded> {
    let kind = extension(path);
    let folder = path.parent().unwrap_or(Path::new(""));
    let mut loaded = if matches!(kind.as_str(), "glb" | "gltf") {
        let files = Files {
            folder,
            resources,
            root,
            read: RefCell::default(),
        };
        let main = std::fs::metadata(path).about(path)?.len();
        let mut asset = Asset::open_with(path, &files, limits(main as usize))?;
        asset.limits = limits(asset.buffers.iter().map(Vec::len).sum());
        let mut notes: Vec<String> = asset
            .missing_files
            .iter()
            .map(|(uri, reason)| format!("{uri} is missing: {reason}"))
            .collect();
        notes.extend(texture::turn_normal_maps(
            &mut asset,
            choices.normal_maps,
            true,
        )?);
        Loaded {
            asset,
            notes,
            files: files.read.into_inner(),
        }
    } else if matches!(kind.as_str(), "usd" | "usda" | "usdc" | "usdz") {
        load_usd(path, folder, resources, root, choices)?
    } else if kind == "blend" {
        return Err(fail!(
            "{}: reading .blend files starts Blender, which is not allowed here",
            path.display()
        ));
    } else {
        let bytes = std::fs::read(path).about(path)?;
        let mut context = Context::new(folder, resources, path, bytes.len());
        context.choices = choices;
        match kind.as_str() {
            "fbx" => fbx::load(&bytes, &mut context),
            "obj" => obj::load(&bytes, &mut context),
            "stl" => stl::load(&bytes, &mut context),
            "ply" => ply::load(&bytes, &mut context),
            _ => Err(fail!(
                "cannot read .{kind} files; supported are {}",
                FORMATS.join(", ")
            )),
        }
        .about(path)?;
        let files = context.read;
        let mut asset = context.asset;
        // Morph targets touch few vertices; empty stretches cost nothing.
        asset.sparsify_morphs()?;
        asset.prune()?;
        let mut notes = context.notes;
        notes.extend(texture::turn_normal_maps(
            &mut asset,
            choices.normal_maps,
            false,
        )?);
        Loaded {
            asset,
            notes,
            files,
        }
    };
    loaded.notes.dedup();
    Ok(loaded)
}

#[cfg(feature = "usd")]
fn load_usd(
    path: &Path,
    folder: &Path,
    resources: Option<&Path>,
    root: Option<&Path>,
    choices: Choices,
) -> Result<Loaded> {
    std::fs::File::open(path).about(path)?;
    let mut context = Context::new(folder, resources, path, 0);
    context.choices = choices;
    usd::load(path, root, &mut context).about(path)?;
    let files = context.read;
    let mut asset = context.asset;
    asset.sparsify_morphs()?;
    asset.prune()?;
    let mut notes = context.notes;
    // The format says which way its normal maps point.
    let turned = texture::turn_normal_maps(&mut asset, choices.normal_maps, true)?;
    notes.extend(turned);
    Ok(Loaded {
        asset,
        notes,
        files,
    })
}

#[cfg(not(feature = "usd"))]
fn load_usd(
    path: &Path,
    _: &Path,
    _: Option<&Path>,
    _: Option<&Path>,
    _: Choices,
) -> Result<Loaded> {
    Err(fail!("this meshcook was built without the feature \"usd\"")).about(path)
}

/// The files a `.gltf` names: beside it, or below the resources.
struct Files<'a> {
    folder: &'a Path,
    resources: Option<&'a Path>,
    root: Option<&'a Path>,
    read: RefCell<Vec<PathBuf>>,
}

impl Resolver for Files<'_> {
    fn read(&self, uri: &str, limits: &Limits) -> gltf_kit::Result<Vec<u8>> {
        let beside = self.below(self.folder, self.folder, uri, limits);
        let Some(resources) = self.resources else {
            return beside;
        };
        // `..` may climb up to the resources when they hold the model too.
        beside
            .or_else(|error| {
                self.below(self.folder, resources, uri, limits)
                    .map_err(|_| error)
            })
            .or_else(|error| {
                self.below(resources, resources, uri, limits)
                    .map_err(|_| error)
            })
    }
}

impl Files<'_> {
    fn below(
        &self,
        folder: &Path,
        top: &Path,
        uri: &str,
        limits: &Limits,
    ) -> gltf_kit::Result<Vec<u8>> {
        let files = Directory::new(folder).with_root(top);
        let refuse = |reason: &str| gltf_kit::Error::Uri(uri.to_owned(), reason.to_owned());
        // `Directory` follows links; where they lead shows only here.
        let mut place = folder.to_owned();
        for part in decoded(uri).components() {
            match part {
                Component::ParentDir => {
                    place.pop();
                }
                part => place.push(part),
            }
        }
        let place = place.canonicalize();
        if let (Some(root), Ok(place)) = (self.root, &place) {
            if !place.starts_with(root) {
                return Err(refuse("links to a place outside"));
            }
        }
        let bytes = files.read(uri, limits)?;
        match place {
            Ok(place) => self.read.borrow_mut().push(place),
            Err(_) if self.root.is_some() => return Err(refuse("its place cannot be told")),
            Err(_) => {}
        }
        Ok(bytes)
    }
}

/// A URI as a path: `%20` and the like decoded, `\\` as `/`.
fn decoded(uri: &str) -> PathBuf {
    let mut bytes = Vec::with_capacity(uri.len());
    let mut rest = uri.as_bytes();
    while let [first, more @ ..] = rest {
        let digits = more.get(..2).and_then(|d| std::str::from_utf8(d).ok());
        let byte = digits.and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match byte.filter(|_| *first == b'%') {
            Some(byte) => {
                bytes.push(byte);
                rest = &more[2..];
            }
            None => {
                bytes.push(*first);
                rest = more;
            }
        }
    }
    String::from_utf8_lossy(&bytes).replace('\\', "/").into()
}

/// The lowercase extension of a path.
pub(crate) fn extension(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Gives a file without scenes the one its readers have to assume: all nodes.
pub(crate) fn need_scene(asset: &mut Asset) {
    let doc = &mut asset.document;
    if doc.scenes.is_empty() && !doc.nodes.is_empty() {
        let nodes = roots(doc);
        let scene = doc.push(Scene {
            nodes: nodes.into_iter().map(|n| Index::new(n as u32)).collect(),
            ..Scene::default()
        });
        doc.scene = Some(scene);
    }
}

/// Puts everything under one node that scales and turns the model.
pub fn wrap(asset: &mut Asset, scale: f64, z_up: bool) {
    need_scene(asset);
    let doc = &mut asset.document;
    for scene in 0..doc.scenes.len() {
        let children = std::mem::take(&mut doc.scenes[scene].nodes);
        let node = doc.push(Node {
            name: Some("root".into()),
            children,
            scale: (scale != 1.0).then_some([scale; 3]),
            rotation: z_up.then_some([
                -std::f64::consts::FRAC_1_SQRT_2,
                0.0,
                0.0,
                std::f64::consts::FRAC_1_SQRT_2,
            ]),
            ..Node::default()
        });
        doc.scenes[scene].nodes = vec![node];
    }
}

/// What the importers share: the output and the search for textures.
pub(crate) struct Context {
    pub asset: Asset,
    pub notes: Vec<String>,
    /// The name of the file without its extension.
    pub name: String,
    pub choices: Choices,
    /// Files that were read, links resolved. They belong to the input.
    pub read: Vec<PathBuf>,
    folder: PathBuf,
    /// Files below the folder by lowercase name; filled on first use.
    files: Option<HashMap<String, Vec<PathBuf>>>,
    /// Where else to look.
    resources: Option<PathBuf>,
    /// The pictures added so far by the hash of their content.
    images: HashMap<u64, Vec<Index<Image>>>,
    /// Bytes [`Context::spend`] still allows.
    room: usize,
}

impl Context {
    fn new(folder: &Path, resources: Option<&Path>, path: &Path, size: usize) -> Self {
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut asset = Asset::new(concat!("meshcook ", env!("CARGO_PKG_VERSION")));
        asset.limits = limits(size);
        Self {
            room: asset.limits.max_decoded_bytes.saturating_mul(2),
            asset,
            notes: Vec::new(),
            name,
            choices: Choices::default(),
            read: Vec::new(),
            folder: folder.to_owned(),
            files: None,
            resources: resources.map(Path::to_owned),
            images: HashMap::new(),
        }
    }

    /// Counts data that is larger than what the file stores of it.
    pub fn spend(&mut self, bytes: usize) -> Result<()> {
        self.room = self
            .room
            .checked_sub(bytes)
            .ok_or_else(|| fail!("the file unfolds to too much data"))?;
        Ok(())
    }

    pub fn note(&mut self, note: impl Into<String>) {
        let note = note.into();
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    /// Finds a file an old path names. Only its last part counts, because
    /// exported paths usually belong to another computer; among files of the
    /// same name, the one whose folders match best wins.
    pub fn find(&mut self, written: &str) -> Option<PathBuf> {
        let parts: Vec<String> = written
            .split(['/', '\\'])
            .filter(|part| !part.is_empty() && *part != ".")
            .map(str::to_lowercase)
            .collect();
        let places = [Some(&self.folder), self.resources.as_ref()];
        let files = self.files.get_or_insert_with(|| {
            let mut files = HashMap::new();
            for place in places.into_iter().flatten() {
                let place = match place.as_os_str().is_empty() {
                    true => Path::new("."),
                    false => place,
                };
                list(place, 5, &mut 20_000, &mut files);
            }
            files
        });
        let matching = |path: &PathBuf| {
            let own = path
                .components()
                .rev()
                .map(|part| part.as_os_str().to_string_lossy().to_lowercase());
            own.zip(parts.iter().rev())
                .take_while(|(a, b)| a == *b)
                .count()
        };
        files
            .get(parts.last()?)?
            .iter()
            .max_by_key(|path| {
                (
                    matching(path),
                    path.starts_with(&self.folder),
                    std::cmp::Reverse(path.as_os_str().len()),
                )
            })
            .cloned()
    }

    /// The content of a file the model refers to.
    pub fn open(&mut self, path: &Path) -> Option<Vec<u8>> {
        let bytes = std::fs::read(path).ok()?;
        self.read.extend(path.canonicalize());
        Some(bytes)
    }

    /// Adds a picture, converted to PNG when glTF does not allow its format.
    /// Materials that pack the same pictures share the result.
    pub fn add_image(&mut self, name: &str, bytes: Vec<u8>) -> Result<Index<Image>> {
        let (mime, bytes) = match gltf_kit::sniff_image(&bytes) {
            Some(mime @ ("image/png" | "image/jpeg")) => (mime, bytes),
            _ => ("image/png", texture::png(&texture::decode(&bytes)?)?),
        };
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        let same = self.images.entry(hasher.finish()).or_default();
        for image in same.iter() {
            if self.asset.image_bytes(*image)?.as_ref() == bytes {
                return Ok(*image);
            }
        }
        let image = self.asset.document.push(Image {
            name: Some(name.to_owned()),
            ..Image::default()
        });
        same.push(image);
        self.asset.set_image(image, mime, &bytes)?;
        Ok(image)
    }

    /// Pictures without a place on the surface are not allowed in glTF; such
    /// parts show the corner of the picture, as they do in most programs.
    fn add_coordinates(&mut self) -> Result<()> {
        let mut needed = Vec::new();
        for material in &self.asset.document.materials {
            let mut sets = 0;
            count_sets(&serde_json::to_value(material)?, &mut sets);
            needed.push(sets);
        }
        let mut parts = 0;
        for mesh in 0..self.asset.document.meshes.len() {
            for part in 0..self.asset.document.meshes[mesh].primitives.len() {
                let primitive = &self.asset.document.meshes[mesh].primitives[part];
                let sets = primitive.material.and_then(|m| needed.get(m.get()));
                let missing: Vec<String> = (0..sets.copied().unwrap_or(0))
                    .map(|set| format!("TEXCOORD_{set}"))
                    .filter(|name| !primitive.attributes.contains_key(name))
                    .collect();
                let Some(position) = primitive.attributes.get("POSITION").copied() else {
                    continue;
                };
                if missing.is_empty() {
                    continue;
                }
                let count = self.asset.document[position].count as usize;
                let zeros = vec![[0.0f32; 2]; count];
                let zeros = self
                    .asset
                    .add_vectors(&zeros, Some(gltf_kit::ARRAY_BUFFER), false)?;
                let primitive = &mut self.asset.document.meshes[mesh].primitives[part];
                for name in missing {
                    primitive.attributes.insert(name, zeros);
                }
                parts += 1;
            }
        }
        if parts > 0 {
            self.note(format!(
                "{parts} parts have a texture but no texture coordinates; theirs are 0"
            ));
        }
        Ok(())
    }

    /// Makes `nodes` the scene and completes what glTF requires.
    pub fn finish(&mut self, nodes: Vec<Index<Node>>) -> Result<()> {
        self.add_coordinates()?;
        let name = Some(self.name.clone());
        let doc = &mut self.asset.document;
        let scene = doc.push(Scene {
            name,
            nodes,
            ..Scene::default()
        });
        doc.scene = Some(scene);
        Ok(())
    }
}

/// How many sets of texture coordinates the textures of a material read.
fn count_sets(value: &Value, sets: &mut u64) {
    for (name, value) in value.as_object().into_iter().flatten() {
        if name.ends_with("Texture") && value.get("index").is_some() {
            let set = value.get("texCoord").and_then(Value::as_u64).unwrap_or(0);
            *sets = (*sets).max(set + 1);
        }
        count_sets(value, sets);
    }
}

/// Collects the files below a folder without following links to folders.
fn list(folder: &Path, depth: u32, budget: &mut u32, files: &mut HashMap<String, Vec<PathBuf>>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && depth > 0 {
            list(&entry.path(), depth - 1, budget, files);
        } else if kind.is_file() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            files.entry(name).or_default().push(entry.path());
        }
    }
}

/// A name for the output, `None` when empty.
pub(crate) fn named(name: &str) -> Option<String> {
    (!name.is_empty()).then(|| name.to_owned())
}

/// An sRGB colour value as linear light.
pub(crate) fn linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}
