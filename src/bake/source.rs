//! What the original looks like at a point of its surface.

use std::collections::{BTreeMap, BTreeSet};

use glam::{DMat3, DMat4, DVec3, Mat3, Vec2, Vec3};
use gltf_kit::{Asset, Image, Index, Material, TextureInfo};
use image::RgbaImage;
use serde_json::{Map as Object, Value};

use super::each;
use super::kinds::{self, Extras, Finish, Kind as Surface, Member};
use super::normals::{tangents, Smoothing};
use super::tree::{Hit, Shade, Tree, Triangle};
use crate::edit::{is_mirrored, matrix_of, normal_matrix, places, unit, Part, Pose, Slot};
use crate::error::{fail, Result};
use crate::scene::{bounds, mesh_primitives, Draw, Scene};
use crate::surface::threads;
use crate::texture::{decode, dimensions, shrink, to_linear, Role};

/// Pixels of all pictures together; larger ones are shrunk to fit.
const MAX_PIXELS: u64 = 1 << 28;

/// Edges that bend by less are smooth where a model has no normals of its
/// own, as scans mostly have: the cosine of 60 degrees.
const CREASE: f32 = 0.5;

/// Extensions of materials that are understood, or describe the picture
/// file and not the surface; [`kinds::KNOWN`] has more.
const KNOWN: [&str; 3] = [
    "KHR_materials_unlit",
    "KHR_materials_emissive_strength",
    "KHR_materials_pbrSpecularGlossiness",
];

/// The original's surface and materials, as the file shows it while no
/// animation plays, around `center`.
pub(super) struct Source {
    pub tree: Tree,
    /// Subtracted from all positions, for their last digits.
    pub center: DVec3,
    /// Diagonal of the bounds.
    pub size: f64,
    pub materials: Materials,
    /// The kinds of surfaces it has, and that of each primitive drawn, by
    /// mesh and number.
    pub kinds: Vec<Surface>,
    pub used: BTreeMap<(usize, usize), usize>,
    /// The largest thickness of glass, in metres.
    pub thickest: f32,
    pub notes: Vec<String>,
    shapes: Vec<Shape>,
    chunks: Vec<Chunk>,
    paints: Vec<Paint>,
    pictures: Vec<Picture>,
}

/// What the materials have in common.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Materials {
    /// None reacts to light.
    pub unlit: bool,
    pub cut: bool,
    pub blended: bool,
    /// The strongest emission of any.
    pub brightest: f32,
}

/// The vertices of a primitive.
struct Shape {
    indices: Vec<u32>,
    /// Per vertex, or per corner when `by_corner`.
    normals: Vec<[f32; 3]>,
    normals_by_corner: bool,
    tangents: Vec<[f32; 4]>,
    tangents_by_corner: bool,
    /// By set.
    coordinates: BTreeMap<u32, Vec<[f32; 2]>>,
    colors: Vec<[f32; 4]>,
    paint: usize,
}

/// A shape drawn once.
struct Chunk {
    shape: usize,
    /// Number of its first triangle.
    first: u32,
    normal: Mat3,
    direction: Mat3,
    /// Metres in a unit of the mesh.
    scale: f32,
    /// Drawn as in a mirror, with corners two and three swapped.
    mirrored: bool,
}

/// A shape on its way to a chunk.
struct Placed<'a> {
    shape: usize,
    group: usize,
    /// The way of the shape to world.
    world: DMat4,
    /// Metres in a unit of the mesh.
    scale: f32,
    part: &'a Part,
    /// The points in world, when they are not simply those of the part.
    points: Option<Vec<DVec3>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Alpha {
    Opaque,
    Mask(f32),
    Blend,
}

/// A material.
#[derive(Debug, Clone)]
struct Paint {
    color: [f32; 4],
    color_map: Option<Map>,
    metallic: f32,
    roughness: f32,
    /// Metalness in blue and roughness in green, or with `glossy` its
    /// opposite in alpha.
    surface_map: Option<Map>,
    glossy: bool,
    emissive: Vec3,
    emissive_map: Option<Map>,
    normal_map: Option<Map>,
    normal_scale: f32,
    occlusion_map: Option<Map>,
    occlusion_strength: f32,
    alpha: Alpha,
    double_sided: bool,
    finish: Finish,
}

/// A use of a picture.
#[derive(Debug, Clone, Copy)]
pub(super) struct Map {
    picture: usize,
    set: u32,
    /// Two rows of the transform of the coordinates.
    rows: [[f32; 3]; 2],
    wrap: [Wrap; 2],
    /// Whether pixels stay sharp where the picture is magnified, and where it
    /// is made smaller.
    sharp: [bool; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrap {
    Repeat,
    Clamp,
    Mirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Color,
    Data,
    Normal,
}

/// A picture at full size and halved again and again.
struct Picture {
    levels: Vec<RgbaImage>,
    kind: Kind,
    /// Colours count by their alpha.
    weighted: bool,
}

/// What a point of the surface looks like. Colours are light, not sRGB.
#[derive(Debug, Clone, Copy)]
pub(super) struct Look {
    /// To world, with the detail of the normal map.
    pub normal: Vec3,
    /// To world, without it.
    pub smooth: Vec3,
    pub color: Vec3,
    pub alpha: f32,
    pub metallic: f32,
    pub roughness: f32,
    pub emissive: Vec3,
    pub occlusion: f32,
    pub extras: Extras,
}

impl Source {
    /// Reads what the scene draws. The group of a triangle is the draw it
    /// belongs to.
    pub fn new(asset: &Asset, scene: &Scene) -> Result<Self> {
        let doc = &asset.document;
        let mut reader = Reader::default();
        let mut paints: BTreeMap<Option<usize>, usize> = BTreeMap::new();
        let mut list = Vec::new();
        let mut shapes = Vec::new();
        let mut of_mesh: BTreeMap<usize, Vec<(usize, Part)>> = BTreeMap::new();
        let mut painted = BTreeMap::new();
        let mut smoothed = false;
        // Meshes with a skeleton or morph targets that count.
        let moves = |draw: &&Draw| {
            let node = &doc.nodes[draw.node];
            let mesh = doc.meshes.get(draw.mesh);
            node.skin.is_some()
                || !node.weights.is_empty()
                || mesh.is_some_and(|mesh| !mesh.weights.is_empty())
        };
        let moving: BTreeSet<usize> = scene.draws.iter().filter(moves).map(|d| d.mesh).collect();
        for mesh in scene
            .draws
            .iter()
            .map(|draw| draw.mesh)
            .collect::<BTreeSet<_>>()
        {
            let entry = of_mesh.entry(mesh).or_default();
            for (number, primitive) in mesh_primitives(doc, mesh).iter().enumerate() {
                let Some(mut part) = Part::read_used(asset, primitive)? else {
                    continue;
                };
                let material = primitive.material.map(Index::get);
                let paint = match paints.get(&material) {
                    Some(paint) => *paint,
                    None => {
                        let material = match primitive.material {
                            Some(material) => doc.get(material)?.clone(),
                            None => Material::default(),
                        };
                        list.push(reader.paint(asset, &material));
                        paints.insert(primitive.material.map(Index::get), list.len() - 1);
                        list.len() - 1
                    }
                };
                painted.insert((mesh, number), paint);
                let shape = Shape::new(&part, paint, &list[paint])?;
                smoothed |= shape.normals_by_corner;
                if !moving.contains(&mesh) {
                    part.streams.clear();
                }
                entry.push((shapes.len(), part));
                shapes.push(shape);
            }
        }

        // Where everything is, and how much of it.
        let most = (asset.limits.max_decoded_bytes / 32).min(1 << 25);
        let counts = scene.draws.iter().flat_map(|draw| &of_mesh[&draw.mesh]);
        let count: usize = counts.map(|(_, part)| part.indices.len() / 3).sum();
        if count == 0 {
            return Err(fail!("the original draws no triangles"));
        }
        if count > most {
            return Err(fail!(
                "the original draws {count} triangles, more than the {most} that fit"
            ));
        }
        let mut placed = Vec::with_capacity(scene.draws.len());
        let (mut low, mut high) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
        for (group, draw) in scene.draws.iter().enumerate() {
            let pose = Pose::new(asset, scene, draw)?;
            for (own, part) in &of_mesh[&draw.mesh] {
                let (shape, matrices, points) = if pose.bends(part) {
                    let (part, matrices) = pose.bent(part)?;
                    let paint = shapes[*own].paint;
                    let mut shape = Shape::new(&part, paint, &list[paint])?;
                    if matrices.len() > 1 {
                        shape.place(&matrices);
                    }
                    let points = part.positions.iter().zip(0..);
                    let points = points.map(|(p, vertex)| {
                        let point = Vec3::from_array(*p).as_dvec3();
                        matrix_of(&matrices, vertex).transform_point3(point)
                    });
                    let points: Vec<DVec3> = points.collect();
                    shapes.push(shape);
                    (shapes.len() - 1, matrices, Some(points))
                } else {
                    (*own, pose.matrices(part)?, None)
                };
                let mut reach = |corner: DVec3| {
                    (low, high) = (low.min(corner), high.max(corner));
                };
                if let Some(points) = &points {
                    points
                        .iter()
                        .filter(|p| p.is_finite())
                        .copied()
                        .for_each(reach);
                } else {
                    let points = part.positions.iter().map(|p| Vec3::from_array(*p));
                    let corners = bounds(points.filter(|p| p.is_finite()));
                    let Some((a, b)) = corners else { continue };
                    for i in 0..8 {
                        let pick = |axis: usize| if i >> axis & 1 == 0 { a[axis] } else { b[axis] };
                        let corner = Vec3::from_array([0, 1, 2].map(pick)).as_dvec3();
                        reach(matrices[0].transform_point3(corner));
                    }
                }
                placed.push(Placed {
                    shape,
                    group,
                    scale: unit(&matrices),
                    world: match matrices.as_slice() {
                        [world] => *world,
                        _ => DMat4::IDENTITY,
                    },
                    part,
                    points,
                });
            }
        }
        let center = (low + high) / 2.0;
        let mut areas = vec![0.0f64; list.len()];
        let mut thickest = 0.0f32;
        let mut triangles = Vec::with_capacity(count);
        let mut chunks = Vec::new();
        let mut next = 0;
        for item in placed {
            let linear = DMat3::from_mat4(item.world);
            let mirrored = linear.determinant() < 0.0;
            chunks.push(Chunk {
                shape: item.shape,
                first: next,
                normal: normal_matrix(&item.world),
                direction: linear.as_mat3(),
                scale: item.scale,
                mirrored,
            });
            let place = |vertex: u32| {
                let point = match &item.points {
                    Some(points) => points[vertex as usize],
                    None => {
                        let point = item.part.positions[vertex as usize];
                        item.world
                            .transform_point3(Vec3::from_array(point).as_dvec3())
                    }
                };
                (point - center).as_vec3()
            };
            let number = shapes[item.shape].paint;
            let paint = &list[number];
            thickest = thickest.max(paint.finish.thickness() * item.scale);
            let shade = match paint.alpha {
                _ if paint.finish.features.glass => Shade::None,
                Alpha::Opaque => Shade::Full,
                Alpha::Mask(_) => Shade::Cut,
                Alpha::Blend => Shade::None,
            };
            for corners in shapes[item.shape].indices.as_chunks::<3>().0 {
                let [corner, mut b, mut c] = corners.map(place);
                if mirrored {
                    (b, c) = (c, b);
                }
                let triangle = Triangle {
                    corner,
                    sides: [b - corner, c - corner],
                    id: next,
                    group: item.group as u32,
                    // Known once all areas are.
                    kind: 0,
                    shade,
                };
                areas[number] += f64::from(triangle.cross().length());
                triangles.push(triangle);
                next += 1;
            }
        }
        drop(of_mesh);
        if smoothed {
            reader.notes.push(
                "the original has parts without normals; they were taken as smooth where it \
                 bends by less than 60 degrees"
                    .into(),
            );
        }
        let pictures = reader.pictures(asset);
        for paint in &mut list {
            paint.keep(|map| !pictures[map.picture].levels.is_empty());
        }
        let materials = reader.materials(&list);
        let members = list.iter().zip(&areas).map(|(paint, area)| Member {
            finish: &paint.finish,
            double_sided: paint.double_sided,
            area: *area,
        });
        let members: Vec<Member> = members.collect();
        let (kinds, of_paint) = kinds::sort(&members, &mut reader.notes);
        for (index, chunk) in chunks.iter().enumerate() {
            let end = chunks.get(index + 1);
            let end = end.map_or(triangles.len(), |next| next.first as usize);
            let kind = of_paint[shapes[chunk.shape].paint] as u8;
            for triangle in &mut triangles[chunk.first as usize..end] {
                triangle.kind = kind;
            }
        }
        let used = painted.into_iter();
        let used = used
            .map(|(place, paint)| (place, of_paint[paint]))
            .collect();
        Ok(Self {
            tree: Tree::new(triangles).limited(),
            center,
            size: low.distance(high),
            materials,
            kinds,
            used,
            thickest,
            notes: reader.notes,
            shapes,
            chunks,
            paints: list,
            pictures,
        })
    }

    /// The look at a point of the surface, seen by samples `spacing` apart.
    pub fn look(&self, hit: &Hit, spacing: f32) -> Look {
        let triangle = &self.tree.triangles[hit.triangle as usize];
        let (chunk, shape, index) = self.shape(triangle.id);
        let paint = &self.paints[shape.paint];
        let weights = chunk.weights(hit);
        let corner = Corner {
            vertices: std::array::from_fn(|slot| shape.indices[index * 3 + slot] as usize),
            index,
            weights,
        };
        let cross = triangle.cross();
        let area = cross.length() / 2.0;
        let face = cross.normalize_or_zero();
        let near = |map: &Map| self.fetch(shape, map, &corner, area, spacing);

        let normal = corner.mix(&shape.normals, shape.normals_by_corner);
        let own = Vec3::from_array(normal).normalize_or_zero();
        let smooth = (chunk.normal * own).try_normalize().unwrap_or(face);
        let mut normal = smooth;
        if let Some(map) = &paint.normal_map {
            let [x, y, z, _] = near(map);
            let detail = Vec3::new(
                (x * 2.0 - 1.0) * paint.normal_scale,
                (y * 2.0 - 1.0) * paint.normal_scale,
                z * 2.0 - 1.0,
            );
            let [tx, ty, tz, side] = corner.mix(&shape.tangents, shape.tangents_by_corner);
            let tangent = (chunk.direction * Vec3::new(tx, ty, tz)).normalize_or_zero();
            let side = if (side < 0.0) != chunk.mirrored {
                -1.0
            } else {
                1.0
            };
            let across = smooth.cross(tangent) * side;
            let bent = tangent * detail.x + across * detail.y + smooth * detail.z;
            normal = bent.try_normalize().unwrap_or(smooth);
        }

        let mut color = paint.color;
        if !shape.colors.is_empty() {
            let own = corner.mix(&shape.colors, false);
            color = std::array::from_fn(|i| color[i] * own[i]);
        }
        if let Some(map) = &paint.color_map {
            let own = near(map);
            color = std::array::from_fn(|i| color[i] * own[i]);
        }
        let alpha = match paint.alpha {
            Alpha::Opaque => 1.0,
            Alpha::Mask(cutoff) => f32::from(u8::from(color[3] >= cutoff)),
            Alpha::Blend => color[3].clamp(0.0, 1.0),
        };
        let (mut metallic, mut roughness) = (paint.metallic, paint.roughness);
        if let Some(map) = &paint.surface_map {
            let [_, green, blue, opposite] = near(map);
            if paint.glossy {
                roughness = 1.0 - (1.0 - roughness) * opposite;
            } else {
                (metallic, roughness) = (metallic * blue, roughness * green);
            }
        }
        let mut emissive = paint.emissive;
        if let Some(map) = &paint.emissive_map {
            let [red, green, blue, _] = near(map);
            emissive *= Vec3::new(red, green, blue);
        }
        let occlusion = paint.occlusion_map.as_ref().map_or(1.0, |map| {
            1.0 + paint.occlusion_strength * (near(map)[0] - 1.0)
        });
        let mut extras = paint.finish.look(near);
        extras.glass[1] *= chunk.scale;
        Look {
            normal,
            smooth,
            color: Vec3::new(color[0], color[1], color[2]).clamp(Vec3::ZERO, Vec3::ONE),
            alpha,
            metallic: metallic.clamp(0.0, 1.0),
            roughness: roughness.clamp(0.0, 1.0),
            emissive,
            occlusion: occlusion.clamp(0.0, 1.0),
            extras,
        }
    }

    /// Whether a material with holes is solid where it is hit.
    pub fn is_solid(&self, hit: &Hit) -> bool {
        let triangle = &self.tree.triangles[hit.triangle as usize];
        let (chunk, shape, index) = self.shape(triangle.id);
        let paint = &self.paints[shape.paint];
        let Alpha::Mask(cutoff) = paint.alpha else {
            return true;
        };
        let corner = Corner {
            vertices: std::array::from_fn(|slot| shape.indices[index * 3 + slot] as usize),
            index,
            weights: chunk.weights(hit),
        };
        let mut alpha = paint.color[3];
        if !shape.colors.is_empty() {
            alpha *= corner.mix(&shape.colors, false)[3];
        }
        if let Some(map) = &paint.color_map {
            alpha *= self.fetch(shape, map, &corner, 1.0, 0.0)[3];
        }
        alpha >= cutoff
    }

    fn shape(&self, triangle: u32) -> (&Chunk, &Shape, usize) {
        let after = self.chunks.partition_point(|c| c.first <= triangle);
        let chunk = &self.chunks[after - 1];
        let shape = &self.shapes[chunk.shape];
        (chunk, shape, (triangle - chunk.first) as usize)
    }

    /// A picture at a corner mix, from the level whose pixels are as far
    /// apart as the samples.
    fn fetch(
        &self,
        shape: &Shape,
        map: &Map,
        corner: &Corner,
        area: f32,
        spacing: f32,
    ) -> [f32; 4] {
        let picture = &self.pictures[map.picture];
        let list = shape.coordinates.get(&map.set);
        let at = |vertex: usize| {
            let [u, v] = list
                .and_then(|l| l.get(vertex))
                .copied()
                .unwrap_or_default();
            Vec2::from_array(map.rows.map(|row| row[0] * u + row[1] * v + row[2]))
        };
        let [a, b, c] = corner.vertices.map(at);
        let place = a * corner.weights[0] + b * corner.weights[1] + c * corner.weights[2];
        // Uses of pictures without content are gone.
        let Some(full) = picture.levels.first() else {
            return [1.0; 4];
        };
        let size = Vec2::new(full.width() as f32, full.height() as f32);
        let pixels = ((b - a) * size).perp_dot((c - a) * size).abs() / 2.0;
        let step = (pixels / area).sqrt() * spacing;
        let level = if step > 1.0 && step.is_finite() {
            (step.log2().round() as usize).min(picture.levels.len() - 1)
        } else {
            0
        };
        let sharp = map.sharp[usize::from(step > 1.0)];
        picture.at(level, place, map.wrap, sharp)
    }
}

/// A point of a triangle as a mix of its corners.
struct Corner {
    vertices: [usize; 3],
    /// The triangle in its shape.
    index: usize,
    weights: [f32; 3],
}

impl Corner {
    fn mix<const N: usize>(&self, values: &[[f32; N]], by_corner: bool) -> [f32; N] {
        let mut sum = [0.0; N];
        for slot in 0..3 {
            let place = match by_corner {
                true => self.index * 3 + slot,
                false => self.vertices[slot],
            };
            for (sum, value) in sum.iter_mut().zip(values[place]) {
                *sum += value * self.weights[slot];
            }
        }
        sum
    }
}

impl Chunk {
    fn weights(&self, hit: &Hit) -> [f32; 3] {
        let first = 1.0 - hit.u - hit.v;
        match self.mirrored {
            true => [first, hit.v, hit.u],
            false => [first, hit.u, hit.v],
        }
    }
}

impl Paint {
    /// Forgets the textures that have no picture.
    fn keep(&mut self, has_picture: impl Fn(&Map) -> bool) {
        for map in [
            &mut self.color_map,
            &mut self.surface_map,
            &mut self.emissive_map,
            &mut self.normal_map,
            &mut self.occlusion_map,
        ] {
            *map = map.filter(&has_picture);
        }
        self.finish.keep(has_picture);
    }
}

impl Shape {
    /// Turns it to world, where each vertex goes with a matrix of its own.
    fn place(&mut self, matrices: &[DMat4]) {
        let of = |slot: usize, by_corner: bool| match by_corner {
            true => &matrices[self.indices[slot] as usize],
            false => &matrices[slot],
        };
        for (slot, normal) in self.normals.iter_mut().enumerate() {
            let turn = normal_matrix(of(slot, self.normals_by_corner));
            let turned = turn * Vec3::from_array(*normal);
            *normal = turned.normalize_or_zero().to_array();
        }
        for (slot, tangent) in self.tangents.iter_mut().enumerate() {
            let matrix = of(slot, self.tangents_by_corner);
            let [x, y, z, side] = *tangent;
            let turned = DMat3::from_mat4(*matrix).as_mat3() * Vec3::new(x, y, z);
            let [x, y, z] = turned.normalize_or_zero().to_array();
            let mirrored = matrix.determinant() < 0.0;
            *tangent = [x, y, z, if mirrored { -side } else { side }];
        }
        for index in 0..self.indices.len() / 3 {
            let first = index * 3;
            let corners = [0, 1, 2].map(|slot| self.indices[first + slot]);
            if is_mirrored(matrices, corners) {
                self.indices.swap(first + 1, first + 2);
                if self.normals_by_corner {
                    self.normals.swap(first + 1, first + 2);
                }
                if self.tangents_by_corner {
                    self.tangents.swap(first + 1, first + 2);
                }
            }
        }
    }

    fn new(part: &Part, paint: usize, material: &Paint) -> Result<Self> {
        let floats = |name: String| part.floats::<2>(&Slot::attribute(&name));
        let mut coordinates = BTreeMap::new();
        let maps = [
            &material.color_map,
            &material.surface_map,
            &material.emissive_map,
            &material.normal_map,
            &material.occlusion_map,
        ];
        for map in maps.into_iter().flatten().chain(material.finish.maps()) {
            coordinates
                .entry(map.set)
                .or_insert_with(|| floats(format!("TEXCOORD_{}", map.set)));
        }
        let color = Slot::attribute("COLOR_0");
        let mut colors = part.floats::<4>(&color);
        if colors.is_empty() {
            let three = part.floats::<3>(&color).into_iter();
            colors = three.map(|[r, g, b]| [r, g, b, 1.0]).collect();
        }

        let mut normals = part.floats::<3>(&Slot::attribute("NORMAL"));
        let normals_by_corner = normals.is_empty();
        if normals_by_corner {
            let place = places(&part.positions);
            let points: Vec<Vec3> = part
                .positions
                .iter()
                .map(|p| Vec3::from_array(*p))
                .collect();
            let corners = part.indices.as_chunks::<3>().0.iter();
            let corners: Vec<[u32; 3]> = corners.map(|t| t.map(|v| place[v as usize])).collect();
            let smoothing = Smoothing::new(&points, &corners, CREASE);
            let list = smoothing.normals(&points, &corners);
            normals = list.into_iter().map(|n| n.to_array()).collect();
        }
        let mut own = part.floats::<4>(&Slot::attribute("TANGENT"));
        let mut tangents_by_corner = false;
        match &material.normal_map {
            None => own = Vec::new(),
            Some(map) if own.is_empty() => {
                tangents_by_corner = true;
                let mut list = coordinates.get(&map.set).cloned().unwrap_or_default();
                list.resize(part.positions.len(), [0.0; 2]);
                for coordinate in &mut list {
                    if !coordinate.iter().all(|v| v.is_finite()) {
                        *coordinate = [0.0; 2];
                    }
                }
                own = if normals_by_corner {
                    let corners = part.indices.iter();
                    let of = |vertex: &u32| *vertex as usize;
                    let positions: Vec<_> =
                        corners.clone().map(|v| part.positions[of(v)]).collect();
                    let list: Vec<_> = corners.map(|v| list[of(v)]).collect();
                    let order: Vec<u32> = (0..positions.len() as u32).collect();
                    tangents(&positions, &normals, &list, &order)?
                } else {
                    tangents(&part.positions, &normals, &list, &part.indices)?
                };
            }
            Some(_) => {}
        }
        Ok(Self {
            indices: part.indices.clone(),
            normals,
            normals_by_corner,
            tangents: own,
            tangents_by_corner,
            coordinates,
            colors,
            paint,
        })
    }
}

/// A picture as the materials ask for it: the images that may hold it, best
/// first, how it is read, and whether its alpha weighs the colours.
type Request = (Vec<usize>, Kind, bool);

/// Collects materials and the pictures they use.
#[derive(Default)]
struct Reader {
    requests: BTreeMap<Request, usize>,
    notes: Vec<String>,
    /// Materials by what is not carried over.
    lost: BTreeMap<String, usize>,
    glossy: usize,
    unlit: usize,
    /// Materials whose clear coat has bumps of its own.
    bumpy: usize,
}

impl Reader {
    fn paint(&mut self, asset: &Asset, material: &Material) -> Paint {
        let extension = |name: &str| material.extensions.get(name).and_then(Value::as_object);
        let gloss = extension("KHR_materials_pbrSpecularGlossiness");
        let alpha = match material.alpha_mode.as_deref() {
            Some("MASK") => Alpha::Mask(material.alpha_cutoff.unwrap_or(0.5) as f32),
            Some("BLEND") => Alpha::Blend,
            _ => Alpha::Opaque,
        };
        let known = |name: &&String| {
            !(KNOWN.contains(&name.as_str()) || kinds::KNOWN.contains(&name.as_str()))
        };
        for name in material.extensions.keys().filter(known) {
            *self.lost.entry(name.clone()).or_default() += 1;
        }
        let unlit = material.extensions.contains_key("KHR_materials_unlit");
        self.unlit += usize::from(unlit);
        let finish = Finish::new(
            material,
            alpha == Alpha::Blend,
            !unlit,
            &mut |info, kind| self.map(asset, info, kind, false),
        );
        let bumpy = extension("KHR_materials_clearcoat")
            .is_some_and(|coat| coat.contains_key("clearcoatNormalTexture"));
        self.bumpy += usize::from(bumpy && finish.features.coat);
        let strength = extension("KHR_materials_emissive_strength")
            .and_then(|e| e.get("emissiveStrength")?.as_f64())
            .unwrap_or(1.0);
        let emissive = material.emissive_factor.unwrap_or_default();
        let emissive = Vec3::from_array(emissive.map(|v| finite((v * strength) as f32)));
        let mut map = |info: Option<&TextureInfo>, kind, weighted| {
            info.and_then(|info| self.map(asset, info, kind, weighted))
        };

        let base = material.pbr_metallic_roughness.clone().unwrap_or_default();
        let (color, color_info, surface_info, metallic, roughness);
        if let Some(gloss) = gloss {
            let texture = |name: &str| {
                let info = gloss.get(name)?.clone();
                serde_json::from_value::<TextureInfo>(info).ok()
            };
            let factor = gloss.get("diffuseFactor").and_then(Value::as_array);
            let factor = |i: usize| factor.and_then(|f| f.get(i)?.as_f64()).unwrap_or(1.0);
            color = [0, 1, 2, 3].map(factor);
            color_info = texture("diffuseTexture");
            surface_info = texture("specularGlossinessTexture");
            let glossiness = gloss.get("glossinessFactor").and_then(Value::as_f64);
            (metallic, roughness) = (0.0, 1.0 - glossiness.unwrap_or(1.0));
        } else {
            color = base.base_color_factor.unwrap_or([1.0; 4]);
            color_info = base.base_color_texture;
            surface_info = base.metallic_roughness_texture;
            metallic = base.metallic_factor.unwrap_or(1.0);
            roughness = base.roughness_factor.unwrap_or(1.0);
        }
        let color_map = map(color_info.as_ref(), Kind::Color, alpha != Alpha::Opaque);
        let normal = material.normal_texture.as_ref();
        let occlusion = material.occlusion_texture.as_ref();
        let paint = Paint {
            color: color.map(|v| finite(v as f32)),
            color_map,
            metallic: finite(metallic as f32),
            roughness: finite(roughness as f32),
            surface_map: map(surface_info.as_ref(), Kind::Data, false),
            glossy: gloss.is_some(),
            emissive,
            emissive_map: map(material.emissive_texture.as_ref(), Kind::Color, false)
                .filter(|_| emissive != Vec3::ZERO),
            normal_map: map(normal, Kind::Normal, false),
            normal_scale: normal.and_then(|n| n.scale).unwrap_or(1.0) as f32,
            occlusion_map: map(occlusion, Kind::Data, false),
            occlusion_strength: occlusion.and_then(|o| o.strength).unwrap_or(1.0) as f32,
            alpha,
            double_sided: material.double_sided == Some(true),
            finish,
        };
        self.glossy += usize::from(gloss.is_some());
        paint
    }

    /// Notes a use of a texture; `None` when it has no image.
    fn map(
        &mut self,
        asset: &Asset,
        info: &TextureInfo,
        kind: Kind,
        weighted: bool,
    ) -> Option<Map> {
        let doc = &asset.document;
        let texture = doc.get(info.index).ok()?;
        let images: Vec<usize> = texture.images().map(Index::get).collect();
        if images.is_empty() {
            return None;
        }
        let next = self.requests.len();
        let picture = *self
            .requests
            .entry((images, kind, weighted))
            .or_insert(next);
        let sampler = texture.sampler.and_then(|sampler| doc.get(sampler).ok());
        let wrap = |mode: Option<u32>| match mode {
            Some(33071) => Wrap::Clamp,
            Some(33648) => Wrap::Mirror,
            _ => Wrap::Repeat,
        };
        let wrap = sampler.map_or([Wrap::Repeat; 2], |s| [wrap(s.wrap_s), wrap(s.wrap_t)]);

        let filters = sampler.map_or([None; 2], |s| [s.mag_filter, s.min_filter]);
        // Nearest pixel, of the full picture or of its levels.
        let sharp = filters.map(|filter| matches!(filter, Some(9728 | 9984 | 9986)));

        let transform = info.extensions.get("KHR_texture_transform");
        let transform = transform.and_then(Value::as_object);
        let (rows, set) = transform.map_or(([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], None), rows);
        Some(Map {
            picture,
            set: set.or(info.tex_coord).unwrap_or(0),
            rows,
            wrap,
            sharp,
        })
    }

    /// What the materials have in common, with remarks on what is lost.
    fn materials(&mut self, list: &[Paint]) -> Materials {
        for (name, count) in &self.lost {
            self.notes.push(format!(
                "{name} of {count} materials is not baked; the result does without it"
            ));
        }
        if self.bumpy > 0 {
            self.notes.push(format!(
                "the clear coat of {} materials has a normal map of its own, which was left out; \
                 their coat is smooth",
                self.bumpy
            ));
        }
        if self.glossy > 0 {
            self.notes.push(format!(
                "{} materials use specular and glossiness; their diffuse colour and roughness \
                 were taken, the colour of their highlights was not",
                self.glossy
            ));
        }
        if self.unlit > 0 && self.unlit < list.len() {
            self.notes.push(format!(
                "{} of {} materials are unlit; the result is lit everywhere",
                self.unlit,
                list.len()
            ));
        }
        let brightest = list.iter().map(|paint| paint.emissive.max_element());
        Materials {
            unlit: self.unlit == list.len(),
            cut: list.iter().any(|p| matches!(p.alpha, Alpha::Mask(_))),
            blended: list.iter().any(|p| p.alpha == Alpha::Blend),
            brightest: brightest.fold(0.0, f32::max),
        }
    }

    /// Decodes the pictures, on several threads.
    fn pictures(&mut self, asset: &Asset) -> Vec<Picture> {
        let mut requests: Vec<(&Request, usize)> = self
            .requests
            .iter()
            .map(|(request, id)| (request, *id))
            .collect();
        requests.sort_by_key(|(_, id)| *id);
        // So many large pictures may not fit into memory.
        let mut sizes = Vec::with_capacity(requests.len());
        for (request, _) in &requests {
            let sides = request.0.iter().filter_map(|image| {
                let bytes = asset.image_bytes(Index::<Image>::new(*image as u32)).ok()?;
                // Some formats tell only when they are read.
                dimensions(&bytes).or_else(|| {
                    let picture = decode(&bytes).ok()?;
                    Some((picture.width(), picture.height()))
                })
            });
            sizes.push(sides.max().unwrap_or((0, 0)));
        }
        let largest = sizes
            .iter()
            .map(|(width, height)| (*width).max(*height))
            .max();
        let mut most = largest.unwrap_or(0);
        let pixels = |most: u32| -> u64 {
            let sizes = sizes.iter().map(|size| fit(*size, most));
            sizes
                .map(|(width, height)| u64::from(width) * u64::from(height))
                .sum()
        };
        while pixels(most) > MAX_PIXELS {
            most /= 2;
        }
        if Some(most) < largest {
            self.notes.push(format!(
                "the textures of the original are too large together; they were read at {most} \
                 pixels at most"
            ));
        }
        // Several huge ones at once would take gigabytes while they are read.
        let huge = pixels(u32::MAX) > MAX_PIXELS;
        let pictures = each(requests.len(), if huge { 1 } else { threads() }, |index| {
            let ((images, kind, weighted), _) = requests[index];
            let role = Role {
                color: *kind == Kind::Color,
                normal: *kind == Kind::Normal,
                mixed_normal: false,
                alpha: *weighted,
            };
            let mut failure = None;
            for image in images {
                let bytes = asset.image_bytes(Index::<Image>::new(*image as u32));
                match bytes.map_err(Into::into).and_then(|bytes| decode(&bytes)) {
                    Ok(picture) => {
                        let full = picture.to_rgba8();
                        return Ok(Picture {
                            levels: levels(full, most, role),
                            kind: *kind,
                            weighted: *weighted,
                        });
                    }
                    Err(error) => failure = Some(error),
                }
            }
            Err(failure.unwrap_or_else(|| fail!("the texture has no image")))
        });
        let mut list = Vec::with_capacity(pictures.len());
        for (picture, (request, _)) in pictures.into_iter().zip(&requests) {
            list.push(picture.unwrap_or_else(|error| {
                self.notes.push(format!(
                    "a texture could not be read and was left out: {error}"
                ));
                Picture {
                    levels: Vec::new(),
                    kind: request.1,
                    weighted: false,
                }
            }));
        }
        list
    }
}

/// A size with its longest side at most `most`.
fn fit((width, height): (u32, u32), most: u32) -> (u32, u32) {
    let largest = width.max(height);
    let side = |v: u32| match largest > most {
        true => (u64::from(v) * u64::from(most) / u64::from(largest)).max(1) as u32,
        false => v,
    };
    (side(width), side(height))
}

/// A picture, at most `most` on a side, and its halves down to one pixel.
fn levels(mut level: RgbaImage, most: u32, role: Role) -> Vec<RgbaImage> {
    let (width, height) = fit(level.dimensions(), most.max(1));
    if (width, height) != level.dimensions() {
        level = shrink(&level, width, height, role);
    }
    let mut levels = Vec::new();
    while level.width().max(level.height()) > 1 {
        let (width, height) = (level.width() / 2, level.height() / 2);
        let next = shrink(&level, width.max(1), height.max(1), role);
        levels.push(std::mem::replace(&mut level, next));
    }
    levels.push(level);
    levels
}

pub(super) fn finite(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// The two rows of `KHR_texture_transform`, and the set it names.
fn rows(transform: &Object<String, Value>) -> ([[f32; 3]; 2], Option<u32>) {
    let pair = |name: &str, other: f64| {
        let list = transform.get(name).and_then(Value::as_array);
        [0, 1].map(|i| {
            let value = list.and_then(|list| list.get(i)?.as_f64());
            value.unwrap_or(other) as f32
        })
    };
    let (offset, scale) = (pair("offset", 0.0), pair("scale", 1.0));
    let turn = transform.get("rotation").and_then(Value::as_f64);
    let (sin, cos) = (turn.unwrap_or(0.0) as f32).sin_cos();
    let set = transform.get("texCoord").and_then(Value::as_u64);
    let rows = [
        [cos * scale[0], sin * scale[1], offset[0]],
        [-sin * scale[0], cos * scale[1], offset[1]],
    ];
    (rows, set.and_then(|set| u32::try_from(set).ok()))
}

impl Picture {
    /// The colour between the four nearest pixels, or of the nearest when
    /// they are `sharp`.
    fn at(&self, level: usize, place: Vec2, wrap: [Wrap; 2], sharp: bool) -> [f32; 4] {
        let image = &self.levels[level];
        let size = [image.width(), image.height()];
        let middle = if sharp { 0.0 } else { 0.5 };
        let place = [
            place.x * size[0] as f32 - middle,
            place.y * size[1] as f32 - middle,
        ];
        let place = place.map(|v| if v.is_finite() { v } else { 0.0 });
        let low = place.map(f32::floor);
        let share = match sharp {
            true => [0.0; 2],
            false => [place[0] - low[0], place[1] - low[1]],
        };
        let pixel = |axis: usize, step: i64| {
            let size = i64::from(size[axis]);
            let at = (low[axis] as i64).saturating_add(step);
            let at = match wrap[axis] {
                Wrap::Repeat => at.rem_euclid(size),
                Wrap::Clamp => at.clamp(0, size - 1),
                Wrap::Mirror => {
                    let at = at.rem_euclid(size * 2);
                    at.min(size * 2 - 1 - at)
                }
            };
            at as u32
        };
        let (mut sum, mut total) = ([0.0; 4], 0.0);
        for (row, down) in [(pixel(1, 0), 1.0 - share[1]), (pixel(1, 1), share[1])] {
            for (column, right) in [(pixel(0, 0), 1.0 - share[0]), (pixel(0, 1), share[0])] {
                let color = image.get_pixel(column, row).0;
                let weight = down * right;
                let alpha = f32::from(color[3]) / 255.0;
                let light = if self.weighted {
                    weight * alpha
                } else {
                    weight
                };
                for channel in 0..3 {
                    let value = match self.kind {
                        Kind::Color => LINEAR.with(|table| table[usize::from(color[channel])]),
                        _ => f32::from(color[channel]) / 255.0,
                    };
                    sum[channel] += value * light;
                }
                sum[3] += alpha * weight;
                total += light;
            }
        }
        if self.weighted {
            let scale = if total > 0.0 { 1.0 / total } else { 0.0 };
            [sum[0] * scale, sum[1] * scale, sum[2] * scale, sum[3]]
        } else {
            sum
        }
    }
}

thread_local! {
    /// sRGB values as light.
    static LINEAR: [f32; 256] = std::array::from_fn(|value| to_linear(value as u8));
}
