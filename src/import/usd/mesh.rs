//! Meshes, simple shapes and the materials of their faces.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use gltf_kit::{Index, Mesh, Node};
use openusd::usd::{Attribute, Prim};
use openusd::vt::Value;
use serde_json::json;

use super::super::soup::{add_primitive, triangulate, unit, Corners, Points};
use super::round::Round;
use super::{children, kind, label, source, values, Converted, Import, Inherited, Skinned};
use crate::error::{fail, Result};

/// The most sets of texture coordinates kept; engines read two.
const COORDINATES: usize = 8;

/// What the values of a [`Layer`] belong to.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum On {
    Mesh,
    Face,
    Point,
    /// A point, with even steps from one to the next.
    Varying,
    Corner,
}

/// Values spread over the surface.
pub(super) struct Layer<T> {
    pub values: Vec<T>,
    pub indices: Option<Vec<i32>>,
    pub on: On,
}

impl<T: Copy> Layer<T> {
    /// One value everywhere.
    pub fn all(value: T) -> Self {
        Self {
            values: vec![value],
            indices: None,
            on: On::Mesh,
        }
    }

    pub fn get(&self, face: usize, point: u32, corner: usize) -> Option<T> {
        let at = match self.on {
            On::Mesh => 0,
            On::Face => face,
            On::Point | On::Varying => point as usize,
            On::Corner => corner,
        };
        let at = match &self.indices {
            Some(indices) => usize::try_from(*indices.get(at)?).ok()?,
            None => at,
        };
        self.values.get(at).copied()
    }

    /// Other values in the same places.
    pub fn with(&self, values: &[T]) -> Self {
        Self {
            values: values.to_vec(),
            indices: self.indices.clone(),
            on: self.on,
        }
    }
}

impl Layer<f32> {
    pub fn wide(self) -> Layer<[f32; 1]> {
        Layer {
            values: self.values.into_iter().map(|v| [v]).collect(),
            indices: self.indices,
            on: self.on,
        }
    }
}

impl Layer<[f32; 1]> {
    pub fn narrow(self) -> Layer<f32> {
        Layer {
            values: self.values.into_flattened(),
            indices: self.indices,
            on: self.on,
        }
    }
}

/// The surface of a mesh before it is cut into triangles.
#[derive(Default)]
pub(super) struct Surface {
    pub points: Vec<[f32; 3]>,
    /// Corners of each face, and the points at all of them.
    pub counts: Vec<i32>,
    pub corners: Vec<i32>,
    pub normals: Option<Layer<[f32; 3]>>,
    pub coordinates: Vec<(String, Layer<[f32; 2]>)>,
    pub colors: Option<Layer<[f32; 4]>>,
    pub opacity: Option<Layer<f32>>,
    /// Whether it bends where nothing says how.
    pub smooth: bool,
    /// Whether the corners run clockwise.
    pub mirrored: bool,
    pub holes: BTreeSet<i32>,
    /// How it is rounded.
    pub round: Option<Round>,
}

impl Surface {
    /// The first corner of each face.
    fn starts(&self) -> Vec<usize> {
        let mut next = 0usize;
        let starts = self.counts.iter().map(|count| {
            let start = next;
            next = next.saturating_add(usize::try_from(*count).unwrap_or(0));
            start
        });
        starts.collect()
    }

    /// Whether its own colours differ from place to place.
    fn varied(&self) -> bool {
        let colors = self.colors.as_ref().is_some_and(|l| l.on != On::Mesh);
        colors || self.opacity.as_ref().is_some_and(|l| l.on != On::Mesh)
    }
}

impl Import<'_> {
    /// Gives a node the shape of a prim.
    pub(super) fn drawn(&mut self, prim: &Prim, here: &Inherited, node: Index<Node>) -> Result<()> {
        let curves = matches!(&*kind(prim), "BasisCurves" | "NurbsCurves");
        let both = values::truth(prim, "doubleSided").unwrap_or(false);
        let both = both || (curves && self.is_ribbon(prim));
        let look = match &here.material {
            Some(path) => self.material(path, both)?,
            None => None,
        };
        // Some faces may have materials of their own.
        let mut subsets: Vec<(Option<usize>, Prim)> = Vec::new();
        for child in children(prim)? {
            if kind(&child) != "GeomSubset" || here.strong {
                continue;
            }
            let own = self.inherit(&child, &Inherited::default());
            let Some(path) = own.material else { continue };
            let faces = values::word(&child, "elementType").is_none_or(|word| word == "face");
            if !faces {
                self.count("parts of a mesh that are not faces were left out", &child);
                continue;
            }
            subsets.push((self.material(&path, both)?, child));
        }
        let skeleton = match &here.skeleton {
            Some(path) => self.skeleton(path)?,
            None => None,
        };
        let looks: Vec<Option<usize>> = subsets.iter().map(|(look, _)| *look).collect();
        let key = format!("{} {look:?} {looks:?} {skeleton:?}", source(prim));
        let converted = match self.meshes.get(&key) {
            Some(known) => known.clone(),
            None => {
                let mut parts = Vec::with_capacity(subsets.len());
                for (look, part) in subsets {
                    let faces = self.list(&part.attribute("indices"), values::integers)?;
                    parts.push((look, faces.unwrap_or_default()));
                }
                let new = self.convert(prim, look, both, parts, skeleton)?;
                self.meshes.insert(key, new.clone());
                new
            }
        };
        let Some(converted) = converted else {
            return Ok(());
        };
        let Converted {
            mesh,
            shapes,
            weighted,
            moves,
        } = converted;
        self.context.asset.document[node].mesh = Some(mesh);
        if weighted || !shapes.is_empty() || moves.is_some() {
            self.skinned.push(Skinned {
                node,
                prim: prim.clone(),
                skeleton,
                motion: here.motion.clone(),
                weighted,
                shapes,
                moves,
            });
        }
        Ok(())
    }

    fn convert(
        &mut self,
        prim: &Prim,
        look: Option<usize>,
        both: bool,
        subsets: Vec<(Option<usize>, Vec<i32>)>,
        skeleton: Option<usize>,
    ) -> Result<Option<Converted>> {
        let kind = kind(prim);
        let solid = kind == "Mesh";
        let mut surface = match &*kind {
            "Mesh" => self.surface(prim, look, &subsets)?,
            "BasisCurves" | "NurbsCurves" => self.strands(prim, look)?,
            kind => {
                let mut surface = shape(prim, kind);
                let (color, opacity) = display(prim);
                surface.colors = color.map(Layer::all);
                surface.opacity = opacity.map(Layer::all);
                surface
            }
        };
        if surface.counts.is_empty() || surface.corners.is_empty() {
            let what = match &*kind {
                "BasisCurves" | "NurbsCurves" => "curves with nothing to draw were left out",
                _ => "meshes without faces were left out",
            };
            self.count(what, prim);
            return Ok(None);
        }
        // Colours show where no material says otherwise.
        self.colors(prim, look, &mut surface);
        let corners: usize = surface.corners.len();
        let sets = 3 + surface.coordinates.len();
        self.context.spend(corners.saturating_mul(16 * sets))?;
        self.context
            .spend(surface.counts.len().saturating_mul(3 * size_of::<usize>()))?;

        let name = prim.path().as_str().to_owned();
        let sizes = surface.counts.iter();
        let sizes = sizes.map(|count| usize::try_from(*count).unwrap_or(0));
        if sizes.fold(0, usize::saturating_add) > corners {
            return Err(fail!("the faces of {name} have more corners than it lists"));
        }
        let mut points = Points {
            positions: std::mem::take(&mut surface.points),
            ..Points::default()
        };
        let weighted = match skeleton.filter(|_| solid) {
            Some(skeleton) => self.weights(prim, skeleton, &mut points)?,
            None => false,
        };
        let mut shapes = match solid {
            true => self.shapes(prim, &mut points)?,
            false => Vec::new(),
        };
        let round = surface.round.take();
        let growth = round
            .as_ref()
            .map_or(1, |round| round.faces() / points.positions.len().max(1) + 1);
        let moves = match solid {
            true => self.moves(prim, &mut points, growth)?,
            false => None,
        };

        // Which part each face belongs to; the last one is all the others.
        let rest = subsets.len();
        let mut part_of = vec![rest; surface.counts.len()];
        for (part, (_, faces)) in subsets.iter().enumerate() {
            for face in faces {
                let slot = usize::try_from(*face).ok();
                if let Some(slot) = slot.and_then(|face| part_of.get_mut(face)) {
                    *slot = part;
                }
            }
        }
        let own = shapes.len();
        shapes.extend(moves.iter().flat_map(|moves| moves.names.clone()));
        let smooth = if let Some(round) = round {
            self.round(prim, round, &mut surface, &mut points, &mut part_of)?
        } else if let Some(moves) = &moves {
            self.move_normals(prim, &mut surface, &mut points, moves)?
        } else if surface.normals.is_none() && surface.smooth {
            bend(&surface, &points.positions)
        } else {
            Vec::new()
        };
        let starts = surface.starts();
        let mut faces: Vec<Vec<usize>> = vec![Vec::new(); rest + 1];
        for (face, part) in part_of.iter().enumerate() {
            if !surface.holes.contains(&(face as i32)) {
                faces[*part].push(face);
            }
        }

        let mut mesh = Mesh {
            name: label(prim),
            ..Mesh::default()
        };
        let looks = subsets.iter().map(|(look, _)| *look).chain([look]);
        for (look, faces) in looks.zip(&faces) {
            if faces.is_empty() {
                continue;
            }
            let plain = look.is_none();
            let look = match look {
                Some(look) => Some(look),
                None => self.plain(&surface, both),
            };
            let wanted = look.map(|look| self.looks[look].coordinates.clone());
            let wanted = wanted.unwrap_or_default();
            let mut lists: Vec<Option<&Layer<[f32; 2]>>> = Vec::new();
            for name in &wanted {
                let list = surface.coordinates.iter().find(|(own, _)| own == name);
                if list.is_none() {
                    let what = format!("meshes lack the texture coordinates {name:?}");
                    self.count(what, prim);
                }
                lists.push(list.map(|(_, list)| list));
            }
            let others = surface.coordinates.iter();
            lists.extend(
                others
                    .filter(|(name, _)| !wanted.contains(name))
                    .map(|(_, list)| Some(list)),
            );
            if lists.len() > COORDINATES {
                let what = format!("only {COORDINATES} sets of texture coordinates were kept");
                self.count(what, prim);
                lists.truncate(COORDINATES);
            }
            let varied = surface.varied();
            let reads = look.map(|look| &self.looks[look]);
            let shows = plain || reads.is_some_and(|look| look.color.is_some());
            let fades = plain || reads.is_some_and(|look| look.fades);
            let painted = match reads.filter(|_| !plain) {
                Some(look) => {
                    (look.color.is_some() && surface.colors.is_some())
                        || (look.fades && surface.opacity.is_some())
                }
                None => varied,
            };

            let mut corners = Corners {
                coordinates: vec![Vec::new(); lists.len()],
                colors: vec![Vec::new(); usize::from(painted)],
                ..Corners::default()
            };
            let mut flat: Vec<[f32; 3]> = Vec::new();
            for face in faces {
                let start = starts[*face];
                let count = usize::try_from(surface.counts[*face]).unwrap_or(0);
                if count < 3 {
                    continue;
                }
                flat.clear();
                for corner in &surface.corners[start..start + count] {
                    let point = usize::try_from(*corner).ok();
                    let point = point.and_then(|point| points.positions.get(point));
                    let Some(point) = point else {
                        return Err(fail!("a face of {name} uses a point that does not exist"));
                    };
                    flat.push(*point);
                }
                let triangles = match count {
                    3 => vec![[0, 1, 2]],
                    _ => triangulate(&flat),
                };
                for mut triangle in triangles {
                    if surface.mirrored {
                        triangle.swap(1, 2);
                    }
                    for corner in triangle {
                        let corner = start + corner;
                        let point = surface.corners[corner] as u32;
                        corners.points.push(point);
                        if let Some(normals) = &surface.normals {
                            let normal = normals.get(*face, point, corner);
                            corners.normals.push(normal.unwrap_or_default());
                        } else if let Some(normal) = smooth.get(point as usize) {
                            corners.normals.push(*normal);
                        }
                        for (list, out) in lists.iter().zip(&mut corners.coordinates) {
                            let place = list.and_then(|l| l.get(*face, point, corner));
                            let [u, v] = place.unwrap_or_default();
                            out.push([u, 1.0 - v]);
                        }
                        if let Some(out) = corners.colors.first_mut() {
                            let layer = surface.colors.as_ref();
                            let color = layer.and_then(|l| l.get(*face, point, corner));
                            let mut color = color.unwrap_or([1.0; 4]);
                            if !shows {
                                color = [1.0; 4];
                            }
                            let layer = surface.opacity.as_ref();
                            let alpha = layer.and_then(|l| l.get(*face, point, corner));
                            color[3] = alpha.filter(|_| fades).unwrap_or(1.0);
                            out.push(color);
                        }
                    }
                }
            }
            let material = look.map(|look| self.looks[look].material);
            let asset = &mut self.context.asset;
            if let Some(primitive) = add_primitive(asset, &points, &corners, material)? {
                mesh.primitives.push(primitive);
            }
        }
        if mesh.primitives.is_empty() {
            self.count("meshes without faces were left out", prim);
            return Ok(None);
        }
        if !shapes.is_empty() {
            mesh.weights = vec![0.0; shapes.len()];
            mesh.extras = Some(json!({ "targetNames": shapes }));
        }
        let mesh = self.context.asset.document.push(mesh);
        shapes.truncate(own);
        Ok(Some(Converted {
            mesh,
            shapes: Rc::new(shapes),
            weighted,
            moves: moves.map(Rc::new),
        }))
    }

    /// Reads a `Mesh` prim.
    fn surface(
        &mut self,
        prim: &Prim,
        look: Option<usize>,
        subsets: &[(Option<usize>, Vec<i32>)],
    ) -> Result<Surface> {
        let mut integers = |name: &str| self.list(&prim.attribute(name), values::integers);
        let counts = integers("faceVertexCounts")?.unwrap_or_default();
        let corners = integers("faceVertexIndices")?.unwrap_or_default();
        let holes = integers("holeIndices")?.unwrap_or_default();
        let points = prim.attribute("points");
        let scheme = values::word(prim, "subdivisionScheme");
        let scheme = scheme.unwrap_or_else(|| "catmullClark".to_owned());
        let smooth = scheme != "none";
        let mut surface = Surface {
            points: self.list(&points, values::vectors3)?.unwrap_or_default(),
            counts,
            corners,
            smooth,
            mirrored: values::word(prim, "orientation").is_some_and(|word| word == "leftHanded"),
            holes: holes.into_iter().collect(),
            ..Surface::default()
        };
        if surface.points.is_empty() && !surface.corners.is_empty() {
            self.count("meshes without points were left out", prim);
            surface.counts.clear();
            surface.corners.clear();
        }
        if smooth {
            surface.round = self.rounding(prim, &scheme, &surface)?;
        }

        let all = prim.authored_attributes_in_namespace("primvars")?;
        let find = |name: &str| all.iter().find(|attribute| attribute.name() == name);
        let old = prim.attribute("normals");
        let normals = match find("primvars:normals") {
            Some(attribute) => self.layer(prim, attribute, &surface, On::Mesh, values::vectors3)?,
            None => self.layer(prim, &old, &surface, On::Point, values::vectors3)?,
        };
        surface.normals = normals;
        surface.colors = self.colored(prim, look, subsets, &surface, find)?;
        if let Some(attribute) = find("primvars:displayOpacity") {
            surface.opacity = self.layer(prim, attribute, &surface, On::Mesh, values::floats)?;
        }
        for set in self.sets(prim)? {
            if let Some(layer) = self.layer(prim, &set, &surface, On::Mesh, values::vectors2)? {
                let name = set.name().trim_start_matches("primvars:").to_owned();
                surface.coordinates.push((name, layer));
            }
        }
        Ok(surface)
    }

    /// The attributes with texture coordinates.
    pub(super) fn sets(&self, prim: &Prim) -> Result<Vec<Attribute>> {
        let mut sets = prim.authored_attributes_in_namespace("primvars")?;
        sets.retain(|attribute| {
            let kind = attribute.type_name().ok().flatten();
            let kind = kind.map(|kind| kind.to_string()).unwrap_or_default();
            let kinds = ["texCoord", "float2[]", "half2[]", "double2[]"];
            kinds.iter().any(|start| kind.starts_with(start)) && kind.ends_with("[]")
        });
        // `st` is what most files call the first set.
        sets.sort_by_key(|set| (set.name() != "primvars:st", set.name().to_owned()));
        Ok(sets)
    }

    /// The colours that count: the ones the materials read, or the ones shown
    /// without a material.
    fn colored<'p>(
        &mut self,
        prim: &Prim,
        look: Option<usize>,
        subsets: &[(Option<usize>, Vec<i32>)],
        surface: &Surface,
        find: impl Fn(&str) -> Option<&'p Attribute>,
    ) -> Result<Option<Layer<[f32; 4]>>> {
        let looks = subsets.iter().map(|(look, _)| *look).chain([look]);
        let looks: Vec<Option<usize>> = looks.collect();
        let mut names = looks.iter().flatten();
        let name = names.find_map(|look| self.looks[*look].color.clone());
        let name = name.unwrap_or_else(|| "displayColor".to_owned());
        let Some(attribute) = find(&format!("primvars:{name}")) else {
            return Ok(None);
        };
        self.layer(prim, attribute, surface, On::Mesh, values::colors)
    }

    /// Drops colours nothing shows, with a note.
    fn colors(&mut self, prim: &Prim, look: Option<usize>, surface: &mut Surface) {
        let shown = look.is_none_or(|look| self.looks[look].color.is_some());
        let varied = surface.colors.as_ref().is_some_and(|l| l.on != On::Mesh);
        if varied && !shown {
            let what = "meshes have colours of their own that their material does not show";
            self.count(what, prim);
        }
    }

    /// Values of an attribute with the places they belong to; `usual` is what
    /// counts when it does not say.
    fn layer<T>(
        &mut self,
        prim: &Prim,
        attribute: &Attribute,
        surface: &Surface,
        usual: On,
        read: impl Fn(Value) -> Option<Vec<T>>,
    ) -> Result<Option<Layer<T>>> {
        let Some(list) = self.list(attribute, read)? else {
            return Ok(None);
        };
        let word = attribute.metadata::<openusd::tf::Token>("interpolation");
        let word = word.ok().flatten();
        let on = match word.as_ref().map(|word| word.as_str()) {
            Some("constant") => On::Mesh,
            Some("uniform") => On::Face,
            Some("vertex") => On::Point,
            Some("varying") => On::Varying,
            Some("faceVarying") => On::Corner,
            _ => usual,
        };
        let indices = prim.attribute(format!("{}:indices", attribute.name()));
        let indices = self.list(&indices, values::integers)?;
        let needed = match on {
            On::Mesh => 1,
            On::Face => surface.counts.len(),
            On::Point | On::Varying => surface.points.len(),
            On::Corner => surface.corners.len(),
        };
        let own = indices.as_ref().map_or(list.len(), Vec::len);
        if own < needed || list.is_empty() {
            let name = attribute.name().trim_start_matches("primvars:");
            self.count(format!("meshes have too few values of {name:?}"), prim);
            return Ok(None);
        }
        Ok(Some(Layer {
            values: list,
            indices,
            on,
        }))
    }

    /// The look of a surface without a material: its colour, when it has one.
    fn plain(&mut self, surface: &Surface, both: bool) -> Option<usize> {
        let colors = surface.colors.as_ref();
        let opacity = surface.opacity.as_ref();
        if colors.is_none() && opacity.is_none() && !both {
            return None;
        }
        // Colours that differ are at the vertices instead.
        let varied = surface.varied();
        let clear = opacity.is_some_and(|l| l.values.iter().any(|v| *v < 1.0));
        let color = match varied {
            true => [1.0; 4],
            false => {
                let color = colors.and_then(|l| l.get(0, 0, 0));
                let mut color = color.unwrap_or([1.0; 4]);
                color[3] = opacity.and_then(|l| l.get(0, 0, 0)).unwrap_or(1.0);
                color
            }
        };
        Some(self.paint(color, both, clear))
    }
}

/// Normals at the points, each the mean of the faces around it, when the
/// points stand at `places`.
pub(super) fn bend(surface: &Surface, places: &[[f32; 3]]) -> Vec<[f32; 3]> {
    let mut sums = vec![[0.0f32; 3]; places.len()];
    let starts = surface.starts();
    for (face, (count, start)) in surface.counts.iter().zip(starts).enumerate() {
        if i32::try_from(face).is_ok_and(|face| surface.holes.contains(&face)) {
            continue;
        }
        let count = usize::try_from(*count).unwrap_or(0);
        let Some(corners) = surface.corners.get(start..start + count) else {
            continue;
        };
        let at = |corner: i32| -> [f32; 3] {
            let point = usize::try_from(corner).ok();
            let point = point.and_then(|point| places.get(point));
            point.copied().unwrap_or_default()
        };
        let mut normal = [0.0f32; 3];
        for (corner, next) in corners.iter().zip(corners.iter().cycle().skip(1)) {
            let (a, b) = (at(*corner), at(*next));
            for (axis, sum) in normal.iter_mut().enumerate() {
                let (y, z) = ((axis + 1) % 3, (axis + 2) % 3);
                *sum += (a[y] - b[y]) * (a[z] + b[z]);
            }
        }
        let sign = if surface.mirrored { -1.0 } else { 1.0 };
        for corner in corners {
            let point = usize::try_from(*corner).ok();
            if let Some(sum) = point.and_then(|point| sums.get_mut(point)) {
                for (sum, normal) in sum.iter_mut().zip(normal) {
                    *sum += normal * sign;
                }
            }
        }
    }
    sums.into_iter().map(unit).collect()
}

/// The surface of a `Cube`, `Sphere` and the like.
fn shape(prim: &Prim, kind: &str) -> Surface {
    let read = |name: &str, usual: f64| {
        let value = values::of(prim, name).and_then(|value| values::number(&value));
        value.filter(|value| value.is_finite()).unwrap_or(usual)
    };
    // Around the axis z: radius and height, with the normal, at the start
    // and the end of each band from the bottom to the top.
    type End = ([f64; 2], [f64; 2]);
    let mut bands: Vec<(End, End)> = Vec::new();
    let arc = |bands: &mut Vec<(End, End)>, radius: f64, from: i32, to: i32, lift: f64| {
        let end = |step: i32| {
            let angle = f64::from(step) * std::f64::consts::PI / 16.0;
            let (sin, cos) = angle.sin_cos();
            let cos = if step.abs() == 8 { 0.0 } else { cos };
            ([cos * radius, sin * radius + lift], [cos, sin])
        };
        bands.extend((from..to).map(|step| (end(step), end(step + 1))));
    };
    let mut axis = values::word(prim, "axis").unwrap_or_else(|| "Z".to_owned());
    let cap = |radius: f64, height: f64, up: f64| {
        let ends = (([0.0, height], [0.0, up]), ([radius, height], [0.0, up]));
        match up < 0.0 {
            true => ends,
            false => (ends.1, ends.0),
        }
    };
    // The side between two circles, which leans when one is smaller.
    let side = |bottom: f64, top: f64, half: f64| {
        let slope = [2.0 * half, bottom - top];
        let length = slope[0].hypot(slope[1]);
        let slope = match length > 1e-12 {
            true => slope.map(|v| v / length),
            false => [1.0, 0.0],
        };
        (([bottom, -half], slope), ([top, half], slope))
    };
    match kind {
        "Cube" => {
            let half = read("size", 2.0) / 2.0;
            return boxed(half);
        }
        "Plane" => {
            let (w, l) = (read("width", 2.0) / 2.0, read("length", 2.0) / 2.0);
            // The width runs along x, or along z when that is the axis's own.
            let flat = [[-w, -l], [w, -l], [w, l], [-w, l]];
            let points = flat.map(|[x, y]| match &*axis {
                "X" => [0.0, y as f32, -x as f32],
                "Y" => [x as f32, 0.0, -y as f32],
                _ => [x as f32, y as f32, 0.0],
            });
            return Surface {
                points: points.to_vec(),
                counts: vec![4],
                corners: vec![0, 1, 2, 3],
                ..Surface::default()
            };
        }
        "Sphere" => {
            axis = "Z".into();
            arc(&mut bands, read("radius", 1.0), -8, 8, 0.0);
        }
        "Cone" => {
            let (radius, half) = (read("radius", 1.0), read("height", 2.0) / 2.0);
            bands.push(cap(radius, -half, -1.0));
            bands.push(side(radius, 0.0, half));
        }
        "Capsule" | "Capsule_1" => {
            let bottom = read("radiusBottom", read("radius", 0.5));
            let top = read("radiusTop", read("radius", 0.5));
            let half = read("height", 1.0) / 2.0;
            arc(&mut bands, bottom, -8, 0, -half);
            bands.push(side(bottom, top, half));
            arc(&mut bands, top, 0, 8, half);
        }
        _ => {
            let bottom = read("radiusBottom", read("radius", 1.0));
            let top = read("radiusTop", read("radius", 1.0));
            let half = read("height", 2.0) / 2.0;
            bands.push(cap(bottom, -half, -1.0));
            bands.push(side(bottom, top, half));
            bands.push(cap(top, half, 1.0));
        }
    }

    const SIDES: usize = 32;
    let place = |[radius, height]: [f64; 2], side: usize| -> [f32; 3] {
        let angle = (side % SIDES) as f64 * std::f64::consts::TAU / SIDES as f64;
        let [x, y, z] = [radius * angle.cos(), radius * angle.sin(), height];
        match &*axis {
            "X" => [z, x, y],
            "Y" => [y, z, x],
            _ => [x, y, z],
        }
        .map(|v| v as f32)
    };
    let mut surface = Surface::default();
    let mut normals = Vec::new();
    let mut known: HashMap<[u32; 3], i32> = HashMap::new();
    for ((from, from_normal), (to, to_normal)) in bands {
        for side in 0..SIDES {
            let mut corners = vec![(from, from_normal, side)];
            if from[0] > 0.0 {
                corners.push((from, from_normal, side + 1));
            }
            if to[0] > 0.0 {
                corners.push((to, to_normal, side + 1));
            }
            corners.push((to, to_normal, side));
            surface.counts.push(corners.len() as i32);
            for (at, normal, side) in corners {
                let point = place(at, side);
                let next = surface.points.len() as i32;
                let index = *known.entry(point.map(f32::to_bits)).or_insert(next);
                if index == next {
                    surface.points.push(point);
                }
                surface.corners.push(index);
                normals.push(place(normal, side));
            }
        }
    }
    surface.normals = Some(Layer {
        values: normals,
        indices: None,
        on: On::Corner,
    });
    surface
}

fn boxed(half: f64) -> Surface {
    let mut surface = Surface::default();
    let half = half as f32;
    for corner in 0..8 {
        let side = |bit: i32| if corner & bit == 0 { -half } else { half };
        surface.points.push([side(1), side(2), side(4)]);
    }
    for face in [
        [0, 2, 3, 1],
        [4, 5, 7, 6],
        [0, 1, 5, 4],
        [2, 6, 7, 3],
        [0, 4, 6, 2],
        [1, 3, 7, 5],
    ] {
        surface.counts.push(4);
        surface.corners.extend(face);
    }
    surface
}

/// Reads the display colour of a simple shape.
fn display(prim: &Prim) -> (Option<[f32; 4]>, Option<f32>) {
    let first = |name: &str| values::of(prim, name);
    let color = first("primvars:displayColor").and_then(values::colors);
    let opacity = first("primvars:displayOpacity").and_then(values::floats);
    (
        color.and_then(|list| list.first().copied()),
        opacity.and_then(|list| list.first().copied()),
    )
}
