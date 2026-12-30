//! What `bake` promises.

mod common;

use std::path::Path;

use common::{add_mesh, ball, creature, folder, gap, plate, show, sphere, Grid};
use glam::{Vec2, Vec3, Vec4};
use gltf_kit::{
    Asset, Component, Element, Format, Image, Index, Material, Node, PbrMetallicRoughness,
    Primitive, Sampler, Texture, TextureInfo,
};
use image::RgbaImage;
use meshcook::bake::Bake;
use meshcook::commands::Access;
use meshcook::scene::world_triangles;
use meshcook::stats::Stats;
use meshcook::texture::decode;
use serde_json::{json, Value};

fn bake(folder: &Path, options: Value) -> Value {
    let mut all = json!({ "input": "in.glb", "output": "out.glb" });
    for (name, value) in options.as_object().unwrap() {
        all[name] = value.clone();
    }
    let options: Bake = serde_json::from_value(all).unwrap();
    let report = options.run(&Access::below(folder).unwrap()).unwrap();
    serde_json::to_value(report).unwrap()
}

fn open(folder: &Path) -> Asset {
    let asset = open_any(folder);
    assert_eq!(asset.document.materials.len(), 1);
    asset
}

fn open_any(folder: &Path) -> Asset {
    let asset = Asset::open(folder.join("out.glb")).unwrap();
    let report = asset.validate();
    assert!(report.is_valid(), "{:?}", report.issues);
    asset
}

fn save(folder: &Path, name: &str, grid: &Grid) {
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, grid, 1);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.save(folder.join(name)).unwrap();
}

/// A picture of the result, as the renderer sees it.
struct Picture(RgbaImage);

impl Picture {
    fn new(asset: &Asset, info: Option<&TextureInfo>) -> Self {
        let texture = &asset.document[info.expect("a texture").index];
        let bytes = asset.image_bytes(texture.source.unwrap()).unwrap();
        Self(decode(&bytes).unwrap().to_rgba8())
    }

    /// Between the four nearest pixels, from 0 to 1.
    fn at(&self, uv: Vec2) -> Vec4 {
        let size = Vec2::new(self.0.width() as f32, self.0.height() as f32);
        let place = (uv * size - 0.5).max(Vec2::ZERO);
        let (low, share) = (place.floor(), place.fract());
        let pixel = |x: f32, y: f32| {
            let x = ((low.x + x) as u32).min(self.0.width() - 1);
            let y = ((low.y + y) as u32).min(self.0.height() - 1);
            Vec4::from_array(self.0.get_pixel(x, y).0.map(f32::from)) / 255.0
        };
        let top = pixel(0.0, 0.0).lerp(pixel(1.0, 0.0), share.x);
        let bottom = pixel(0.0, 1.0).lerp(pixel(1.0, 1.0), share.x);
        top.lerp(bottom, share.y)
    }
}

/// The vertices of a primitive.
struct Skin {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    tangents: Vec<[f32; 4]>,
    coordinates: Vec<[f32; 2]>,
    indices: Vec<u32>,
}

impl Skin {
    fn new(asset: &Asset, primitive: &Primitive) -> Self {
        fn read<const N: usize>(asset: &Asset, primitive: &Primitive, name: &str) -> Vec<[f32; N]> {
            let accessor = primitive.attributes.get(name);
            accessor.map_or(Vec::new(), |a| asset.read_vectors::<N>(*a).unwrap())
        }
        Self {
            positions: read(asset, primitive, "POSITION"),
            normals: read(asset, primitive, "NORMAL"),
            tangents: read(asset, primitive, "TANGENT"),
            coordinates: read(asset, primitive, "TEXCOORD_0"),
            indices: asset.read_triangles(primitive).unwrap().unwrap(),
        }
    }

    /// Calls `check` with points on every triangle: their corners and shares.
    fn points(&self, mut check: impl FnMut([usize; 3], Vec3)) {
        for corners in self.indices.as_chunks::<3>().0 {
            for shares in [[0.34, 0.33, 0.33], [0.8, 0.1, 0.1], [0.1, 0.45, 0.45]] {
                check(corners.map(|v| v as usize), Vec3::from_array(shares));
            }
        }
    }
}

fn mix<const N: usize>(values: &[[f32; N]], corners: [usize; 3], shares: Vec3) -> [f32; N] {
    let shares = shares.to_array();
    std::array::from_fn(|i| (0..3).map(|c| values[corners[c]][i] * shares[c]).sum())
}

/// How far the bumpy sphere stands out in a direction, and its normal there.
fn bumps(way: Vec3) -> (f32, Vec3) {
    const HEIGHT: f32 = 0.02;
    const COUNT: f32 = 12.0;
    let (sin, cos) = ((way * COUNT).map(f32::sin), (way * COUNT).map(f32::cos));
    let radius = 1.0 + HEIGHT * sin.x * sin.y * sin.z;
    let slope = Vec3::new(
        cos.x * sin.y * sin.z,
        sin.x * cos.y * sin.z,
        sin.x * sin.y * cos.z,
    ) * (HEIGHT * COUNT);
    let slope = slope - way * way.dot(slope);
    (radius, (way * radius - slope).normalize())
}

#[test]
fn bumps_come_back_in_the_shading() {
    let folder = folder("bumps");
    let mut fine = sphere(320, 160);
    for (position, normal) in fine.positions.iter_mut().zip(&mut fine.normals) {
        let way = Vec3::from_array(*position).normalize();
        let (radius, bent) = bumps(way);
        (*position, *normal) = ((way * radius).to_array(), bent.to_array());
    }
    save(&folder, "in.glb", &fine);
    save(&folder, "light.glb", &sphere(32, 16));
    let report = bake(&folder, json!({ "onto": "light.glb", "size": 1024 }));
    assert_eq!(report["found"], 1.0, "{report}");

    let asset = open(&folder);
    let material = &asset.document.materials[0];
    let picture = Picture::new(&asset, material.normal_texture.as_ref());
    let skin = Skin::new(&asset, &asset.document.meshes[0].primitives[0]);
    let (mut worst, mut sum, mut without, mut count) = (0.0f32, 0.0, 0.0, 0.0);
    skin.points(|corners, shares| {
        // As a renderer does it.
        let normal = Vec3::from_array(mix(&skin.normals, corners, shares)).normalize();
        let tangent = Vec4::from_array(mix(&skin.tangents, corners, shares));
        let side = skin.tangents[corners[0]][3];
        let tangent = tangent.truncate().normalize();
        let across = normal.cross(tangent) * side;
        let uv = Vec2::from_array(mix(&skin.coordinates, corners, shares));
        let detail = picture.at(uv).truncate() * 2.0 - 1.0;
        let shaded = tangent * detail.x + across * detail.y + normal * detail.z;

        // The point of the bumpy sphere above this one.
        let start = Vec3::from_array(mix(&skin.positions, corners, shares));
        let mut point = start;
        for _ in 0..20 {
            point += normal * (bumps(point.normalize()).0 - point.length());
        }
        let wanted = bumps(point.normalize()).1;
        let off = shaded.angle_between(wanted).to_degrees();
        worst = worst.max(off);
        (sum, count) = (sum + off, count + 1.0);
        without += normal.angle_between(wanted).to_degrees();
    });
    let (mean, without) = (sum / count, without / count);
    assert!(without > 4.0, "the bumps are too weak to tell: {without}");
    assert!(mean < 1.0 && worst < 5.0, "mean {mean}, largest {worst}");
}

#[test]
fn two_materials_become_one_with_the_right_colors() {
    let folder = folder("two-materials");
    // The upper half has a plain colour, the lower one a texture.
    let mut asset = ball(96, 64);
    let mut png = std::io::Cursor::new(Vec::new());
    let green = image::RgbImage::from_pixel(8, 8, image::Rgb([40, 200, 90]));
    green.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let image = asset.document.push(Image::default());
    asset.set_image(image, "image/png", png.get_ref()).unwrap();
    let texture = asset.document.push(Texture {
        source: Some(image),
        ..Texture::default()
    });
    asset.document.materials[0].pbr_metallic_roughness = Some(PbrMetallicRoughness {
        base_color_factor: Some([0.8, 0.1, 0.02, 1.0]),
        metallic_factor: Some(0.0),
        roughness_factor: Some(0.25),
        ..PbrMetallicRoughness::default()
    });
    asset.document.materials[1].pbr_metallic_roughness = Some(PbrMetallicRoughness {
        base_color_texture: Some(TextureInfo {
            index: texture,
            ..TextureInfo::default()
        }),
        metallic_factor: Some(1.0),
        roughness_factor: Some(0.75),
        ..PbrMetallicRoughness::default()
    });
    asset.save(folder.join("in.glb")).unwrap();

    let report = bake(&folder, json!({ "triangles": 400, "size": 512 }));
    assert_eq!(report["after"]["draw_calls"], 1, "{report}");
    // A ball shows neither light of its own nor places that lack light.
    let wanted = json!(["color", "normal", "metallic-roughness"]);
    assert_eq!(report["maps"], wanted, "{report}");
    let asset = open(&folder);
    let stats = Stats::new(&asset).unwrap();
    assert!(stats.triangles <= 600 && stats.open_edges == 0, "{stats:?}");
    let surface = asset.document.materials[0]
        .pbr_metallic_roughness
        .clone()
        .unwrap();
    let color = Picture::new(&asset, surface.base_color_texture.as_ref());
    let rough = Picture::new(&asset, surface.metallic_roughness_texture.as_ref());
    let skin = Skin::new(&asset, &asset.document.meshes[0].primitives[0]);
    let mut checked = [0, 0];
    skin.points(|corners, shares| {
        let point = Vec3::from_array(mix(&skin.positions, corners, shares));
        let uv = Vec2::from_array(mix(&skin.coordinates, corners, shares));
        if point.y.abs() < 0.05 {
            return;
        }
        // The factors are light, the picture is sRGB.
        let (wanted, roughness, metalness) = if point.y > 0.0 {
            (Vec3::new(231.0, 89.0, 39.0), 0.25, 0.0)
        } else {
            (Vec3::new(40.0, 200.0, 90.0), 0.75, 1.0)
        };
        let found = color.at(uv).truncate() * 255.0;
        assert!(found.abs_diff_eq(wanted, 1.5), "{found} at {point}");
        let found = rough.at(uv);
        assert!((found.y - roughness).abs() < 0.01, "{found} at {point}");
        assert!((found.z - metalness).abs() < 0.01, "{found} at {point}");
        checked[usize::from(point.y > 0.0)] += 1;
    });
    assert!(checked.iter().all(|count| *count > 200), "{checked:?}");
}

#[test]
fn a_light_model_with_a_skeleton_keeps_it() {
    let folder = folder("skinned");
    ball(96, 64).save(folder.join("in.glb")).unwrap();
    let light = creature();
    light.save(folder.join("light.glb")).unwrap();
    bake(&folder, json!({ "onto": "light.glb", "size": 256 }));
    let asset = open(&folder);
    let (a, b) = (&light.document, &asset.document);
    assert_eq!(a.skins[0].joints.len(), b.skins[0].joints.len());
    assert_eq!(
        a.animations[0].channels.len(),
        b.animations[0].channels.len()
    );
    let body = b.nodes.iter().find(|node| node.mesh.is_some()).unwrap();
    assert!(body.skin.is_some() && body.weights == [0.25]);

    // Every vertex has the weights and the movement it had.
    let content = |asset: &Asset| {
        let primitive = &asset.document.meshes[0].primitives[0];
        let read = |index: Index<_>| asset.read_vectors::<3>(index).unwrap();
        let weights = primitive.attributes["WEIGHTS_0"];
        let weights = asset.read_vectors::<4>(weights).unwrap();
        let moves = read(primitive.targets[0]["POSITION"]);
        let mut list: Vec<_> = read(primitive.attributes["POSITION"])
            .iter()
            .zip(weights.iter().zip(&moves))
            .map(|(p, (w, m))| {
                let list = p.iter().chain(w).chain(m);
                list.map(|v| (v + 0.0).to_bits()).collect::<Vec<_>>()
            })
            .collect();
        list.sort_unstable();
        list.dedup();
        list
    };
    assert_eq!(content(&light), content(&asset));
}

#[test]
fn a_ball_shades_the_floor_below_it() {
    let folder = folder("shade");
    let mut asset = Asset::new("test");
    let mut floor = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: vec![0, 1, 2, 0, 2, 3],
    };
    for (x, z) in [(-3.0, 3.0), (3.0, 3.0), (3.0, -3.0), (-3.0, -3.0)] {
        floor.positions.push([x, -1.05, z]);
        floor.normals.push([0.0, 1.0, 0.0]);
        floor.coordinates.push([0.0, 0.0]);
    }
    let floor = add_mesh(&mut asset, &floor, 1);
    let ball = add_mesh(&mut asset, &sphere(48, 32), 1);
    show(&mut asset, &[(floor, [0.0; 3]), (ball, [0.0; 3])]);
    for material in &mut asset.document.materials {
        *material = Material::default();
    }
    asset.save(folder.join("in.glb")).unwrap();
    let report = bake(&folder, json!({ "ratio": 1.0, "size": 256 }));
    // Nothing but the shade differs from place to place.
    assert_eq!(report["maps"], json!(["occlusion"]), "{report}");
    let asset = open(&folder);
    let material = &asset.document.materials[0];
    let picture = Picture::new(&asset, material.occlusion_texture.as_ref());
    let floor = asset
        .document
        .meshes
        .iter()
        .map(|mesh| Skin::new(&asset, &mesh.primitives[0]));
    let floor = floor.min_by_key(|skin| skin.indices.len()).unwrap();
    let light = |x: f32, z: f32| {
        let corner = |x: f32, z: f32| {
            let near = |p: &[f32; 3]| p[0] == x && p[2] == z;
            let vertex = floor.positions.iter().position(near).unwrap();
            Vec2::from_array(floor.coordinates[vertex])
        };
        let (a, b, d) = (corner(-3.0, 3.0), corner(3.0, 3.0), corner(-3.0, -3.0));
        picture
            .at(a + (b - a) * ((x + 3.0) / 6.0) + (d - a) * ((3.0 - z) / 6.0))
            .x
    };
    assert!(light(0.0, 0.0) < 0.5, "{}", light(0.0, 0.0));
    assert!(light(2.7, 2.7) > 0.95, "{}", light(2.7, 2.7));
}

/// Adds a box of 12 triangles.
fn add_box(grid: &mut Grid, low: Vec3, high: Vec3) {
    for side in 0..6 {
        let normal = Vec3::AXES[side / 2] * if side % 2 == 0 { 1.0 } else { -1.0 };
        let across = Vec3::AXES[(side / 2 + 1) % 3];
        let up = normal.cross(across);
        let first = grid.positions.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let corner = normal + across * u + up * v;
            let place = (low + high) / 2.0 + corner * (high - low) / 2.0;
            grid.positions.push(place.to_array());
            grid.normals.push(normal.to_array());
            grid.coordinates.push([u, v]);
        }
        let corners = [0, 1, 2, 0, 2, 3].map(|corner| first + corner);
        grid.indices.extend(corners);
    }
}

fn color(material: &Material) -> [f64; 4] {
    let surface = material.pbr_metallic_roughness.as_ref().unwrap();
    assert!(surface.base_color_texture.is_none(), "{material:?}");
    surface.base_color_factor.unwrap()
}

fn is_near(found: &[f64], wanted: &[f64]) -> bool {
    let mut pairs = found.iter().zip(wanted);
    found.len() == wanted.len() && pairs.all(|(a, b)| (a - b).abs() < 0.01)
}

#[test]
fn a_pane_blends_and_the_box_behind_it_stays_opaque() {
    let folder = folder("pane");
    let mut grid = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    add_box(&mut grid, Vec3::splat(-1.0), Vec3::ONE);
    add_box(
        &mut grid,
        Vec3::new(-0.9, 1.02, -0.9),
        Vec3::new(0.9, 1.03, 0.9),
    );
    // As a light model, both are one primitive.
    save(&folder, "light.glb", &grid);
    let (red, blue) = ([0.8, 0.05, 0.05, 1.0], [0.05, 0.05, 0.8, 0.3]);
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &grid, 2);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let materials = &mut asset.document.materials;
    for (material, color) in materials.iter_mut().zip([red, blue]) {
        material.pbr_metallic_roughness = Some(PbrMetallicRoughness {
            base_color_factor: Some(color),
            ..PbrMetallicRoughness::default()
        });
    }
    materials[1].alpha_mode = Some("BLEND".into());
    asset.save(folder.join("in.glb")).unwrap();

    for options in [json!({ "ratio": 1.0 }), json!({ "onto": "light.glb" })] {
        let mut options = options;
        options["size"] = json!(256);
        let report = bake(&folder, options);
        assert_eq!(report["after"]["draw_calls"], 2, "{report}");
        let asset = open_any(&folder);
        let primitives = &asset.document.meshes[0].primitives;
        let count = |p: &Primitive| asset.read_triangles(p).unwrap().unwrap().len() / 3;
        assert_eq!(primitives.iter().map(count).collect::<Vec<_>>(), [12, 12]);
        let material = |index: usize| &asset.document[primitives[index].material.unwrap()];
        assert_eq!(material(0).alpha_mode, None);
        assert_eq!(material(1).alpha_mode.as_deref(), Some("BLEND"));
        // The average over all pixels, those behind the pane too.
        assert!(is_near(&color(material(0)), &red), "{:?}", material(0));
        assert!(is_near(&color(material(1)), &blue), "{:?}", material(1));
    }
}

/// Bakes a ball whose halves have extensions of their own.
fn bake_halves(name: &str, halves: [Value; 2]) -> (Value, Asset) {
    let folder = folder(name);
    let mut asset = ball(48, 32);
    for (material, extensions) in asset.document.materials.iter_mut().zip(halves) {
        for (name, values) in extensions.as_object().unwrap() {
            material.extensions.insert(name.clone(), values.clone());
        }
    }
    let materials = asset.document.materials.clone();
    for name in materials.iter().flat_map(|m| m.extensions.keys()) {
        asset.document.use_extension(name, false);
    }
    asset.save(folder.join("in.glb")).unwrap();
    let report = bake(&folder, json!({ "triangles": 400, "size": 256 }));
    (report, open_any(&folder))
}

fn number(material: &Material, extension: &str, name: &str) -> f64 {
    material.extensions[extension][name].as_f64().unwrap()
}

#[test]
fn coated_and_plain_parts_stay_apart() {
    let coat = json!({ "clearcoatFactor": 0.8, "clearcoatRoughnessFactor": 0.2 });
    let halves = [json!({ "KHR_materials_clearcoat": coat }), json!({})];
    let (report, asset) = bake_halves("coat", halves);
    assert_eq!(report["after"]["draw_calls"], 2, "{report}");
    let [coated, plain] = &asset.document.materials[..] else {
        panic!("{:?}", asset.document.materials);
    };
    let name = "KHR_materials_clearcoat";
    assert_eq!(coated.extensions[name].as_object().unwrap().len(), 2);
    let found = ["clearcoatFactor", "clearcoatRoughnessFactor"].map(|n| number(coated, name, n));
    assert!(is_near(&found, &[0.8, 0.2]), "{found:?}");
    assert!(plain.extensions.is_empty(), "{plain:?}");
}

#[test]
fn a_clear_coat_that_varies_becomes_a_texture() {
    let coat = |strength: f64| {
        let coat = json!({ "clearcoatFactor": strength, "clearcoatRoughnessFactor": 0.2 });
        json!({ "KHR_materials_clearcoat": coat })
    };
    let (report, asset) = bake_halves("coats", [coat(0.2), coat(1.0)]);
    let maps = report["maps"].as_array().unwrap();
    assert!(maps.contains(&json!("clear-coat")), "{report}");
    let [material] = &asset.document.materials[..] else {
        panic!("{:?}", asset.document.materials);
    };
    let name = "KHR_materials_clearcoat";
    let coat = &material.extensions[name];
    assert_eq!(coat["clearcoatFactor"], 1.0);
    assert!(coat.get("clearcoatRoughnessTexture").is_none(), "{coat}");
    assert!(is_near(
        &[number(material, name, "clearcoatRoughnessFactor")],
        &[0.2]
    ));
    let info: TextureInfo = serde_json::from_value(coat["clearcoatTexture"].clone()).unwrap();
    let picture = Picture::new(&asset, Some(&info));
    let skin = Skin::new(&asset, &asset.document.meshes[0].primitives[0]);
    skin.points(|corners, shares| {
        let height = mix(&skin.positions, corners, shares)[1];
        let uv = Vec2::from_array(mix(&skin.coordinates, corners, shares));
        let wanted = if height > 0.0 { 0.2 } else { 1.0 };
        let found = picture.at(uv).x;
        assert!(
            height.abs() < 0.1 || (found - wanted).abs() < 0.02,
            "{found} at {height}"
        );
    });
}

#[test]
fn glass_and_cloth_keep_their_extensions() {
    let glass = json!({
        "KHR_materials_transmission": { "transmissionFactor": 0.9 },
        "KHR_materials_volume": {
            "thicknessFactor": 0.5,
            "attenuationDistance": 0.25,
            "attenuationColor": [0.5, 0.75, 1.0],
        },
        "KHR_materials_ior": { "ior": 1.33 },
    });
    let cloth = json!({
        "KHR_materials_sheen": { "sheenColorFactor": [0.5, 0.0, 0.25], "sheenRoughnessFactor": 0.4 },
        "KHR_materials_specular": { "specularFactor": 0.5, "specularColorFactor": [2.0, 1.0, 1.0] },
    });
    let (report, asset) = bake_halves("glass", [glass.clone(), cloth.clone()]);
    let materials = &asset.document.materials;
    assert_eq!(materials.len(), 2, "{report}");
    for (material, wanted) in materials.iter().zip([glass, cloth]) {
        let wanted = wanted.as_object().unwrap();
        assert_eq!(material.extensions.len(), wanted.len(), "{material:?}");
        for (name, values) in wanted {
            for (entry, wanted) in values.as_object().unwrap() {
                let found = &material.extensions[name][entry];
                let list = |value: &Value| match value.as_array() {
                    Some(list) => list.iter().filter_map(Value::as_f64).collect(),
                    None => vec![value.as_f64().unwrap()],
                };
                assert!(
                    is_near(&list(found), &list(wanted)),
                    "{entry}: {found}, not {wanted}"
                );
            }
        }
    }
}

#[test]
fn many_kinds_of_surfaces_become_eight_at_most() {
    let folder = folder("many-kinds");
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &sphere(48, 32), 12);
    show(&mut asset, &[(mesh, [0.0; 3])]);
    let all = [
        ("KHR_materials_clearcoat", json!({ "clearcoatFactor": 1.0 })),
        (
            "KHR_materials_sheen",
            json!({ "sheenColorFactor": [1.0, 1.0, 1.0] }),
        ),
        ("KHR_materials_specular", json!({ "specularFactor": 0.5 })),
        (
            "KHR_materials_transmission",
            json!({ "transmissionFactor": 1.0 }),
        ),
    ];
    for (name, _) in &all {
        asset.document.use_extension(name, false);
    }
    for (index, material) in asset.document.materials.iter_mut().enumerate() {
        for (bit, (name, values)) in all.iter().enumerate() {
            if index >> bit & 1 == 1 {
                material.extensions.insert((*name).into(), values.clone());
            }
        }
    }
    asset.save(folder.join("in.glb")).unwrap();
    let report = bake(&folder, json!({ "ratio": 1.0, "size": 256 }));
    let materials = &open_any(&folder).document.materials;
    assert_eq!(materials.len(), 8, "{report}");
    let notes = report["notes"].to_string();
    assert!(notes.contains("12 kinds of surfaces"), "{notes}");
}

#[test]
fn a_thin_plate_keeps_two_sides() {
    let folder = folder("bake-plate");
    save(&folder, "in.glb", &plate(60, 0.004));
    let report = bake(&folder, json!({ "triangles": 400, "size": 256 }));
    let triangles = world_triangles(&open(&folder)).unwrap();
    assert!((350..=410).contains(&triangles.len()), "{report}");
    assert!(gap(&triangles) > 0.0008, "{}", gap(&triangles));
}

/// Squares from -0.5 to 0.5 around these points, all facing +z.
fn squares(places: &[Vec3]) -> Grid {
    let mut grid = Grid {
        positions: Vec::new(),
        normals: Vec::new(),
        coordinates: Vec::new(),
        indices: Vec::new(),
    };
    for place in places {
        let first = grid.positions.len() as u32;
        for (u, v) in [(0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)] {
            let corner = Vec3::new(u - 0.5, 0.5 - v, 0.0);
            grid.positions.push((*place + corner).to_array());
            grid.normals.push([0.0, 0.0, 1.0]);
            grid.coordinates.push([u, v]);
        }
        grid.indices.extend([0, 1, 2, 0, 2, 3].map(|c| first + c));
    }
    grid
}

/// Shows squares with a material each.
fn show_squares(places: &[Vec3], materials: Value) -> Asset {
    let mut asset = Asset::new("test");
    let mesh = add_mesh(&mut asset, &squares(places), places.len());
    show(&mut asset, &[(mesh, [0.0; 3])]);
    asset.document.materials = serde_json::from_value(materials).unwrap();
    asset
}

/// Adds a picture; the materials know it by its number.
fn add_picture(asset: &mut Asset, mime: &str, bytes: &[u8]) {
    let image = asset.document.push(Image::default());
    asset.set_image(image, mime, bytes).unwrap();
    asset.document.push(Texture {
        source: Some(image),
        ..Texture::default()
    });
}

fn png(picture: RgbaImage) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
    png.into_inner()
}

/// Points of the result with their base colours, as its texture has them.
fn colors(asset: &Asset) -> Vec<(Vec3, Vec4)> {
    let mut found = Vec::new();
    for primitive in asset.document.meshes.iter().flat_map(|m| &m.primitives) {
        let material = &asset.document[primitive.material.unwrap()];
        let surface = material.pbr_metallic_roughness.as_ref().unwrap();
        let picture = Picture::new(asset, surface.base_color_texture.as_ref());
        let skin = Skin::new(asset, primitive);
        skin.points(|corners, shares| {
            let point = Vec3::from_array(mix(&skin.positions, corners, shares));
            let uv = Vec2::from_array(mix(&skin.coordinates, corners, shares));
            found.push((point, picture.at(uv)));
        });
    }
    found
}

fn plain(color: [f32; 4]) -> Value {
    json!({ "pbrMetallicRoughness": { "baseColorFactor": color } })
}

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

#[test]
fn layers_of_a_mirrored_model_keep_their_colors() {
    let folder = folder("bake-mirrored");
    let places = [Vec3::ZERO, Vec3::Z * 0.01];
    let mut asset = show_squares(&places, json!([plain(BLUE), plain(RED)]));
    asset.document.nodes[0].scale = Some([-1.0, 1.0, 1.0]);
    asset.save(folder.join("in.glb")).unwrap();
    bake(&folder, json!({ "ratio": 1.0, "size": 128, "reach": 0.05 }));
    for (point, color) in colors(&open(&folder)) {
        let wanted = Vec4::from_array(if point.z > 0.005 { RED } else { BLUE });
        assert!(color.abs_diff_eq(wanted, 0.02), "{color} at {point}");
    }
}

#[test]
fn morph_targets_that_only_bend_normals_stay() {
    let folder = folder("bake-normal-target");
    save(&folder, "in.glb", &squares(&[Vec3::ZERO]));
    let mut light = show_squares(&[Vec3::ZERO], json!([{}]));
    let own = [[0.6f32, 0.0, 0.8]; 4];
    let bent = light.add_vectors(&[[0.0f32, 0.5, 0.0]; 4], None, false);
    let bent = bent.unwrap();
    let own = light.add_vectors(&own, None, false).unwrap();
    let primitive = &mut light.document.meshes[0].primitives[0];
    primitive.attributes.insert("NORMAL".into(), own);
    // The second one bends only what baking replaces.
    primitive.targets = ["NORMAL", "TANGENT"]
        .map(|name| [(name.to_owned(), bent)].into_iter().collect())
        .into();
    light.document.meshes[0].weights = vec![0.0, 0.0];
    light.save(folder.join("light.glb")).unwrap();
    bake(&folder, json!({ "onto": "light.glb", "size": 64 }));

    let asset = open(&folder);
    let primitive = &asset.document.meshes[0].primitives[0];
    let read = |index| asset.read_vectors::<3>(index).unwrap();
    for normal in read(primitive.attributes["NORMAL"]) {
        assert!(Vec3::from_array(normal).abs_diff_eq(Vec3::new(0.6, 0.0, 0.8), 1e-3));
    }
    assert_eq!(primitive.targets.len(), 2);
    for normal in read(primitive.targets[0]["NORMAL"]) {
        assert_eq!(normal, [0.0, 0.5, 0.0]);
    }
    for change in read(primitive.targets[1]["POSITION"]) {
        assert_eq!(change, [0.0; 3]);
    }
}

/// A red square, and a blue one that a joint moves by 2 and a morph target
/// by 1.
fn posed_squares(blue_joint: u8) -> Asset {
    let mut asset = show_squares(&[Vec3::ZERO; 2], json!([plain(RED), plain(BLUE)]));
    let joints: Vec<u8> = (0..8)
        .flat_map(|vertex| {
            let is_blue = vertex >= 4;
            [if is_blue { blue_joint } else { 1 - blue_joint }, 0, 0, 0]
        })
        .collect();
    let format = Format {
        component: Component::U8,
        element: Element::Vec4,
        normalized: false,
    };
    let joints = asset.add_accessor(format, &joints, None, false).unwrap();
    let weights = [[1.0f32, 0.0, 0.0, 0.0]; 8];
    let weights = asset.add_vectors(&weights, None, false).unwrap();
    let up = [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0].map(|y: f32| [0.0, y, 0.0]);
    let up = asset.add_vectors(&up, None, true).unwrap();
    let doc = &mut asset.document;
    for primitive in &mut doc.meshes[0].primitives {
        primitive.attributes.insert("JOINTS_0".into(), joints);
        primitive.attributes.insert("WEIGHTS_0".into(), weights);
        primitive.targets = vec![[("POSITION".to_owned(), up)].into_iter().collect()];
    }
    doc.meshes[0].weights = vec![1.0];
    let moved = doc.push(Node {
        translation: Some([2.0, 0.0, 0.0]),
        ..Node::default()
    });
    let still = doc.push(Node {
        children: vec![moved],
        ..Node::default()
    });
    let mut joints = vec![still, moved];
    if blue_joint == 0 {
        joints.reverse();
    }
    let skin = doc.push(gltf_kit::Skin {
        joints,
        ..gltf_kit::Skin::default()
    });
    doc.nodes[0].skin = Some(skin);
    doc.scenes[0].nodes.push(still);
    asset
}

#[test]
fn a_model_with_a_skeleton_is_baked_as_it_stands() {
    let folder = folder("bake-posed");
    let places = [Vec3::ZERO, Vec3::new(2.0, 1.0, 0.0)];
    let still = show_squares(&places, json!([plain(RED), plain(BLUE)]));
    still.save(folder.join("still.glb")).unwrap();
    for blue_joint in [0, 1] {
        let posed = posed_squares(blue_joint);
        posed.save(folder.join("in.glb")).unwrap();
        let report = bake(&folder, json!({ "onto": "still.glb", "size": 128 }));
        assert!(report["deviation"].as_f64().unwrap() < 1e-4, "{report}");
        for (point, color) in colors(&open(&folder)) {
            let wanted = Vec4::from_array(if point.x > 1.0 { BLUE } else { RED });
            assert!(color.abs_diff_eq(wanted, 0.02), "{color} at {point}");
        }
        // The other way round, the light model has the skeleton.
        posed.save(folder.join("posed.glb")).unwrap();
        still.save(folder.join("in.glb")).unwrap();
        let report = bake(&folder, json!({ "onto": "posed.glb", "size": 128 }));
        assert!(report["deviation"].as_f64().unwrap() < 1e-4, "{report}");
        assert!(report["found"].as_f64().unwrap() > 0.99, "{report}");
    }
}

#[test]
fn a_picture_of_two_materials_is_read_for_each() {
    let folder = folder("bake-shared-picture");
    let textured = json!({ "baseColorTexture": { "index": 0 } });
    let materials = json!([
        { "pbrMetallicRoughness": textured },
        { "pbrMetallicRoughness": textured, "alphaMode": "BLEND" },
        plain(BLUE),
    ]);
    let places = [0.0, 2.0, 4.0].map(|x| Vec3::X * x);
    let mut asset = show_squares(&places, materials);
    let clear = image::Rgba([255, 0, 0, 0]);
    let clear = png(RgbaImage::from_pixel(256, 256, clear));
    add_picture(&mut asset, "image/png", &clear);
    asset.save(folder.join("in.glb")).unwrap();
    bake(&folder, json!({ "ratio": 1.0, "size": 64 }));
    // The blended square is alone in its material, which has no texture.
    let mut asset = open_any(&folder);
    let blended = |m: &Material| m.alpha_mode.is_some();
    let materials = asset.document.materials.clone();
    for mesh in &mut asset.document.meshes {
        let keep = |p: &Primitive| !blended(&materials[p.material.unwrap().get()]);
        mesh.primitives.retain(keep);
    }
    let found = colors(&asset);
    assert!(!found.is_empty());
    for (point, color) in found {
        let wanted = Vec4::from_array(if point.x > 3.0 { BLUE } else { RED });
        assert!(color.abs_diff_eq(wanted, 0.02), "{color} at {point}");
    }
}

#[test]
fn sharp_pixels_stay_sharp() {
    let folder = folder("bake-nearest");
    let textured = json!({ "baseColorTexture": { "index": 0 } });
    let materials = json!([{ "pbrMetallicRoughness": textured }]);
    let mut asset = show_squares(&[Vec3::ZERO], materials);
    let checker = RgbaImage::from_fn(2, 2, |x, y| {
        let light = if (x + y) % 2 == 0 { 255 } else { 0 };
        image::Rgba([light, light, light, 255])
    });
    add_picture(&mut asset, "image/png", &png(checker));
    let sampler = json!({ "magFilter": 9728, "minFilter": 9728 });
    let sampler = serde_json::from_value::<Sampler>(sampler).unwrap();
    let sampler = asset.document.push(sampler);
    asset.document.textures[0].sampler = Some(sampler);
    asset.save(folder.join("in.glb")).unwrap();
    bake(&folder, json!({ "ratio": 1.0, "size": 256 }));
    let mut checked = 0;
    for (point, color) in colors(&open(&folder)) {
        if point.x.abs().min(point.y.abs()) < 0.02 {
            continue;
        }
        let light = (point.x < 0.0) == (point.y > 0.0);
        let wanted = Vec3::splat(if light { 1.0 } else { 0.0 });
        let found = color.truncate();
        assert!(found.abs_diff_eq(wanted, 0.02), "{found} at {point}");
        checked += 1;
    }
    assert!(checked >= 4, "{checked}");
}

#[test]
fn pictures_that_cannot_be_read_change_nothing() {
    let folder = folder("bake-broken-pictures");
    let broken = json!({ "index": 0 });
    let extensions = json!({
        "KHR_materials_specular": { "specularColorTexture": broken },
        "KHR_materials_clearcoat": { "clearcoatNormalTexture": broken },
    });
    let mut material = json!({
        "pbrMetallicRoughness": {
            "baseColorTexture": broken,
            "metallicRoughnessTexture": broken,
            "metallicFactor": 0.5,
            "roughnessFactor": 0.5,
        },
        "normalTexture": broken,
        "occlusionTexture": broken,
        "emissiveTexture": broken,
        "emissiveFactor": [0.0, 0.0, 0.0],
    });
    material["extensions"] = extensions;
    let mut asset = show_squares(&[Vec3::ZERO], json!([material]));
    for name in ["KHR_materials_specular", "KHR_materials_clearcoat"] {
        asset.document.use_extension(name, false);
    }
    add_picture(&mut asset, "image/png", b"no picture");
    asset.save(folder.join("in.glb")).unwrap();
    let report = bake(&folder, json!({ "ratio": 1.0, "size": 64 }));
    assert_eq!(report["maps"], json!([]), "{report}");
    assert!(
        report["notes"].to_string().contains("could not be read"),
        "{report}"
    );
    let material = &open(&folder).document.materials[0];
    assert!(!material.extensions.contains_key("KHR_materials_specular"));
}

#[test]
fn an_avif_picture_keeps_its_colors() {
    let folder = folder("bake-avif");
    let textured = json!({ "baseColorTexture": { "index": 0 } });
    let materials = json!([{ "pbrMetallicRoughness": textured }]);
    let mut asset = show_squares(&[Vec3::ZERO], materials);
    let avif = include_bytes!("data/halves.avif");
    add_picture(&mut asset, "image/avif", avif);
    let texture = &mut asset.document.textures[0];
    let source = json!({ "source": texture.source.take() });
    texture.extensions.insert("EXT_texture_avif".into(), source);
    asset.document.use_extension("EXT_texture_avif", true);
    asset.save(folder.join("in.glb")).unwrap();
    bake(&folder, json!({ "ratio": 1.0, "size": 256 }));
    let mut checked = 0;
    for (point, color) in colors(&open(&folder)) {
        if point.x.abs() < 0.05 {
            continue;
        }
        let wanted = Vec4::from_array(if point.x < 0.0 { RED } else { BLUE });
        assert!(color.abs_diff_eq(wanted, 0.04), "{color} at {point}");
        checked += 1;
    }
    assert!(checked >= 4, "{checked}");
}

#[test]
fn a_node_without_its_mesh_is_an_error() {
    let folder = folder("bake-no-mesh");
    save(&folder, "whole.glb", &squares(&[Vec3::ZERO]));
    let mut asset = Asset::open(folder.join("whole.glb")).unwrap();
    asset.document.nodes[0].mesh = Some(Index::new(7));
    asset.save(folder.join("broken.glb")).unwrap();
    for (input, onto, which) in [
        ("broken.glb", "whole.glb", "original"),
        ("whole.glb", "broken.glb", "light model"),
    ] {
        let options = json!({ "input": input, "output": "out.glb", "onto": onto, "size": 64 });
        let options: Bake = serde_json::from_value(options).unwrap();
        let error = options.run(&Access::below(&folder).unwrap()).unwrap_err();
        let wanted = format!("node 0 of the {which} draws mesh 7, which does not exist");
        assert!(error.to_string().contains(&wanted), "{error}");
    }
}

#[test]
fn a_pile_of_triangles_does_not_stall() {
    let folder = folder("bake-pile");
    let mut pile = squares(&[Vec3::ZERO]);
    pile.positions.clear();
    pile.normals.clear();
    pile.coordinates.clear();
    pile.indices = (0..60_000).collect();
    for vertex in 0..60_000 {
        let corner = [[-1.0f32, -1.0], [1.0, -1.0], [0.0, 1.0]][vertex % 3];
        let off = (vertex / 3) as f32 * 1e-8;
        pile.positions.push([corner[0], corner[1], off]);
        pile.normals.push([0.0, 0.0, 1.0]);
        pile.coordinates.push(corner);
    }
    save(&folder, "in.glb", &pile);
    save(&folder, "light.glb", &squares(&[Vec3::ZERO]));
    let report = bake(&folder, json!({ "onto": "light.glb", "size": 64 }));
    let notes = report["notes"].to_string();
    assert!(notes.contains("on top of each other"), "{notes}");
}
