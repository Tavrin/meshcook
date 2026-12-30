//! USD: nodes, meshes, materials, skins, instances and their animation.

mod curves;
mod files;
mod material;
mod mesh;
mod moving;
mod round;
mod skeleton;
mod slant;
mod subdivide;
mod unfold;
mod values;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use glam::{DMat3, DMat4, DQuat, DVec3};
use gltf_kit::{
    Animation, AnimationSampler, Camera, Channel, ChannelTarget, Image, Index, Mesh, Node,
    Orthographic, Perspective, Sampler, Texture,
};
use openusd::ar::CacheScope;
use openusd::pcp::CompositionDiagnostic as Problem;
use openusd::sdf;
use openusd::usd::{Attribute, AttributeQuery, Prim, PrimPredicate, Stage, TimeCode};
use openusd::vt::Value;
use serde_json::{json, Value as Json};

use self::curves::Strands;
use self::files::Files;
use self::material::Look;
use self::moving::Moves;
use self::skeleton::Skeleton;
use super::{named, wrap, Context};
use crate::error::{fail, Error, Result};

/// How deep nodes may hang below each other. Prototypes may hold themselves.
const DEPTH: usize = 256;
/// The memory of a composed prim, about.
const PRIM: usize = 4096;

impl From<openusd::Error> for Error {
    fn from(error: openusd::Error) -> Self {
        Self(error.to_string())
    }
}

/// Reads the USD model at `path`; links may not lead out of `root`.
pub(super) fn load(path: &Path, root: Option<&Path>, context: &mut Context) -> Result<()> {
    // Layers nest deeper than the stack of a thread of a server allows, and
    // the reader of the format is young: what it stumbles over is an error.
    let read = || catch_unwind(AssertUnwindSafe(|| read(path, root, context)));
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(scope, read)?;
        match thread.join() {
            Ok(Ok(result)) => result,
            _ => Err(fail!("the USD reader failed on this file")),
        }
    })
}

fn read(path: &Path, root: Option<&Path>, context: &mut Context) -> Result<()> {
    let _scope = CacheScope::begin();
    let folder = path.parent().unwrap_or(Path::new(""));
    let files = Files::new(folder, context.resources.as_deref(), root)?;
    let full = std::path::absolute(path)?;
    let full = full.to_string_lossy();
    let registry = sdf::LayerRegistry::new(Box::new(files.clone()));
    // The layers stay open, so that the stage does not read them again.
    let layers = unfold::check(&registry, &full)?;
    let stage = Stage::builder().registry(registry).open(&full)?;
    drop(layers);
    // The model may consist of many files; all count.
    let mut limits = super::limits(usize::try_from(files.used()).unwrap_or(usize::MAX));
    if context.choices.subdivide.is_some_and(|levels| levels > 0) {
        // A person asked for more than the file holds.
        limits = gltf_kit::Limits::default();
    }
    context.asset.limits = limits.clone();
    context.room = limits.max_decoded_bytes.saturating_mul(2);

    let number = |name: &str| values::number(&stage.stage_metadata(name).ok()??);
    let range = number("startTimeCode").zip(number("endTimeCode"));
    let mut import = Import {
        stage: &stage,
        context,
        files: files.clone(),
        rate: Some(stage.time_codes_per_second())
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .unwrap_or(24.0),
        range: range.filter(|(start, end)| end > start),
        meters: number("metersPerUnit").unwrap_or(0.01),
        roots: Vec::new(),
        tracks: Vec::new(),
        tally: BTreeMap::new(),
        looks: Vec::new(),
        materials: HashMap::new(),
        paints: HashMap::new(),
        pictures: HashMap::new(),
        images: HashMap::new(),
        textures: HashMap::new(),
        meshes: HashMap::new(),
        round_triangles: 0,
        strands: Vec::new(),
        strand_of: HashMap::new(),
        fineness: HashMap::new(),
        skeletons: Vec::new(),
        skinned: Vec::new(),
        skins: HashMap::new(),
    };
    if !(import.meters.is_finite() && import.meters > 0.0) {
        import
            .context
            .note("the file has no usable unit; centimetres were assumed");
        import.meters = 0.01;
    }
    import.scene()?;
    import.curves()?;
    import.skins()?;
    import.slants()?;
    import.animation()?;
    import.report();
    import.context.read = files.known();
    let (meters, nodes) = (import.meters, std::mem::take(&mut import.roots));
    if nodes.is_empty() {
        let notes = context.notes.join("; ");
        return Err(match notes.is_empty() {
            true => fail!("the file holds no model"),
            false => fail!("the file holds no model: {notes}"),
        });
    }
    context.finish(nodes)?;
    let up = stage.stage_metadata("upAxis").ok().flatten();
    let z_up = up.is_some_and(|up| values::first_word(&up).as_deref() == Some("Z"));
    if z_up || meters != 1.0 {
        wrap(&mut context.asset, meters, z_up);
    }
    Ok(())
}

/// What prims pass on to those below them.
#[derive(Clone, Default)]
struct Inherited {
    material: Option<sdf::Path>,
    /// Whether that material wins over ones named further down.
    strong: bool,
    skeleton: Option<sdf::Path>,
    motion: Option<sdf::Path>,
}

/// An animated property of a node; times in time codes.
struct Track {
    node: Index<Node>,
    path: &'static str,
    times: Vec<f64>,
    /// The values of all times one after another.
    values: Vec<f32>,
    /// Whether each value holds until the next.
    held: bool,
}

/// Copies of an instancer that are not shown, by their numbers.
struct Hidden {
    always: HashSet<i64>,
    /// When copies appear and vanish: from each moment on they are shown, or
    /// not. The first is the start.
    at_times: HashMap<i64, Vec<(f64, bool)>>,
    /// The hidden ones while nothing plays, when the file tells them.
    resting: Option<HashSet<i64>>,
}

impl Hidden {
    fn resting(&self, id: i64) -> Option<bool> {
        self.resting.as_ref().map(|ids| !ids.contains(&id))
    }
}

/// A mesh that follows joints or changes shape.
struct Skinned {
    node: Index<Node>,
    prim: Prim,
    skeleton: Option<usize>,
    motion: Option<sdf::Path>,
    /// Whether its points have weights.
    weighted: bool,
    shapes: Rc<Vec<String>>,
    moves: Option<Rc<Moves>>,
}

/// A converted mesh.
#[derive(Clone)]
struct Converted {
    mesh: Index<Mesh>,
    /// The names of the shapes that a `SkelAnimation` moves.
    shapes: Rc<Vec<String>>,
    /// Whether its points have weights.
    weighted: bool,
    /// How it moves point by point, through shapes that follow the others.
    moves: Option<Rc<Moves>>,
}

/// An image and how it repeats.
type Shown = (Index<Image>, Option<Index<Sampler>>);

struct Import<'a> {
    stage: &'a Stage,
    context: &'a mut Context,
    files: Files,
    /// Time codes in a second.
    rate: f64,
    range: Option<(f64, f64)>,
    /// The size of a unit.
    meters: f64,
    roots: Vec<Index<Node>>,
    tracks: Vec<Track>,
    /// How often something was left out, and where first.
    tally: BTreeMap<String, (usize, String)>,
    looks: Vec<Look>,
    /// Looks by the path of the material and whether both sides show.
    materials: HashMap<(String, bool), usize>,
    /// Looks made of a colour alone.
    paints: HashMap<([u32; 4], bool, bool), usize>,
    /// The content of texture files by resolved path.
    pictures: HashMap<String, Option<Rc<Vec<u8>>>>,
    /// Images by what they were made of.
    images: HashMap<String, Index<Image>>,
    /// Textures by their image and how it repeats.
    textures: HashMap<Shown, Index<Texture>>,
    meshes: HashMap<String, Option<Converted>>,
    /// The triangles all rounded meshes have together.
    round_triangles: usize,
    /// Curves, which wait until it is known how many there are.
    strands: Vec<Strands>,
    /// Their places in that list by node, copies included.
    strand_of: HashMap<Index<Node>, usize>,
    /// How fine each of them is drawn, by the path of its prim.
    fineness: HashMap<String, (usize, usize)>,
    skeletons: Vec<Skeleton>,
    skinned: Vec<Skinned>,
    skins: HashMap<(usize, [u64; 16]), Index<gltf_kit::Skin>>,
}

/// Prims to draw, those inside instances too.
fn children(prim: &Prim) -> Result<Vec<Prim>> {
    Ok(prim.filtered_children(PrimPredicate::DEFAULT_PROXIES)?)
}

fn kind(prim: &Prim) -> String {
    let name = prim.type_name().ok().flatten();
    name.map(|name| name.as_str().to_owned())
        .unwrap_or_default()
}

/// The path of the prim, for all instances the one of what they show.
fn source(prim: &Prim) -> String {
    match prim.prim_in_prototype() {
        Ok(Some(shared)) => shared.path().as_str().to_owned(),
        _ => prim.path().as_str().to_owned(),
    }
}

/// The first target of a relationship.
fn target(prim: &Prim, name: &str) -> Option<sdf::Path> {
    let targets = prim.relationship(name).forwarded_targets().ok()?;
    targets.into_iter().next()
}

/// The name a person gave the prim.
fn label(prim: &Prim) -> Option<String> {
    let shown = prim.metadata::<String>("displayName").ok().flatten();
    shown
        .filter(|name| !name.is_empty())
        .or_else(|| named(prim.path().name().unwrap_or_default()))
}

impl Import<'_> {
    /// Turns a value into what is needed of it, once its memory is paid for.
    fn paid<T>(
        &mut self,
        value: Option<Value>,
        read: impl FnOnce(Value) -> Option<T>,
    ) -> Result<Option<T>> {
        let Some(value) = value else {
            return Ok(None);
        };
        self.context.spend(values::weight(&value))?;
        Ok(read(value))
    }

    /// The list an attribute holds, see [`Import::paid`].
    fn list<T>(
        &mut self,
        attribute: &Attribute,
        read: impl FnOnce(Value) -> Option<T>,
    ) -> Result<Option<T>> {
        self.paid(values::first(attribute), read)
    }

    /// Counts something that needs a note, see [`Import::report`].
    fn count(&mut self, what: impl Into<String>, prim: &Prim) {
        let first = || (0, prim.path().as_str().to_owned());
        self.tally.entry(what.into()).or_insert_with(first).0 += 1;
    }

    fn scene(&mut self) -> Result<()> {
        let top = self
            .stage
            .prim("/")
            .map_err(|error| Error(error.to_string()))?;
        // The default prim is what references to the file ask for; who opens
        // the file itself sees all of it.
        for prim in children(&top)? {
            if let Some((node, _)) = self.walk(&prim, &Inherited::default(), 0)? {
                self.roots.push(node);
            }
        }
        Ok(())
    }

    /// Adds the prim and all below it. Also tells whether it ignores where
    /// its parent is.
    fn walk(
        &mut self,
        prim: &Prim,
        above: &Inherited,
        depth: usize,
    ) -> Result<Option<(Index<Node>, bool)>> {
        if depth > DEPTH {
            return Err(fail!("its parts nest too deep"));
        }
        self.context.spend(PRIM)?;
        let kind = kind(prim);
        let skipped = ["Material", "Shader", "NodeGraph", "GeomSubset"];
        let skipped = skipped.contains(&&*kind)
            || matches!(&*kind, "SkelAnimation" | "BlendShape")
            || ["Render", "Physics", "Collection"]
                .iter()
                .any(|start| kind.starts_with(start));
        if skipped {
            return Ok(None);
        }
        let purpose = values::word(prim, "purpose").unwrap_or_default();
        if matches!(&*purpose, "guide" | "proxy") && kind != "Skeleton" {
            self.count(format!("parts for {purpose} display were left out"), prim);
            return Ok(None);
        }
        let visibility = prim.attribute("visibility").time_sample_times();
        if visibility.is_ok_and(|times| times.len() > 1) {
            self.count("parts appear or vanish over time, which was left out", prim);
        } else if values::word(prim, "visibility").is_some_and(|word| word == "invisible") {
            self.count("hidden parts were left out", prim);
            return Ok(None);
        }
        let here = self.inherit(prim, above);
        let order = self.list(&prim.attribute("xformOpOrder"), values::words)?;
        let order = order.unwrap_or_default();
        self.context.spend(order.len().saturating_mul(256))?;
        let steps = Steps::new(prim, order);
        let name = label(prim);
        self.context.spend(name.as_ref().map_or(0, String::len))?;
        let index = self.context.asset.document.push(Node {
            name,
            ..Node::default()
        });
        if let Some(count) = steps.unknown {
            self.count(count, prim);
        }
        self.place(index, &steps, prim)?;
        let reset = steps.reset;
        drop(steps);
        let mut below = Vec::new();
        match &*kind {
            "Mesh" | "Cube" | "Sphere" | "Cylinder" | "Cylinder_1" | "Cone" | "Capsule"
            | "Capsule_1" | "Plane" => self.drawn(prim, &here, index)?,
            "PointInstancer" => {
                below = self.instancer(prim, depth)?;
            }
            "Skeleton" => self.skeleton_nodes(prim, &here, index)?,
            "Camera" => self.camera(prim, index),
            "BasisCurves" | "NurbsCurves" => {
                self.strand_of.insert(index, self.strands.len());
                self.strands.push(Strands {
                    node: index,
                    prim: prim.clone(),
                    here: here.clone(),
                    copies: Vec::new(),
                });
            }
            "HermiteCurves" | "NurbsPatch" | "Points" | "TetMesh" | "Volume" => {
                self.count(format!("{kind} prims were left out"), prim);
            }
            kind if kind.ends_with("Light") || kind.starts_with("DomeLight") => {
                self.light(prim, kind, index);
            }
            _ => {}
        }
        if kind != "PointInstancer" {
            for child in children(prim)? {
                match self.walk(&child, &here, depth + 1)? {
                    Some((node, true)) => self.roots.push(node),
                    Some((node, false)) => below.push(node),
                    None => {}
                }
            }
        }
        // Folders of materials and the like leave nothing behind.
        let doc = &mut self.context.asset.document;
        if below.is_empty()
            && matches!(&*kind, "Scope" | "")
            && doc.nodes.len() == index.get() + 1
            && doc[index].mesh.is_none()
        {
            doc.nodes.pop();
            self.tracks.retain(|track| track.node != index);
            return Ok(None);
        }
        doc[index].children.extend(below);
        Ok(Some((index, reset)))
    }

    /// What holds at the prim and below it.
    fn inherit(&mut self, prim: &Prim, above: &Inherited) -> Inherited {
        let mut here = above.clone();
        if !above.strong {
            let names = [
                "material:binding:preview",
                "material:binding",
                "material:binding:full",
            ];
            for name in names {
                let Some(material) = target(prim, name) else {
                    continue;
                };
                here.material = Some(material);
                let relationship = prim.relationship(name);
                let strength = relationship.metadata::<openusd::tf::Token>("bindMaterialAs");
                let strength = strength.ok().flatten();
                here.strong = strength.is_some_and(|s| s.as_str() == "strongerThanDescendants");
                break;
            }
        }
        let named = prim.authored_property_names().unwrap_or_default();
        if named
            .iter()
            .any(|name| name.as_str().starts_with("material:binding:collection"))
        {
            let what = "materials bound through collections were left out";
            self.count(what, prim);
        }
        if let Some(skeleton) = target(prim, "skel:skeleton") {
            here.skeleton = Some(skeleton);
        }
        if let Some(motion) = target(prim, "skel:animationSource") {
            here.motion = Some(motion);
        }
        here
    }

    /// What the parents of a prim pass on to it.
    fn inherit_above(&mut self, path: &sdf::Path) -> Inherited {
        let mut parents: Vec<sdf::Path> = path.ancestors_below_root().collect();
        parents.retain(|parent| parent != path);
        parents.sort_by_key(|parent| parent.as_str().len());
        let mut above = Inherited::default();
        for parent in parents {
            if let Ok(prim) = self.stage.prim(parent) {
                above = self.inherit(&prim, &above);
            }
        }
        above
    }

    /// Copies of the prototypes at the points of an instancer.
    fn instancer(&mut self, prim: &Prim, depth: usize) -> Result<Vec<Index<Node>>> {
        let late = self.late(prim)?;
        let moment = late.unwrap_or(TimeCode::EARLIEST);
        let at = |name: &str| values::at(&prim.attribute(name), moment);
        let which = self.paid(at("protoIndices"), values::integers)?;
        let which = which.unwrap_or_default();
        let places = self.paid(at("positions"), values::vectors3)?;
        let places = places.unwrap_or_default();
        // The finer ones win when a file has both.
        let mut turned = "orientationsf";
        let turns = self.paid(at(turned), values::quaternions)?;
        let mut turns = turns.unwrap_or_default();
        if turns.is_empty() {
            turned = "orientations";
            let own = self.paid(at(turned), values::quaternions)?;
            turns = own.unwrap_or_default();
        }
        let sizes = self.paid(at("scales"), values::vectors3)?;
        let sizes = sizes.unwrap_or_default();
        let ids = self.paid(at("ids"), values::longs)?;
        let ids = ids.unwrap_or_default();
        let hidden = self.hidden(prim)?;
        if places.len() < which.len() {
            self.count("instancers have too few positions for their copies", prim);
        }
        self.context
            .spend(which.len().saturating_mul(size_of::<Node>() + 64))?;
        let mut templates: Vec<Option<Index<Node>>> = Vec::new();
        let targets = prim.relationship("prototypes").forwarded_targets()?;
        let first_track = self.tracks.len();
        let first_skinned = self.skinned.len();
        for path in &targets {
            let above = self.inherit_above(path);
            let template = match self.stage.prim(path.clone()) {
                Ok(prim) if prim.is_defined()? => self.walk(&prim, &above, depth + 1)?,
                _ => None,
            };
            templates.push(template.map(|(node, _)| node));
        }
        if self.tracks.len() > first_track || self.skinned.len() > first_skinned {
            let what = "instancers have moving prototypes; only one copy of each moves";
            self.count(what, prim);
        }
        let mut used = vec![false; templates.len()];
        let mut nodes = Vec::new();
        let mut copies = Vec::new();
        let mut lost = 0;
        for (copy, prototype) in which.iter().enumerate() {
            let id = ids.get(copy).copied().unwrap_or(copy as i64);
            if hidden.always.contains(&id) {
                continue;
            }
            let slot = usize::try_from(*prototype).unwrap_or(usize::MAX);
            let (Some(Some(template)), Some(place)) = (templates.get(slot), places.get(copy))
            else {
                lost += 1;
                continue;
            };
            let node = match std::mem::replace(&mut used[slot], true) {
                false => *template,
                true => self.copy(*template)?,
            };
            let node = match hidden.at_times.get(&id) {
                Some(changes) => self.flicker(node, changes, hidden.resting(id))?,
                None => node,
            };
            let turn = turns.get(copy).map(|q| q.map(f64::from));
            let turn = turn.map(|q| DQuat::from_array(q).normalize());
            let turn = turn.filter(|q| q.is_finite() && *q != DQuat::IDENTITY);
            let size = sizes.get(copy).map(|s| s.map(f64::from));
            copies.push(copy);
            nodes.push(self.context.asset.document.push(Node {
                name: Some(format!("copy {copy}")),
                children: vec![node],
                translation: Some(place.map(f64::from)),
                rotation: turn.map(|q| q.to_array()),
                scale: size.filter(|size| *size != [1.0; 3]),
                ..Node::default()
            }));
        }
        if lost > 0 {
            self.context.note(format!(
                "{} names {lost} copies without a prototype or a position",
                prim.path().as_str()
            ));
        }
        if late.is_some() {
            let what = "instancers have no copies at first; the first ones they get were used, \
                        and stay where they appear";
            self.count(what, prim);
        } else {
            self.copies_move(prim, turned, &which, &copies, &nodes)?;
        }
        Ok(nodes)
    }

    /// When an instancer gets its first copies, if it starts without any.
    fn late(&mut self, prim: &Prim) -> Result<Option<TimeCode>> {
        let lists = ["protoIndices", "positions"].map(|name| prim.attribute(name));
        let times = lists
            .iter()
            .filter_map(|list| list.time_sample_times().ok());
        let mut times: Vec<f64> = times.flatten().filter(|time| time.is_finite()).collect();
        times.sort_by(f64::total_cmp);
        times.dedup();
        let [which, places] = lists.map(|list| list.query());
        let room = self.context.room;
        for (slot, time) in times.into_iter().enumerate() {
            let time = TimeCode::new(time);
            let which = self.paid(values::over(&which, time), values::integers)?;
            let places = self.paid(values::over(&places, time), values::vectors3)?;
            self.context.room = room;
            if which.is_some_and(|list| !list.is_empty())
                && places.is_some_and(|list| !list.is_empty())
            {
                return Ok((slot > 0).then_some(time));
            }
        }
        Ok(None)
    }

    /// Reads which copies of an instancer are hidden.
    fn hidden(&mut self, prim: &Prim) -> Result<Hidden> {
        let inactive = prim.metadata::<Value>("inactiveIds").ok().flatten();
        let inactive = self.paid(inactive, values::longs)?;
        let mut hidden = Hidden {
            always: inactive.into_iter().flatten().collect(),
            at_times: HashMap::new(),
            resting: None,
        };
        let attribute = prim.attribute("invisibleIds");
        let times = self.clip(attribute.time_sample_times().unwrap_or_default());
        if times.len() < 2 {
            let own = self.list(&attribute, values::longs)?;
            hidden.always.extend(own.into_iter().flatten());
            return Ok(hidden);
        }
        let start = times[0];
        let query = attribute.query();
        let mut last: Option<HashSet<i64>> = None;
        for time in times {
            let room = self.context.room;
            let ids = self.paid(values::over(&query, TimeCode::new(time)), values::longs)?;
            // Only what changes is kept.
            self.context.room = room;
            let ids: HashSet<i64> = ids.into_iter().flatten().collect();
            for id in last.iter().flat_map(|last| last.symmetric_difference(&ids)) {
                self.context.spend(64)?;
                let shown = !ids.contains(id);
                let changes = hidden.at_times.entry(*id);
                let changes = changes.or_insert_with(|| vec![(start, !shown)]);
                changes.push((time, shown));
            }
            last = Some(ids);
        }
        // What never changed was hidden all the time.
        let last = last.into_iter().flatten();
        let still = last.filter(|id| !hidden.at_times.contains_key(id));
        hidden.always.extend(still);
        let resting = self.paid(values::resting(&attribute), values::longs)?;
        hidden.resting = resting.map(|ids| ids.into_iter().collect());
        Ok(hidden)
    }

    /// Puts a node above another that shows and hides it by its size, which
    /// leaves the motion of the copy itself alone.
    fn flicker(
        &mut self,
        node: Index<Node>,
        changes: &[(f64, bool)],
        resting: Option<bool>,
    ) -> Result<Index<Node>> {
        let bytes = changes.len().saturating_mul(20);
        self.context.spend(size_of::<Node>() + 64 + bytes)?;
        let size = |shown: bool| [f32::from(u8::from(shown)); 3];
        let above = self.context.asset.document.push(Node {
            children: vec![node],
            ..Node::default()
        });
        let first = changes.first().is_none_or(|(_, shown)| *shown);
        self.rest(above, "scale", &size(resting.unwrap_or(first)));
        self.tracks.push(Track {
            node: above,
            path: "scale",
            times: changes.iter().map(|(time, _)| *time).collect(),
            values: changes.iter().flat_map(|(_, shown)| size(*shown)).collect(),
            held: true,
        });
        Ok(above)
    }

    /// Lets the copies of an instancer move: `copies` are their numbers.
    fn copies_move(
        &mut self,
        prim: &Prim,
        turned: &'static str,
        which: &[i32],
        copies: &[usize],
        nodes: &[Index<Node>],
    ) -> Result<()> {
        let mut moving = Vec::new();
        for (name, path) in [
            ("positions", "translation"),
            (turned, "rotation"),
            ("scales", "scale"),
        ] {
            let times = prim.attribute(name).time_sample_times();
            let times = times.unwrap_or_default();
            if times.len() > 1 {
                moving.push((name, path, self.clip(times)));
            }
        }
        if copies.is_empty() {
            return Ok(());
        }
        // Copies that come and go cannot be told from one another.
        let mut stay = true;
        for name in ["protoIndices", "ids"] {
            let attribute = prim.attribute(name);
            let times = attribute.time_sample_times().unwrap_or_default();
            if times.len() < 2 {
                continue;
            }
            let first = values::first(&attribute).and_then(values::longs);
            let query = attribute.query();
            for time in times {
                let next = values::over(&query, TimeCode::new(time));
                let next = self.paid(next, values::longs)?;
                stay &= next == first;
                if !stay {
                    break;
                }
            }
        }
        let bytes = moving.iter().map(|(_, _, times)| {
            let each = times.len().saturating_mul(48).saturating_add(512);
            (copies.len().saturating_mul(each))
                .saturating_add(times.len().saturating_mul(which.len()).saturating_mul(16))
        });
        let bytes = bytes.fold(0, usize::saturating_add);
        if stay && bytes > self.context.room / 4 {
            let what = "instancers move more copies than fit; they stay at the first moment";
            self.count(what, prim);
            return Ok(());
        }
        let mut tracks = Vec::new();
        for (name, path, times) in moving {
            if !stay {
                break;
            }
            self.context
                .spend(bytes / 3 + times.len().saturating_mul(24))?;
            let attribute = prim.attribute(name);
            let read = |value: Option<Value>| -> Option<Vec<f32>> {
                match path {
                    "rotation" => values::quaternions(value?).map(Vec::into_flattened),
                    _ => values::vectors3(value?).map(Vec::into_flattened),
                }
            };
            let width = if path == "rotation" { 4 } else { 3 };
            let mut lists = vec![Vec::new(); copies.len()];
            let mut size = None;
            let query = attribute.query();
            for time in &times {
                let all = read(values::over(&query, TimeCode::new(*time))).unwrap_or_default();
                stay &= *size.get_or_insert(all.len()) == all.len();
                for (copy, list) in copies.iter().zip(&mut lists) {
                    let Some(own) = all.get(copy * width..(copy + 1) * width) else {
                        stay = false;
                        break;
                    };
                    list.extend(own);
                    if path == "rotation" {
                        straighten(list);
                    }
                }
                if !stay {
                    break;
                }
            }
            let resting = read(values::resting(&attribute)).filter(|all| Some(all.len()) == size);
            tracks.push((path, width, times, lists, resting));
        }
        if !stay {
            let what = "instancers change which copies they have; these stay at the first moment";
            self.count(what, prim);
            return Ok(());
        }
        for (path, width, times, lists, resting) in tracks {
            for ((copy, node), list) in copies.iter().zip(nodes).zip(lists) {
                let resting = resting.as_ref();
                let own = resting.and_then(|all| all.get(copy * width..(copy + 1) * width));
                let mut own = own.map(<[f32]>::to_vec);
                if let Some(own) = own.as_mut().filter(|_| path == "rotation") {
                    straighten(own);
                }
                self.track(*node, path, &times, list, own.as_deref());
            }
        }
        Ok(())
    }

    /// A copy of a node and all below it that draws the same meshes.
    fn copy(&mut self, node: Index<Node>) -> Result<Index<Node>> {
        let own = &self.context.asset.document[node];
        let name = own.name.as_ref().map_or(0, String::len);
        let lists = own.weights.len() * 8 + own.children.len() * 4;
        self.context.spend(size_of::<Node>() + 64 + name + lists)?;
        let doc = &mut self.context.asset.document;
        let mut copy = doc[node].clone();
        let children = std::mem::take(&mut copy.children);
        copy.skin = None;
        let copy = doc.push(copy);
        if let Some(slot) = self.strand_of.get(&node).copied() {
            self.strands[slot].copies.push(copy);
            self.strand_of.insert(copy, slot);
        }
        for child in children {
            let child = self.copy(child)?;
            self.context.asset.document[copy].children.push(child);
        }
        Ok(copy)
    }

    /// Gives the node its place, and tracks when it moves.
    fn place(&mut self, node: Index<Node>, steps: &Steps, prim: &Prim) -> Result<()> {
        if steps.list.is_empty() {
            return Ok(());
        }
        let times = steps.times(&mut |bytes| self.context.spend(bytes))?;
        let times = self.clip(times);
        let resting = steps.resting();
        let time = times.first().copied().map(TimeCode::new);
        let matrix = steps.matrix(time.unwrap_or(TimeCode::EARLIEST));
        let same = |other: &DMat4| matrix.abs_diff_eq(*other, 1e-12);
        if times.len() < 2 && resting.as_ref().is_none_or(same) {
            if !matrix.is_finite() {
                self.count("parts have a place that is not finite", prim);
                return Ok(());
            }
            set_place(&mut self.context.asset.document[node], &matrix);
            return Ok(());
        }
        // Each moment needs all steps.
        let size = 80 + 64 * steps.list.len();
        self.context.spend(times.len().saturating_mul(size))?;
        let times = steps.with_turns(times, &mut |more| {
            self.context.spend(more.saturating_mul(size))
        })?;
        let mut sheared = false;
        let mut lists = [Vec::new(), Vec::new(), Vec::new()];
        for time in &times {
            let (place, turn, size, exact) = parts(&steps.matrix(TimeCode::new(*time)));
            sheared |= !exact;
            lists[0].extend(place.map(|v| v as f32));
            lists[1].extend(turn.map(|v| v as f32));
            lists[2].extend(size.map(|v| v as f32));
        }
        if sheared {
            let what = "parts move with a slant, which glTF cannot animate";
            self.count(what, prim);
        }
        let resting = match resting.as_ref().map(parts) {
            Some((place, turn, size, true)) => Some([&place[..], &turn, &size].map(narrow)),
            _ => None,
        };
        let paths = ["translation", "rotation", "scale"];
        for (slot, (path, values)) in paths.into_iter().zip(lists).enumerate() {
            let resting = resting.as_ref().map(|all| &all[slot][..]);
            self.track(node, path, &times, values, resting);
        }
        Ok(())
    }

    /// Adds a track and gives the node its value while nothing plays, which
    /// is the first one where the file has no other. A value that never
    /// changes needs a track only when it differs from the resting one.
    fn track(
        &mut self,
        node: Index<Node>,
        path: &'static str,
        times: &[f64],
        mut values: Vec<f32>,
        resting: Option<&[f32]>,
    ) {
        let width = values.len() / times.len().max(1);
        let Some((first, rest)) = values.split_at_checked(width) else {
            return;
        };
        let resting = resting.filter(|own| own.len() == width && own.iter().all(|v| v.is_finite()));
        if width == 0 || values.iter().any(|v| !v.is_finite()) {
            if let Some(resting) = resting {
                self.rest(node, path, resting);
            }
            return;
        }
        self.rest(node, path, resting.unwrap_or(first));
        let still = |value: &[f32]| value.iter().zip(first).all(|(a, b)| (a - b).abs() < 1e-7);
        let mut times = times.to_vec();
        if rest.chunks_exact(width).all(still) {
            let near = |sign: f32| {
                let mut pairs = resting.unwrap_or(first).iter().zip(first);
                pairs.all(|(a, b)| (a * sign - b).abs() <= 1e-6 * b.abs().max(1.0))
            };
            // A turn and its opposite are the same.
            if near(1.0) || (path == "rotation" && near(-1.0)) {
                return;
            }
            times.truncate(1);
            values.truncate(width);
        }
        self.tracks.push(Track {
            node,
            path,
            times,
            values,
            held: false,
        });
    }

    /// Gives a node the pose it has while nothing plays.
    fn rest(&mut self, node: Index<Node>, path: &str, values: &[f32]) {
        let out = &mut self.context.asset.document[node];
        let wide: Vec<f64> = values.iter().map(|v| f64::from(*v)).collect();
        match path {
            "translation" => out.translation = wide.first_chunk().copied(),
            "rotation" => out.rotation = wide.first_chunk().copied(),
            "scale" => out.scale = wide.first_chunk().copied(),
            _ => out.weights = wide,
        }
    }

    /// Times inside the range the file plays.
    fn clip(&self, mut times: Vec<f64>) -> Vec<f64> {
        times.retain(|time| time.is_finite());
        let Some((start, end)) = self.range else {
            return times;
        };
        if times.len() < 2 || times.iter().all(|time| (start..=end).contains(time)) {
            return times;
        }
        times.retain(|time| *time > start && *time < end);
        times.insert(0, start);
        times.push(end);
        times
    }

    fn animation(&mut self) -> Result<()> {
        let tracks = std::mem::take(&mut self.tracks);
        let first = tracks.iter().filter_map(|track| track.times.first());
        let start = match self.range {
            Some((start, _)) => start,
            None => first.copied().fold(f64::INFINITY, f64::min),
        };
        let mut animation = Animation {
            name: named(&self.context.name),
            ..Animation::default()
        };
        // Tracks of one skeleton share their times.
        let mut inputs: HashMap<Vec<u32>, Index<gltf_kit::Accessor>> = HashMap::new();
        for track in tracks {
            let width = track.values.len() / track.times.len();
            // Times grow strictly even after rounding to single precision.
            let mut input: Vec<[f32; 1]> = Vec::with_capacity(track.times.len());
            let mut output: Vec<f32> = Vec::with_capacity(track.values.len());
            for (time, value) in track.times.iter().zip(track.values.chunks_exact(width)) {
                let time = ((time - start) / self.rate).max(0.0) as f32;
                if input.last().is_some_and(|[last]| time <= *last) {
                    output.truncate(output.len() - width);
                } else {
                    input.push([time]);
                }
                output.extend_from_slice(value);
            }
            let asset = &mut self.context.asset;
            let key = input.iter().map(|[time]| time.to_bits()).collect();
            let input = match inputs.get(&key) {
                Some(known) => *known,
                None => {
                    let added = asset.add_vectors(&input, None, true)?;
                    inputs.insert(key, added);
                    added
                }
            };
            let output = match track.path {
                "rotation" => asset.add_vectors(output.as_chunks::<4>().0, None, false)?,
                "weights" => asset.add_vectors(output.as_chunks::<1>().0, None, false)?,
                _ => asset.add_vectors(output.as_chunks::<3>().0, None, false)?,
            };
            let sampler = animation.samplers.len() as u32;
            animation.samplers.push(AnimationSampler {
                input,
                output,
                interpolation: track.held.then(|| "STEP".to_owned()),
                ..AnimationSampler::default()
            });
            animation.channels.push(Channel {
                sampler,
                target: ChannelTarget {
                    node: Some(track.node),
                    path: track.path.to_owned(),
                    ..ChannelTarget::default()
                },
                ..Channel::default()
            });
        }
        if !animation.channels.is_empty() {
            self.context.asset.document.push(animation);
        }
        Ok(())
    }

    fn camera(&mut self, prim: &Prim, node: Index<Node>) {
        let read = |name: &str| {
            let value = values::number(&values::of(prim, name)?)?;
            (value.is_finite() && value > 0.0).then_some(value)
        };
        let clip = values::of(prim, "clippingRange").and_then(|v| values::vector::<2>(&v));
        let [near, far] = clip.unwrap_or([1.0, 1_000_000.0]);
        let near = (near * self.meters).max(1e-3);
        let far = (far * self.meters).max(near * 1.001);
        let width = read("horizontalAperture").unwrap_or(20.955);
        let height = read("verticalAperture").unwrap_or(15.2908);
        let mut out = Camera {
            name: label(prim),
            ..Camera::default()
        };
        if values::word(prim, "projection").is_some_and(|word| word == "orthographic") {
            // Apertures count in tenths of a unit.
            out.kind = "orthographic".into();
            out.orthographic = Some(Orthographic {
                xmag: width / 20.0 * self.meters,
                ymag: height / 20.0 * self.meters,
                znear: near,
                zfar: far,
                ..Orthographic::default()
            });
        } else {
            let focal = read("focalLength").unwrap_or(50.0);
            out.kind = "perspective".into();
            out.perspective = Some(Perspective {
                aspect_ratio: Some(width / height),
                yfov: 2.0 * (height / (2.0 * focal)).atan(),
                znear: near,
                zfar: Some(far),
                ..Perspective::default()
            });
        }
        let doc = &mut self.context.asset.document;
        let camera = doc.push(out);
        doc[node].camera = Some(camera);
    }

    fn light(&mut self, prim: &Prim, kind: &str, node: Index<Node>) {
        let read = |name: &str| {
            let old = name.trim_start_matches("inputs:");
            let value = values::of(prim, name).or_else(|| values::of(prim, old))?;
            values::number(&value).filter(|v| v.is_finite())
        };
        let cone = read("inputs:shaping:cone:angle").filter(|angle| *angle < 90.0);
        let shape = match kind {
            "DistantLight" => "directional",
            "SphereLight" | "DiskLight" if cone.is_some() => "spot",
            "SphereLight" => "point",
            "RectLight" | "DiskLight" | "CylinderLight" => {
                self.count(format!("{kind} prims became point lights"), prim);
                "point"
            }
            _ => {
                self.count(format!("{kind} prims were left out"), prim);
                return;
            }
        };
        self.context
            .note("USD lights glow by their size: their brightness needs a check");
        let intensity = read("inputs:intensity").unwrap_or(1.0).max(0.0);
        let intensity = intensity * read("inputs:exposure").unwrap_or(0.0).min(64.0).exp2();
        let color = values::of(prim, "inputs:color").and_then(|v| values::vector::<3>(&v));
        let color = color.unwrap_or([1.0; 3]).map(|v| v.clamp(0.0, 1.0));
        let mut out = json!({ "type": shape, "color": color, "intensity": intensity });
        if let Some(name) = label(prim) {
            out["name"] = name.into();
        }
        if let (Some(cone), "spot") = (cone, shape) {
            let outer = cone.max(0.1).to_radians();
            let soft = read("inputs:shaping:cone:softness").unwrap_or(0.0);
            let inner = outer * (1.0 - soft.clamp(0.0, 1.0)).min(0.999);
            out["spot"] = json!({ "innerConeAngle": inner, "outerConeAngle": outer });
        }
        let doc = &mut self.context.asset.document;
        doc.use_extension("KHR_lights_punctual", false);
        let payload = doc
            .extensions
            .entry("KHR_lights_punctual")
            .or_insert_with(|| json!({ "lights": [] }));
        if let Some(lights) = payload.get_mut("lights").and_then(Json::as_array_mut) {
            lights.push(out);
            let light = json!({ "light": lights.len() - 1 });
            doc[node]
                .extensions
                .insert("KHR_lights_punctual".into(), light);
        }
    }

    /// Notes what was counted and what the file refers to in vain.
    fn report(&mut self) {
        let refused = self.files.refused();
        let shown = |path: &str| {
            let short = path.rsplit(['/', '\\']).next().unwrap_or(path);
            short.trim_end_matches(']').to_owned()
        };
        let mut missing = Vec::new();
        for problem in self.stage.composition_errors() {
            match problem {
                Problem::UnresolvedLayer { asset_path, .. }
                | Problem::UnresolvedSublayer { asset_path, .. } => {
                    // Refused ones have their own reason.
                    let outside = |path: &PathBuf| {
                        let name = path.file_name().map(|name| name.to_string_lossy());
                        name.is_some_and(|name| name == shown(&asset_path))
                    };
                    if !refused.iter().any(outside) {
                        missing.push(format!("{} is missing", shown(&asset_path)));
                    }
                }
                Problem::MalformedLayer {
                    asset_path, reason, ..
                }
                | Problem::MalformedSublayer {
                    asset_path, reason, ..
                } => missing.push(format!("{} cannot be read: {reason}", shown(&asset_path))),
                other => missing.push(other.to_string()),
            }
        }
        for path in &refused {
            let name = path.file_name().unwrap_or(path.as_os_str());
            missing.push(format!(
                "{} is missing: it lies outside the folder of the model",
                name.to_string_lossy()
            ));
        }
        let more = missing.len().saturating_sub(20);
        for note in missing.into_iter().take(20) {
            self.context.note(note);
        }
        if more > 0 {
            self.context
                .note(format!("{more} more problems like these"));
        }
        for (what, (count, first)) in std::mem::take(&mut self.tally) {
            self.context.note(match count {
                1 => format!("{what} ({first})"),
                _ => format!("{what} ({count}, first {first})"),
            });
        }
    }
}

/// Numbers in the precision of the file that is written.
fn narrow(values: &[f64]) -> Vec<f32> {
    values.iter().map(|v| *v as f32).collect()
}

/// Gives the last turn of a list the length one, and the sign with which it is
/// close to the one before.
fn straighten(list: &mut [f32]) {
    let Some((before, last)) = list.split_last_chunk_mut::<4>() else {
        return;
    };
    let turn = glam::Quat::from_array(*last);
    let length = turn.length();
    let mut turn = match length > 0.0 && length.is_finite() {
        true => turn / length,
        false => glam::Quat::IDENTITY,
    };
    let before = before.last_chunk::<4>();
    if before.is_some_and(|before| glam::Quat::from_array(*before).dot(turn) < 0.0) {
        turn = -turn;
    }
    *last = turn.to_array();
}

/// Gives a node the place a matrix describes. One with a slant stays a
/// matrix until [`Import::slants`].
fn set_place(node: &mut Node, matrix: &DMat4) {
    if matrix.abs_diff_eq(DMat4::IDENTITY, 1e-12) {
        return;
    }
    let (place, turn, size, exact) = parts(matrix);
    if exact {
        let near = |a: &[f64], b: f64| a.iter().all(|v| (v - b).abs() < 1e-9);
        node.translation = (place != [0.0; 3]).then_some(place);
        node.rotation = (!near(&turn[..3], 0.0)).then_some(turn);
        node.scale = (!near(&size, 1.0)).then_some(size);
    } else {
        node.matrix = Some(matrix.to_cols_array());
    }
}

/// Splits a matrix into place, turn and size, and tells whether that is all
/// there is to it. Sides without length keep a sensible turn.
fn parts(matrix: &DMat4) -> ([f64; 3], [f64; 4], [f64; 3], bool) {
    let place = matrix.w_axis.truncate();
    let mut sides = [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|side| side.truncate());
    let mut size = sides.map(DVec3::length);
    if sides[0].cross(sides[1]).dot(sides[2]) < 0.0 {
        size[0] = -size[0];
    }
    let flat = size.map(|v| v.abs() < 1e-12);
    for side in 0..3 {
        if !flat[side] {
            sides[side] /= size[side];
        }
    }
    let around = |side: usize| ((side + 1) % 3, (side + 2) % 3);
    match flat.iter().filter(|flat| **flat).count() {
        0 => {}
        1 => {
            let side = flat.iter().position(|flat| *flat).unwrap_or(0);
            let (a, b) = around(side);
            sides[side] = sides[a].cross(sides[b]).normalize_or(DVec3::X);
        }
        2 => {
            let side = flat.iter().position(|flat| !flat).unwrap_or(0);
            let (a, b) = around(side);
            sides[a] = sides[side].any_orthonormal_vector();
            sides[b] = sides[side].cross(sides[a]);
        }
        _ => sides = [DVec3::X, DVec3::Y, DVec3::Z],
    }
    let turn = DQuat::from_mat3(&DMat3::from_cols(sides[0], sides[1], sides[2])).normalize();
    let turn = if turn.is_finite() {
        turn
    } else {
        DQuat::IDENTITY
    };
    let again = DMat4::from_scale_rotation_translation(size.into(), turn, place);
    let largest = size.iter().fold(1e-12f64, |a, b| a.max(b.abs()));
    let exact = (0..3).all(|side| {
        let off = (again.col(side) - matrix.col(side)).abs();
        off.max_element() < largest * 1e-5
    });
    (place.to_array(), turn.to_array(), size, exact)
}

/// The operations that place a prim, outermost first.
struct Steps {
    list: Vec<(String, Rc<AttributeQuery>, bool)>,
    /// Whether the place of the parent does not count.
    reset: bool,
    unknown: Option<&'static str>,
}

impl Steps {
    fn new(prim: &Prim, order: Vec<String>) -> Self {
        let mut steps = Self {
            list: Vec::new(),
            reset: false,
            unknown: None,
        };
        let mut known: HashMap<String, Rc<AttributeQuery>> = HashMap::new();
        for name in order {
            if name == "!resetXformStack!" {
                steps.list.clear();
                steps.reset = true;
                continue;
            }
            let plain = name.strip_prefix("!invert!");
            let inverted = plain.is_some();
            let plain = plain.unwrap_or(&name);
            let Some(kind) = plain.split(':').nth(1) else {
                steps.unknown = Some("parts have a transform of an unknown kind");
                continue;
            };
            // A query keeps what it read, so there is one for each name.
            let query = known.entry(plain.to_owned());
            let query = query.or_insert_with(|| Rc::new(prim.attribute(plain).query()));
            let query = Rc::clone(query);
            steps.list.push((kind.to_owned(), query, inverted));
        }
        steps
    }

    /// The moments at which something changes; empty without motion. A single
    /// one counts where the file has another value for while nothing plays.
    /// `spend` is told how many bytes are needed.
    fn times(&self, spend: &mut impl FnMut(usize) -> Result<()>) -> Result<Vec<f64>> {
        let mut times = Vec::new();
        let mut seen = HashSet::new();
        for (_, query, _) in &self.list {
            let attribute = query.attribute();
            if !seen.insert(attribute.name()) {
                continue;
            }
            let own = attribute.time_sample_times().unwrap_or_default();
            if own.len() > 1 || (own.len() == 1 && values::resting(attribute).is_some()) {
                spend(own.len().saturating_mul(size_of::<f64>()))?;
                times.extend(own);
            }
        }
        times.sort_by(f64::total_cmp);
        times.dedup();
        Ok(times)
    }

    /// Adds moments inside long turns, which are written as angles: a
    /// rotation in glTF takes the short way. `spend` is told how many.
    fn with_turns(
        &self,
        times: Vec<f64>,
        spend: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<Vec<f64>> {
        let turns = self
            .list
            .iter()
            .filter(|(kind, ..)| kind.starts_with("rotate"));
        let angles = |time: f64| -> Vec<f64> {
            turns
                .clone()
                .filter_map(|(_, query, _)| values::over(query, TimeCode::new(time)))
                .filter_map(|value| values::numbers(&value))
                .flatten()
                .collect()
        };
        let Some(first) = times.first() else {
            return Ok(times);
        };
        let mut out = vec![*first];
        let mut last = angles(*first);
        for pair in times.windows(2) {
            let next = angles(pair[1]);
            let far = last.iter().zip(&next).map(|(a, b)| (a - b).abs());
            let steps = (far.fold(0.0, f64::max) / 45.0).ceil().clamp(1.0, 4096.0);
            let count = steps as u32;
            spend(count as usize - 1)?;
            out.extend((1..count).map(|i| pair[0] + (pair[1] - pair[0]) * f64::from(i) / steps));
            out.push(pair[1]);
            last = next;
        }
        Ok(out)
    }

    fn matrix(&self, time: TimeCode) -> DMat4 {
        self.product(|query| values::over(query, time))
    }

    /// The place while nothing plays, when the file tells it.
    fn resting(&self) -> Option<DMat4> {
        let told = |(_, query, _): &(String, Rc<AttributeQuery>, bool)| {
            let attribute = query.attribute();
            values::resting(attribute).is_some() || values::first(attribute).is_none()
        };
        let all = self.list.iter().all(told);
        all.then(|| self.product(|query| values::resting(query.attribute())))
            .filter(DMat4::is_finite)
    }

    fn product(&self, read: impl Fn(&AttributeQuery) -> Option<openusd::vt::Value>) -> DMat4 {
        let mut all = DMat4::IDENTITY;
        for (kind, query, inverted) in &self.list {
            let Some(value) = read(query) else {
                continue;
            };
            let step = step(kind, &value).unwrap_or(DMat4::IDENTITY);
            all *= match inverted {
                true if step.determinant() != 0.0 => step.inverse(),
                true => DMat4::IDENTITY,
                false => step,
            };
        }
        all
    }
}

/// The matrix of one operation.
fn step(kind: &str, value: &openusd::vt::Value) -> Option<DMat4> {
    let along = |axis: &str, rest: f64| -> Option<DVec3> {
        let value = values::number(value)?;
        let mut out = DVec3::splat(rest);
        out["XYZ".find(axis)?] = value;
        Some(out)
    };
    let turn = |axis: char, angle: f64| match axis {
        'X' => DMat4::from_rotation_x(angle.to_radians()),
        'Y' => DMat4::from_rotation_y(angle.to_radians()),
        _ => DMat4::from_rotation_z(angle.to_radians()),
    };
    let vector = || values::vector::<3>(value).map(DVec3::from);
    Some(match kind {
        "translate" => DMat4::from_translation(vector()?),
        "scale" => DMat4::from_scale(vector()?),
        "transform" => values::matrices(value.clone())?.first().copied()?,
        "orient" => {
            let turn = DQuat::from_array(values::vector::<4>(value)?).normalize();
            DMat4::from_quat(turn)
        }
        _ => {
            if let Some(axis) = kind.strip_prefix("translate") {
                DMat4::from_translation(along(axis, 0.0)?)
            } else if let Some(axis) = kind.strip_prefix("scale") {
                DMat4::from_scale(along(axis, 1.0)?)
            } else {
                let axes = kind.strip_prefix("rotate")?;
                if axes.len() == 1 {
                    turn(axes.chars().next()?, values::number(value)?)
                } else {
                    // The first axis turns first.
                    let angles = vector()?;
                    let mut all = DMat4::IDENTITY;
                    for axis in axes.chars() {
                        all = turn(axis, angles["XYZ".find(axis)?]) * all;
                    }
                    all
                }
            }
        }
    })
}
