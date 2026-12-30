//! Reading USD and writing `.usdz`.
#![cfg(feature = "usd")]

mod common;

use std::path::Path;

use common::{ball, creature, folder, paint, picture};
use gltf_kit::{Animation, AnimationSampler, Asset, Channel, ChannelTarget, Index, Node};
use meshcook::commands::{Access, Convert};
use meshcook::import::load;
use meshcook::scene::{bounds, world_triangles};
use meshcook::stats::Stats;
use meshcook::usdz;

fn read(path: &Path) -> (Asset, Stats, Vec<String>) {
    let loaded = load(path, None).unwrap();
    let report = loaded.asset.validate();
    assert!(report.is_valid(), "{}: {:?}", path.display(), report.issues);
    let stats = Stats::new(&loaded.asset).unwrap();
    (loaded.asset, stats, loaded.notes)
}

/// Reads a layer with these lines after its header.
fn layer(name: &str, header: &str, prims: &str) -> (Asset, Stats, Vec<String>) {
    let path = folder(name).join("model.usda");
    std::fs::write(&path, format!("#usda 1.0\n(\n{header}\n)\n{prims}")).unwrap();
    read(&path)
}

/// The corners of the box around the scene.
fn around(asset: &Asset) -> [[f32; 3]; 2] {
    let triangles = world_triangles(asset).unwrap();
    let (low, high) = bounds(triangles.into_iter().flatten()).unwrap();
    [low.to_array(), high.to_array()]
}

fn assert_near(a: [[f32; 3]; 2], b: [[f32; 3]; 2]) {
    let same = a.iter().flatten().zip(b.iter().flatten());
    assert!(
        same.clone().all(|(a, b)| (a - b).abs() < 1e-3),
        "{a:?} {b:?}"
    );
}

/// Moves every animated node to where its last keyframe puts it.
fn to_the_end(asset: &mut Asset) {
    for animation in asset.document.animations.clone() {
        for channel in &animation.channels {
            let sampler = &animation.samplers[channel.sampler as usize];
            let values = asset.read_floats(sampler.output).unwrap();
            let keys = asset.read_floats(sampler.input).unwrap().len();
            let last = &values[values.len() - values.len() / keys..];
            let last: Vec<f64> = last.iter().map(|v| f64::from(*v)).collect();
            let node = &mut asset.document[channel.target.node.unwrap()];
            match channel.target.path.as_str() {
                "translation" => node.translation = last.try_into().ok(),
                "rotation" => node.rotation = last.try_into().ok(),
                "scale" => node.scale = last.try_into().ok(),
                _ => node.weights = last,
            }
        }
    }
}

const TRIANGLE: &str = "int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 0, 2)]
    uniform token subdivisionScheme = \"none\"";

#[test]
fn units_and_axes() {
    let header = "metersPerUnit = 0.01\nupAxis = \"Z\"";
    let prims = format!(
        "def Xform \"A\" {{
    double3 xformOp:translate = (0, 0, 100)
    uniform token[] xformOpOrder = [\"xformOp:translate\"]
    def Mesh \"M\" {{ {TRIANGLE} }}
    def Mesh \"Hidden\" {{ {TRIANGLE}
        token visibility = \"invisible\"
    }}
    def Mesh \"Guide\" {{ {TRIANGLE}
        uniform token purpose = \"guide\"
    }}
}}"
    );
    let (asset, stats, _) = layer("usd-units", header, &prims);
    assert_eq!(stats.triangles, 1);
    assert_near(around(&asset), [[0.0, 1.0, 0.0], [0.01, 1.02, 0.0]]);
}

#[test]
fn concave_polygons_with_coordinates_at_the_corners() {
    let prims = "def Mesh \"Arrow\" {
    int[] faceVertexCounts = [4]
    int[] faceVertexIndices = [0, 1, 2, 3]
    point3f[] points = [(0, 0, 0), (2, 1, 0), (0, 2, 0), (1, 1, 0)]
    uniform token subdivisionScheme = \"none\"
    texCoord2f[] primvars:st = [(0, 0), (1, 0.5), (0, 1), (0.5, 0.5)] (
        interpolation = \"faceVarying\"
    )
    int[] primvars:st:indices = [0, 1, 2, 3]
}";
    let (asset, stats, _) = layer("usd-concave", "metersPerUnit = 1", prims);
    assert_eq!(stats.triangles, 2);
    let area: f32 = world_triangles(&asset)
        .unwrap()
        .iter()
        .map(|[a, b, c]| (*b - *a).cross(*c - *a).z / 2.0)
        .sum();
    // Two triangles across the notch would cover twice as much.
    assert!((area - 1.0).abs() < 1e-5, "{area}");
    let attributes = &asset.document.meshes[0].primitives[0].attributes;
    let points = asset.read_vectors::<3>(attributes["POSITION"]).unwrap();
    let places = asset.read_vectors::<2>(attributes["TEXCOORD_0"]).unwrap();
    for ([x, y, _], [u, v]) in points.into_iter().zip(places) {
        // The coordinates are half the place, and v runs down in glTF.
        assert_eq!([u, v], [x / 2.0, 1.0 - y / 2.0]);
    }
}

#[test]
fn parts_with_materials_of_their_own() {
    let surface = |name: &str, inputs: &str| {
        format!(
            "def Material \"{name}\" {{
    token outputs:surface.connect = </Root/{name}/S.outputs:surface>
    def Shader \"S\" {{
        uniform token info:id = \"UsdPreviewSurface\"
        {inputs}
        token outputs:surface
    }}
}}"
        )
    };
    let part = |name: &str, faces: &str| {
        format!(
            "def GeomSubset \"{name}\" {{
        uniform token elementType = \"face\"
        uniform token familyName = \"materialBind\"
        int[] indices = {faces}
        rel material:binding = </Root/{name}>
    }}"
        )
    };
    let prims = format!(
        "def Xform \"Root\" {{
{}
{}
def Mesh \"Strip\" {{
    int[] faceVertexCounts = [4, 4, 4]
    int[] faceVertexIndices = [0, 1, 5, 4, 1, 2, 6, 5, 2, 3, 7, 6]
    point3f[] points = [(0,0,0), (1,0,0), (2,0,0), (3,0,0), (0,1,0), (1,1,0), (2,1,0), (3,1,0)]
    uniform bool doubleSided = 1
    {}
    {}
}}
}}",
        surface(
            "Gold",
            "color3f inputs:diffuseColor = (1, 0.5, 0)\nfloat inputs:metallic = 1"
        ),
        surface(
            "Glass",
            "float inputs:opacity = 0.25\nfloat inputs:roughness = 0.125"
        ),
        part("Gold", "[0, 2]"),
        part("Glass", "[1]"),
    );
    let (asset, stats, notes) = layer("usd-parts", "metersPerUnit = 1", &prims);
    assert_eq!((stats.triangles, stats.draw_calls), (6, 2));
    assert!(notes.iter().any(|note| note.contains("cage")), "{notes:?}");
    let doc = &asset.document;
    let primitives = &doc.meshes[0].primitives;
    let corners = |at: usize| {
        asset
            .read_triangles(&primitives[at])
            .unwrap()
            .unwrap()
            .len()
    };
    assert_eq!((corners(0), corners(1)), (12, 6));
    let material = |at: usize| &doc[primitives[at].material.unwrap()];
    assert_eq!(material(0).name.as_deref(), Some("Gold"));
    let gold = material(0).pbr_metallic_roughness.as_ref().unwrap();
    assert_eq!(gold.base_color_factor, Some([1.0, 0.5, 0.0, 1.0]));
    assert_eq!(gold.metallic_factor, Some(1.0));
    assert_eq!(material(0).double_sided, Some(true));
    assert_eq!(material(1).alpha_mode.as_deref(), Some("BLEND"));
    let glass = material(1).pbr_metallic_roughness.as_ref().unwrap();
    assert_eq!(glass.base_color_factor.unwrap()[3], 0.25);
    assert_eq!(glass.roughness_factor, Some(0.125));
}

#[test]
fn a_skinned_strip_that_moves() {
    let up = |y: i32| format!("((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,{y},0,1))");
    let prims = format!(
        "def SkelRoot \"Root\" {{
def Skeleton \"Bones\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    uniform token[] joints = [\"Hip\", \"Hip/Knee\"]
    uniform matrix4d[] bindTransforms = [{}, {}]
    uniform matrix4d[] restTransforms = [{}, {}]
    rel skel:animationSource = </Root/Motion>
}}
def SkelAnimation \"Motion\" {{
    uniform token[] joints = [\"Hip\", \"Hip/Knee\"]
    float3[] translations = [(0, 0, 0), (0, 1, 0)]
    quatf[] rotations.timeSamples = {{
        0: [(1, 0, 0, 0), (1, 0, 0, 0)],
        24: [(1, 0, 0, 0), (0.70710677, 0, 0, 0.70710677)],
    }}
    half3[] scales = [(1, 1, 1), (1, 1, 1)]
    uniform token[] blendShapes = [\"wide\"]
    float[] blendShapeWeights.timeSamples = {{ 0: [0], 24: [1] }}
}}
def Mesh \"Strip\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    int[] faceVertexCounts = [4, 4]
    int[] faceVertexIndices = [0, 1, 3, 2, 2, 3, 5, 4]
    point3f[] points = [(0,0,0), (1,0,0), (0,1,0), (1,1,0), (0,2,0), (1,2,0)]
    uniform token subdivisionScheme = \"none\"
    int[] primvars:skel:jointIndices = [0, 0, 0, 0, 1, 1] (interpolation = \"vertex\")
    float[] primvars:skel:jointWeights = [1, 1, 1, 1, 1, 1] (interpolation = \"vertex\")
    rel skel:skeleton = </Root/Bones>
    uniform token[] skel:blendShapes = [\"wide\"]
    rel skel:blendShapeTargets = </Root/Strip/wide>
    def BlendShape \"wide\" {{
        uniform vector3f[] offsets = [(1, 0, 0)]
        uniform int[] pointIndices = [1]
    }}
}}
}}",
        up(0),
        up(1),
        up(0),
        up(1)
    );
    let header = "metersPerUnit = 1\nstartTimeCode = 0\nendTimeCode = 24\ntimeCodesPerSecond = 24";
    let (mut asset, stats, _) = layer("usd-skin", header, &prims);
    assert_eq!((stats.triangles, &*stats.skins), (4, &[2][..]));
    assert_eq!(stats.morph_targets, 1);
    assert_near(around(&asset), [[0.0; 3], [1.0, 2.0, 0.0]]);
    let times = asset.document.animations[0].samplers[0].input;
    let times = asset.read_floats(times).unwrap();
    assert_eq!(times.last(), Some(&1.0));
    to_the_end(&mut asset);
    // The upper end now points to the left, and one corner moved right.
    assert_near(around(&asset), [[-1.0, 0.0, 0.0], [2.0, 2.0, 0.0]]);
}

#[test]
fn points_with_many_joints_can_keep_eight() {
    let folder = folder("usd-joints");
    let still = ["((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1))"; 6].join(", ");
    let slots = ["0, 1, 2, 3, 4, 5"; 3].join(", ");
    let weights = ["6, 5, 4, 3, 2, 1"; 3].join(", ");
    let text = format!(
        "#usda 1.0
def SkelRoot \"Root\" {{
def Skeleton \"Bones\" {{
    uniform token[] joints = [\"A\", \"B\", \"C\", \"D\", \"E\", \"F\"]
    uniform matrix4d[] bindTransforms = [{still}]
    uniform matrix4d[] restTransforms = [{still}]
}}
def Mesh \"Leaf\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0,0,0), (1,0,0), (0,1,0)]
    int[] primvars:skel:jointIndices = [{slots}] (
        elementSize = 6
        interpolation = \"vertex\"
    )
    float[] primvars:skel:jointWeights = [{weights}] (
        elementSize = 6
        interpolation = \"vertex\"
    )
    rel skel:skeleton = </Root/Bones>
}}
}}"
    );
    std::fs::write(folder.join("leaf.usda"), text).unwrap();
    for (more, sets) in [(false, 1), (true, 2)] {
        let output = folder.join("out.glb");
        let fields = serde_json::json!({
            "input": folder.join("leaf.usda"), "output": output, "more_joints": more,
        });
        let command: Convert = serde_json::from_value(fields).unwrap();
        let report = command.run(&Access::anywhere()).unwrap().to_string();
        assert_eq!(report.contains("--more-joints"), !more, "{report}");
        let asset = Asset::open(output).unwrap();
        assert!(asset.validate().is_valid());
        let part = &asset.document.meshes[0].primitives[0];
        let names = part.attributes.keys();
        let found = names.filter(|name| name.starts_with("WEIGHTS_"));
        assert_eq!(found.count(), sets);
        let first = asset
            .read_vectors::<4>(part.attributes["WEIGHTS_0"])
            .unwrap();
        let all = if more { 21.0 } else { 18.0 };
        assert!((first[0][0] - 6.0 / all).abs() < 1e-5, "{first:?}");
    }
}

#[test]
fn copies_share_a_mesh() {
    let prims = format!(
        "def PointInstancer \"Forest\" {{
    rel prototypes = </Forest/Tree>
    int[] protoIndices = [0, 0, 0]
    point3f[] positions = [(0, 0, 0), (5, 0, 0), (10, 0, 0)]
    def Mesh \"Tree\" {{ {TRIANGLE} }}
}}"
    );
    let (asset, stats, _) = layer("usd-copies", "metersPerUnit = 1", &prims);
    assert_eq!((stats.triangles, asset.document.meshes.len()), (3, 1));
    assert_near(around(&asset), [[0.0; 3], [11.0, 0.0, 2.0]]);
}

#[test]
fn shared_files_must_lie_in_the_folder() {
    let folder = folder("usd-outside");
    let inside = folder.join("inside");
    std::fs::create_dir(&inside).unwrap();
    let text = format!("#usda 1.0\n(\ndefaultPrim = \"M\"\n)\ndef Mesh \"M\" {{ {TRIANGLE} }}");
    std::fs::write(folder.join("secret.usda"), &text).unwrap();
    std::fs::write(inside.join("part.usda"), &text).unwrap();
    std::fs::write(
        inside.join("model.usda"),
        "#usda 1.0\ndef \"Good\" (references = @./part.usda@) {}\n\
         def \"Bad\" (references = @../secret.usda@) {}\n",
    )
    .unwrap();
    let (_, stats, notes) = read(&inside.join("model.usda"));
    assert_eq!(stats.triangles, 1);
    let refused = |note: &String| note.contains("secret.usda is missing");
    assert!(notes.iter().any(refused), "{notes:?}");
}

#[test]
fn small_files_that_grow_are_refused() {
    // Ten thousand triangles, ten thousand times.
    let copies = |of: &str| -> String {
        (0..100)
            .map(|n| format!("def \"c{n}\" (references = </{of}>) {{}}\n"))
            .collect()
    };
    let list = |item: &str, count: usize| vec![item; count].join(", ");
    let mut text = format!(
        "#usda 1.0\nclass Mesh \"L0\" {{ int[] faceVertexCounts = [{}]\n\
         int[] faceVertexIndices = [{}]\npoint3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)] }}\n",
        list("3", 10_000),
        list("0, 1, 2", 10_000)
    );
    for level in 1..2 {
        let below = copies(&format!("L{}", level - 1));
        text += &format!("class Xform \"L{level}\" {{\n{below}}}\n");
    }
    text += &format!("def Xform \"All\" {{\n{}}}\n", copies("L1"));
    let path = folder("usd-grow").join("model.usda");
    std::fs::write(&path, text).unwrap();
    let error = load(&path, None).unwrap_err();
    assert!(error.to_string().contains("too much data"), "{error}");
}

/// Writes a model as `.usdz` and reads it again.
fn there_and_back(name: &str, asset: &Asset) -> (Asset, Stats, Vec<String>) {
    let path = folder(name).join("model.usdz");
    let (bytes, _) = usdz::write(asset).unwrap();
    std::fs::write(&path, bytes).unwrap();
    read(&path)
}

#[test]
fn usdz_keeps_materials_and_textures() {
    let mut asset = ball(24, 16);
    let png = picture(64, 32);
    paint(&mut asset, &png);
    let materials = &mut asset.document.materials;
    let surface = materials[0].pbr_metallic_roughness.as_mut().unwrap();
    surface.base_color_factor = Some([1.0, 0.5, 0.25, 1.0]);
    surface.metallic_factor = Some(0.0);
    surface.roughness_factor = Some(0.75);
    let info = surface.base_color_texture.as_mut().unwrap();
    info.extensions.insert(
        "KHR_texture_transform".into(),
        serde_json::json!({ "offset": [0.25, 0.5], "rotation": 0.5, "scale": [2.0, 3.0] }),
    );
    let used = "KHR_texture_transform";
    asset.document.use_extension(used, false);
    let before = Stats::new(&asset).unwrap();
    let (back, after, notes) = there_and_back("usdz-paint", &asset);
    assert_eq!(notes, [""; 0]);
    assert_eq!(
        (after.triangles, after.draw_calls, after.materials),
        (before.triangles, 2, 2)
    );
    assert_near(around(&back), around(&asset));
    // The picture itself came out of the package.
    assert_eq!(&*back.image_bytes(Index::new(0)).unwrap(), &png[..]);
    let find = |name: &str| {
        let materials = &back.document.materials;
        let found = materials.iter().find(|m| m.name.as_deref() == Some(name));
        found.unwrap().pbr_metallic_roughness.clone().unwrap()
    };
    let surface = find("material 0");
    assert_eq!(surface.base_color_factor, Some([1.0, 0.5, 0.25, 1.0]));
    assert_eq!(surface.roughness_factor, Some(0.75));
    let moved = &surface.base_color_texture.unwrap().extensions[used];
    for (path, value) in [
        ("/offset/0", 0.25),
        ("/offset/1", 0.5),
        ("/rotation", 0.5),
        ("/scale/1", 3.0),
    ] {
        let found = moved.pointer(path).unwrap().as_f64().unwrap();
        assert!((found - value).abs() < 1e-5, "{path}: {found}");
    }
}

#[test]
fn usdz_keeps_skeletons_shapes_and_motion() {
    let mut asset = creature();
    let (mut back, stats, _) = there_and_back("usdz-creature", &asset);
    let before = Stats::new(&asset).unwrap();
    assert_eq!(stats.triangles, before.triangles);
    assert_eq!((stats.skins, stats.morph_targets), (before.skins, 1));
    assert_eq!(back.document.animations.len(), 1);
    assert_near(around(&back), around(&asset));
    to_the_end(&mut asset);
    to_the_end(&mut back);
    assert_near(around(&back), around(&asset));
}

#[test]
fn options_only_gltf_can_hold_are_refused() {
    let folder = folder("usdz-options");
    ball(16, 12).save(folder.join("ball.glb")).unwrap();
    let run = |option: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_meshcook"))
            .args(["optimize", "ball.glb", "ball.usdz"])
            .args(option)
            .current_dir(&folder)
            .output()
            .unwrap();
        String::from_utf8(output.stderr).unwrap()
    };
    for option in [
        &["--compress"][..],
        &["--lods", "0.5"],
        &["--textures", "ktx2"],
    ] {
        assert!(run(option).contains("only glTF"), "{option:?}");
        assert!(!folder.join("ball.usdz").exists());
    }
    assert_eq!(run(&["--ratio", "0.5", "--lods", "0.5", "--lod-files"]), "");
    let (_, stats, _) = read(&folder.join("ball.lod1.usdz"));
    assert!(stats.triangles <= 100, "{}", stats.triangles);
}

#[test]
fn joints_may_stand_before_the_one_above_them() {
    let mut asset = creature();
    let bind = |y: f32| {
        let mut all = glam::Mat4::IDENTITY.to_cols_array();
        all[13] = y;
        all
    };
    let binds = asset
        .add_vectors(&[bind(-0.5), bind(0.0)], None, false)
        .unwrap();
    let doc = &mut asset.document;
    doc.skins[0].joints.reverse();
    doc.skins[0].inverse_bind_matrices = Some(binds);
    doc.nodes[0].translation = Some([0.0, 0.5, 0.0]);
    let part = &mut doc.meshes[0].primitives[0];
    let (joints, count) = (part.attributes["JOINTS_0"], 4);
    let slots = asset.read_integers(joints).unwrap();
    let slots: Vec<u8> = slots
        .chunks(count)
        .flat_map(|own| [1 - own[0] as u8, 1 - own[1] as u8, 0, 0])
        .collect();
    let format = asset.format(joints).unwrap();
    let joints = asset.add_accessor(format, &slots, None, false).unwrap();
    let part = &mut asset.document.meshes[0].primitives[0];
    part.attributes.insert("JOINTS_0".into(), joints);

    let (bytes, _) = usdz::write(&asset).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("joints = [\"base\", \"base/tip\"]"));
    let (mut back, ..) = there_and_back("usdz-joint-order", &asset);
    assert_near(around(&back), around(&asset));
    to_the_end(&mut asset);
    to_the_end(&mut back);
    assert_near(around(&back), around(&asset));
}

#[test]
fn what_stands_beside_the_default_prim_is_read() {
    let prims = format!(
        "def Mesh \"Main\" {{ {TRIANGLE} }}
def Cube \"Beside\" {{ double size = 2 }}
class Mesh \"Pattern\" {{ {TRIANGLE} }}"
    );
    let header = "metersPerUnit = 1\ndefaultPrim = \"Main\"";
    let (_, stats, _) = layer("usd-siblings", header, &prims);
    assert_eq!(stats.triangles, 13);
}

#[test]
fn a_motion_may_hold_another_pose_than_the_resting_one() {
    let still = "((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1))";
    let prims = format!(
        "def Cube \"Box\" {{
    double size = 2
    double3 xformOp:translate = (0, 0, 0)
    double3 xformOp:translate.timeSamples = {{ 0: (5, 0, 0), 24: (5, 0, 0) }}
    double3 xformOp:scale = (1, 1, 1)
    double3 xformOp:scale.timeSamples = {{ 0: (3, 3, 3) }}
    uniform token[] xformOpOrder = [\"xformOp:translate\", \"xformOp:scale\"]
}}
def SkelRoot \"Root\" {{
def Skeleton \"Bones\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    uniform token[] joints = [\"Hip\"]
    uniform matrix4d[] bindTransforms = [{still}]
    uniform matrix4d[] restTransforms = [{still}]
    rel skel:animationSource = </Root/Motion>
}}
def SkelAnimation \"Motion\" {{
    uniform token[] joints = [\"Hip\"]
    float3[] translations = [(0, 0, 0)]
    float3[] translations.timeSamples = {{ 0: [(0, 9, 0)], 24: [(0, 9, 0)] }}
    quatf[] rotations = [(1, 0, 0, 0)]
    half3[] scales = [(1, 1, 1)]
    uniform token[] blendShapes = [\"wide\"]
    float[] blendShapeWeights = [0]
    float[] blendShapeWeights.timeSamples = {{ 0: [1], 24: [1] }}
}}
def Mesh \"Leaf\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{ {TRIANGLE}
    int[] primvars:skel:jointIndices = [0, 0, 0] (interpolation = \"vertex\")
    float[] primvars:skel:jointWeights = [1, 1, 1] (interpolation = \"vertex\")
    rel skel:skeleton = </Root/Bones>
    uniform token[] skel:blendShapes = [\"wide\"]
    rel skel:blendShapeTargets = </Root/Leaf/wide>
    def BlendShape \"wide\" {{ uniform vector3f[] offsets = [(0, 0, 0), (0, 0, 0), (0, 0, 9)] }}
}}
}}"
    );
    let header = "metersPerUnit = 1\nstartTimeCode = 0\nendTimeCode = 24";
    let (mut asset, ..) = layer("usd-constant", header, &prims);
    assert_near(around(&asset), [[-1.0; 3], [1.0, 1.0, 2.0]]);
    let animation = &asset.document.animations[0];
    // Place and size of the box, place of the joint, weight of the shape.
    assert_eq!(animation.channels.len(), 4);
    for sampler in &animation.samplers {
        assert_eq!(asset.read_floats(sampler.input).unwrap(), [0.0]);
    }
    to_the_end(&mut asset);
    assert_near(around(&asset), [[0.0, -3.0, -3.0], [8.0, 9.0, 11.0]]);
}

#[test]
fn a_slant_goes_into_the_points() {
    let slant = "((1,0,0,0), (1,1,0,0), (0,0,1,0), (0,0,0,1))";
    let prims = format!(
        "def Xform \"Up\" {{
    matrix4d xformOp:transform = {slant}
    uniform token[] xformOpOrder = [\"xformOp:transform\"]
    def Cube \"Low\" {{ double size = 2 }}
    def Cube \"Turned\" {{
        double size = 2
        double3 xformOp:translate = (0, 10, 0)
        float xformOp:rotateZ = 90
        uniform token[] xformOpOrder = [\"xformOp:translate\", \"xformOp:rotateZ\"]
    }}
    def Sphere \"Round\" {{ double radius = 1 }}
    def Cube \"Moving\" {{
        double size = 2
        double3 xformOp:translate.timeSamples = {{ 0: (0, 20, 0), 1: (0, 30, 0) }}
        uniform token[] xformOpOrder = [\"xformOp:translate\"]
    }}
}}
def Cube \"Straight\" {{ double size = 2 }}"
    );
    let (asset, _, notes) = layer("usd-slant", "metersPerUnit = 1", &prims);
    let doc = &asset.document;
    assert!(doc.nodes.iter().all(|node| node.matrix.is_none()));
    let left_out = |note: &String| note.contains("below a slant") && note.contains("Moving");
    assert!(notes.iter().any(left_out), "{notes:?}");
    // The upper sides of the first two moved to the right by their height.
    let triangles = world_triangles(&asset).unwrap();
    let points: Vec<glam::Vec3> = triangles.into_iter().flatten().collect();
    for corner in [
        [2.0, 1.0, 1.0],
        [0.0, 1.0, 1.0],
        [12.0, 11.0, 1.0],
        [10.0, 11.0, 1.0],
    ] {
        let near = points.iter().any(|p| p.distance(corner.into()) < 1e-4);
        assert!(near, "{corner:?} is missing");
    }
    // Normals still stand on the faces.
    let mut round = 0;
    for mesh in &doc.meshes {
        let part = &mesh.primitives[0];
        if !part.attributes.contains_key("NORMAL") {
            continue;
        }
        round += 1;
        let read = |name: &str| asset.read_vectors::<3>(part.attributes[name]).unwrap();
        let (points, normals) = (read("POSITION"), read("NORMAL"));
        for corners in asset.read_triangles(part).unwrap().unwrap().chunks(3) {
            let [a, b, c] = [0, 1, 2].map(|at| glam::Vec3::from(points[corners[at] as usize]));
            let flat = (b - a).cross(c - a).normalize();
            let normal = glam::Vec3::from(normals[corners[0] as usize]);
            assert!(flat.dot(normal) > 0.85, "{flat} {normal}");
        }
    }
    assert_eq!(round, 1);
}

/// Reads a square with two sets of coordinates and a material. Each texture
/// has a name, a picture, the name of its coordinates and more inputs.
fn square(
    name: &str,
    textures: &[(&str, &image::RgbaImage, &str, &str)],
    inputs: &str,
) -> (Asset, Stats, Vec<String>) {
    let folder = folder(name);
    let mut shaders = String::new();
    for (name, picture, set, more) in textures {
        picture.save(folder.join(format!("{name}.png"))).unwrap();
        shaders += &format!(
            "def Shader \"{name}Set\" {{
    uniform token info:id = \"UsdPrimvarReader_float2\"
    string inputs:varname = \"{set}\"
    float2 outputs:result
}}
def Shader \"{name}Move\" {{
    uniform token info:id = \"UsdTransform2d\"
    float2 inputs:in.connect = </Look/{name}Set.outputs:result>
    float2 inputs:scale = (2, 2)
    float2 outputs:result
}}
def Shader \"{name}\" {{
    uniform token info:id = \"UsdUVTexture\"
    asset inputs:file = @./{name}.png@
    float2 inputs:st.connect = </Look/{name}Set.outputs:result>
    {more}
    float3 outputs:rgb
    float outputs:r
    float outputs:a
}}\n"
        );
    }
    let text = format!(
        "#usda 1.0
def Material \"Look\" {{
    token outputs:surface.connect = </Look/S.outputs:surface>
    def Shader \"S\" {{
        uniform token info:id = \"UsdPreviewSurface\"
        {inputs}
        token outputs:surface
    }}
    {shaders}
}}
def Mesh \"Square\" (prepend apiSchemas = [\"MaterialBindingAPI\"]) {{
    uniform token subdivisionScheme = \"none\"
    int[] faceVertexCounts = [4]
    int[] faceVertexIndices = [0, 1, 2, 3]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    texCoord2f[] primvars:st = [(0, 0), (1, 0), (1, 1), (0, 1)] (interpolation = \"vertex\")
    texCoord2f[] primvars:st1 = [(0, 0), (0.5, 0), (0.5, 1), (0, 1)] (interpolation = \"vertex\")
    rel material:binding = </Look>
}}"
    );
    std::fs::write(folder.join("model.usda"), text).unwrap();
    read(&folder.join("model.usda"))
}

/// The picture a texture shows.
fn shown(asset: &Asset, info: &gltf_kit::TextureInfo) -> image::RgbaImage {
    let image = asset.document[info.index].source.unwrap();
    let bytes = asset.image_bytes(image).unwrap();
    image::load_from_memory(&bytes).unwrap().to_rgba8()
}

fn base(asset: &Asset) -> gltf_kit::TextureInfo {
    let surface = asset.document.materials[0].pbr_metallic_roughness.clone();
    surface.unwrap().base_color_texture.unwrap()
}

/// A picture of one colour.
fn even(size: u32, color: [u8; 4]) -> image::RgbaImage {
    image::RgbaImage::from_pixel(size, size, image::Rgba(color))
}

/// Holes in the pattern of a board of chess, a pixel to a field.
fn board(size: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(size, size, |x, y| {
        let light = if (x + y) % 2 == 0 { 255 } else { 0 };
        image::Rgba([light, light, light, 255])
    })
}

const COLOR: &str = "color3f inputs:diffuseColor.connect = </Look/Color.outputs:rgb>";
const HOLES: &str = "float inputs:opacity.connect = </Look/Holes.outputs:r>";

#[test]
fn the_opacity_of_a_picture_counts_only_when_asked_for() {
    let color = even(4, [255, 0, 0, 0]);
    let textures = [("Color", &color, "st", "")];
    let inputs = format!("{COLOR}\nfloat inputs:opacity = 0.5");
    let (asset, ..) = square("usd-half", &textures, &inputs);
    let look = &asset.document.materials[0];
    assert_eq!(look.alpha_mode.as_deref(), Some("BLEND"));
    let factor = look.pbr_metallic_roughness.as_ref().unwrap();
    assert_eq!(factor.base_color_factor.unwrap()[3], 0.5);
    assert_eq!(shown(&asset, &base(&asset)), even(4, [255, 0, 0, 255]));
}

#[test]
fn opacity_keeps_its_place_and_detail_beside_a_colour() {
    let (red, holes) = (even(1, [255, 0, 0, 255]), board(8));
    let inputs = format!("{COLOR}\n{HOLES}");
    let alpha = |asset: &Asset| shown(asset, &base(asset));
    // A single pixel takes the place of the other picture.
    let textures = [("Color", &red, "st", ""), ("Holes", &holes, "st1", "")];
    let (asset, _, notes) = square("usd-holes-one", &textures, &inputs);
    assert_eq!(notes, [""; 0]);
    let info = base(&asset);
    let set = format!("TEXCOORD_{}", info.tex_coord.unwrap_or(0));
    let set = asset.document.meshes[0].primitives[0].attributes[&set];
    let set = asset.read_vectors::<2>(set).unwrap();
    assert!(set.iter().all(|[u, _]| *u <= 0.5), "{set:?}");
    let found = alpha(&asset);
    assert_eq!(found.dimensions(), (8, 8));
    let same = |found: &image::RgbaImage| {
        let mut pixels = found.enumerate_pixels();
        pixels.all(|(x, y, pixel)| pixel[3] == holes.get_pixel(x % 8, y % 8)[0])
    };
    assert!(same(&found));

    // Twice across the square, over a colour that is there once.
    let red = even(4, [255, 0, 0, 255]);
    let moved = "float2 inputs:st.connect = </Look/HolesMove.outputs:result>";
    let textures = [("Color", &red, "st", ""), ("Holes", &holes, "st", moved)];
    let (asset, _, notes) = square("usd-holes-moved", &textures, &inputs);
    assert_eq!(notes, [""; 0]);
    let found = alpha(&asset);
    assert_eq!(found.dimensions(), (16, 16));
    assert!(same(&found) && found.pixels().all(|pixel| pixel[0] == 255));

    // Between coarse pixels lies a mix of them, not one of the two.
    let fine = even(64, [255, 0, 0, 255]);
    let textures = [("Color", &fine, "st", ""), ("Holes", &holes, "st", "")];
    let (asset, ..) = square("usd-holes-mix", &textures, &inputs);
    let found = alpha(&asset);
    assert_eq!(found.dimensions(), (64, 64));
    assert!(found.pixels().any(|pixel| (64..192).contains(&pixel[3])));

    // Two real pictures with coordinates of their own do not fit into one.
    let textures = [("Color", &red, "st", ""), ("Holes", &holes, "st1", "")];
    let (_, _, notes) = square("usd-holes-apart", &textures, &inputs);
    let told = |note: &String| note.contains("different texture coordinates");
    assert!(notes.iter().any(told), "{notes:?}");
}

#[test]
fn the_strength_of_normal_maps_is_exact() {
    for strength in [1.0, 0.5, 0.3, 0.0, -0.7, 2.0] {
        let mut asset = ball(16, 12);
        paint(&mut asset, &picture(16, 16));
        for material in &mut asset.document.materials {
            let info = material.pbr_metallic_roughness.take().unwrap();
            let mut info = info.base_color_texture.unwrap();
            info.scale = Some(strength);
            material.normal_texture = Some(info);
        }
        let name = format!("usdz-normal-{strength}");
        let (back, ..) = there_and_back(&name, &asset);
        let info = back.document.materials[0].normal_texture.clone().unwrap();
        assert_eq!(info.scale.unwrap_or(1.0), strength);
        let bytes = back.image_bytes(Index::new(0)).unwrap();
        assert_eq!(&*bytes, &picture(16, 16)[..]);
    }
}

#[test]
fn normal_maps_with_unusual_numbers() {
    let picture = even(4, [192, 160, 255, 255]);
    let read = |name: &str, more: &str| {
        let textures = [("Bumps", &picture, "st", more)];
        let input = "normal3f inputs:normal.connect = </Look/Bumps.outputs:rgb>";
        let (asset, ..) = square(name, &textures, input);
        let info = asset.document.materials[0].normal_texture.clone().unwrap();
        (
            info.scale.unwrap_or(1.0),
            shown(&asset, &info).get_pixel(0, 0).0,
        )
    };
    assert_eq!(read("usd-bumps-plain", ""), (1.0, [192, 160, 255, 255]));
    let left = "float4 inputs:scale = (-1, 1, 2, 1)\nfloat4 inputs:bias = (0.5, -0.5, -1, 0)";
    assert_eq!(read("usd-bumps-left", left), (0.5, [63, 160, 255, 255]));
    let down = "float4 inputs:scale = (2, -2, 2, 1)\nfloat4 inputs:bias = (-1, 1, -1, 0)";
    assert_eq!(read("usd-bumps-down", down), (1.0, [192, 95, 255, 255]));
    // Without a height across, the slope stays along the other side alone.
    let one = "float4 inputs:scale = (0, 2, 2, 1)\nfloat4 inputs:bias = (0, -1, -1, 0)";
    let (strength, [x, y, z, _]) = read("usd-bumps-one", one);
    assert_eq!((strength, x), (1.0, 128));
    let slope = (f64::from(y) - 127.5) / (f64::from(z) - 127.5);
    assert!((slope - 65.0 / 255.0).abs() < 0.02, "{slope}");
}

#[test]
fn black_around_a_picture_is_told() {
    let color = even(4, [255, 0, 0, 255]);
    let textures = [("Color", &color, "st", "token inputs:wrapS = \"black\"")];
    let (_, _, notes) = square("usd-black", &textures, COLOR);
    let told = |note: &String| note.contains("black outside");
    assert!(notes.iter().any(told), "{notes:?}");
}

#[test]
fn holes_do_not_bend_the_faces_around_them() {
    // A floor and a wall that share an edge; the wall is a hole.
    let prims = "def Mesh \"M\" {
    int[] faceVertexCounts = [4, 4]
    int[] faceVertexIndices = [0, 1, 2, 3, 3, 2, 5, 4]
    int[] holeIndices = [1]
    point3f[] points = [(0,0,0), (1,0,0), (1,1,0), (0,1,0), (0,1,1), (1,1,1)]
}";
    let (asset, stats, _) = layer("usd-holes", "metersPerUnit = 1", prims);
    assert_eq!(stats.triangles, 2);
    let normals = asset.document.meshes[0].primitives[0].attributes["NORMAL"];
    for normal in asset.read_vectors::<3>(normals).unwrap() {
        assert_eq!(normal, [0.0, 0.0, 1.0]);
    }
}

#[test]
fn sides_that_lean_have_normals_that_lean() {
    for kind in ["Cylinder_1", "Capsule_1"] {
        let prims = format!(
            "def {kind} \"C\" {{
    double radiusBottom = 2
    double radiusTop = 1
    double height = 1
    uniform token axis = \"Z\"
}}"
        );
        let (asset, ..) = layer(&format!("usd-{kind}"), "metersPerUnit = 1", &prims);
        let part = &asset.document.meshes[0].primitives[0];
        let read = |name: &str| asset.read_vectors::<3>(part.attributes[name]).unwrap();
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let leans = |([x, y, z], [a, b, c]): ([f32; 3], [f32; 3])| {
            let bottom = (x.hypot(y) - 2.0).abs() < 1e-4 && (z + 0.5).abs() < 1e-4;
            bottom && (c - half).abs() < 1e-3 && (a.hypot(b) - half).abs() < 1e-3
        };
        let found = read("POSITION").into_iter().zip(read("NORMAL"));
        assert!(found.filter(|both| leans(*both)).count() >= 32, "{kind}");
    }
}

#[test]
fn copies_can_be_hidden_by_long_numbers() {
    let prims = format!(
        "def PointInstancer \"Forest\" (
    delete inactiveIds = [9]
    append inactiveIds = [5000000001]
) {{
    rel prototypes = </Forest/Tree>
    int[] protoIndices = [0, 0, 0, 0]
    int64[] ids = [5000000000, 5000000001, 5000000002, 9]
    int64[] invisibleIds = [5000000002]
    point3f[] positions = [(0, 0, 0), (5, 0, 0), (10, 0, 0), (15, 0, 0)]
    def Mesh \"Tree\" {{ {TRIANGLE} }}
}}"
    );
    let (asset, ..) = layer("usd-inactive", "metersPerUnit = 1", &prims);
    let names = asset.document.nodes.iter().filter_map(|n| n.name.clone());
    let names: Vec<String> = names.filter(|name| name.starts_with("copy")).collect();
    assert_eq!(names, ["copy 0", "copy 3"]);
}

#[test]
fn many_hidden_copies_take_no_time() {
    let list =
        |all: std::ops::Range<u32>| all.map(|id| id.to_string()).collect::<Vec<_>>().join(", ");
    let count = 100_000;
    let prims = format!(
        "def PointInstancer \"Forest\" {{
    rel prototypes = </Forest/Tree>
    int[] protoIndices = [{}]
    int64[] invisibleIds = [{}]
    point3f[] positions = [{}]
    def Mesh \"Tree\" {{ {TRIANGLE} }}
}}",
        vec!["0"; count as usize].join(", "),
        list(0..count - 1),
        vec!["(0, 0, 0)"; count as usize].join(", "),
    );
    let (_, stats, _) = layer("usd-many-hidden", "metersPerUnit = 1", &prims);
    assert_eq!(stats.triangles, 1);
}

#[test]
fn many_nodes_of_one_name_get_names_of_their_own() {
    let mut asset = ball(4, 2);
    let mesh = Index::new(0);
    let names = ["a", "a", "a_2", "a"].map(Some);
    let names = names.into_iter().chain(vec![None; 20_000]);
    let doc = &mut asset.document;
    let nodes: Vec<Index<Node>> = names
        .map(|name| {
            doc.push(Node {
                name: name.map(str::to_owned),
                mesh: Some(mesh),
                ..Node::default()
            })
        })
        .collect();
    doc.scenes[0].nodes = nodes;
    let (bytes, _) = usdz::write(&asset).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let places = text
        .lines()
        .filter(|line| line.starts_with("    def Xform"));
    let names: Vec<&str> = places.filter_map(|line| line.split('"').nth(1)).collect();
    assert_eq!(&names[..4], ["a", "a_2", "a_2_2", "a_3"]);
    let different: std::collections::HashSet<&&str> = names.iter().collect();
    assert_eq!((names.len(), different.len()), (20_004, 20_004));
}

#[test]
fn materials_share_textures() {
    let folder = folder("usd-shared");
    let picture = even(2, [255, 0, 0, 255]);
    picture.save(folder.join("one.png")).unwrap();
    let other = even(2, [0, 255, 0, 255]);
    other.save(folder.join("two.png")).unwrap();
    let look = |at: usize, file: &str, wrap: &str| {
        format!(
            "def Material \"L{at}\" {{
    token outputs:surface.connect = </L{at}/S.outputs:surface>
    def Shader \"S\" {{
        uniform token info:id = \"UsdPreviewSurface\"
        color3f inputs:diffuseColor.connect = </L{at}/T.outputs:rgb>
        float inputs:roughness = 0.{at}
    }}
    def Shader \"T\" {{
        uniform token info:id = \"UsdUVTexture\"
        asset inputs:file = @./{file}.png@
        token inputs:wrapS = \"{wrap}\"
    }}
}}
def Mesh \"M{at}\" {{ {TRIANGLE}
    rel material:binding = </L{at}>
}}\n"
        )
    };
    let looks = [
        ("one", "repeat"),
        ("one", "repeat"),
        ("one", "clamp"),
        ("two", "repeat"),
    ];
    let looks = looks.iter().enumerate();
    let looks: String = looks
        .map(|(at, (file, wrap))| look(at + 1, file, wrap))
        .collect();
    let path = folder.join("model.usda");
    std::fs::write(&path, format!("#usda 1.0\n{looks}")).unwrap();
    let (asset, ..) = read(&path);
    let used = |at: usize| {
        let surface = asset.document.materials[at].pbr_metallic_roughness.clone();
        surface.unwrap().base_color_texture.unwrap().index.get()
    };
    assert_eq!([0, 1, 2, 3].map(used), [0, 0, 1, 2]);
    assert_eq!(asset.document.textures.len(), 3);
}

#[test]
fn a_part_of_the_input_is_not_written_over() {
    let folder = folder("usd-over");
    let part = folder.join("part.usdz");
    let (bytes, _) = usdz::write(&ball(8, 6)).unwrap();
    std::fs::write(&part, &bytes).unwrap();
    let scene = folder.join("scene.usda");
    std::fs::write(
        &scene,
        "#usda 1.0\ndef \"A\" (references = @./part.usdz@) {}\n",
    )
    .unwrap();
    let fields = serde_json::json!({ "input": scene, "output": part });
    let command: Convert = serde_json::from_value(fields).unwrap();
    let error = command.run(&Access::anywhere()).unwrap_err().to_string();
    assert!(error.contains("belongs to the input"), "{error}");
    assert_eq!(std::fs::read(&part).unwrap(), bytes);
}

/// Reads a file that has to be refused and gives the reason.
fn refused(name: &str, file: &str, bytes: impl AsRef<[u8]>) -> String {
    let path = folder(name).join(file);
    std::fs::write(&path, bytes).unwrap();
    load(&path, None).unwrap_err().to_string()
}

/// Reads a part ten thousand times and expects that this is refused.
fn too_often(name: &str, part: &str) {
    let copies = |of: &str| -> String {
        (0..100)
            .map(|n| format!("def \"c{n}\" (references = </{of}>) {{}}\n"))
            .collect()
    };
    let text = format!(
        "#usda 1.0\nclass SkelRoot \"L0\" {{\n{part}\n}}\nclass \"L1\" {{\n{}}}\ndef \"All\" {{\n{}}}\n",
        copies("L0"),
        copies("L1"),
    );
    let error = refused(name, "model.usda", text);
    assert!(error.contains("too much data"), "{error}");
}

/// The same item again and again, as a list.
fn many(item: &str, count: usize) -> String {
    vec![item; count].join(",")
}

#[test]
fn lists_that_are_read_again_count_again() {
    let holes = many("7", 14_000);
    too_often(
        "usd-again",
        &format!("def Mesh \"M\" {{ {TRIANGLE} int[] holeIndices = [{holes}] }}"),
    );
}

#[test]
fn names_that_are_read_again_count_again() {
    let names = many("\"a\"", 1500);
    too_often(
        "usd-names",
        &format!("def Mesh \"M\" {{ {TRIANGLE} uniform token[] skel:blendShapes = [{names}] }}"),
    );
}

#[test]
fn poses_count_by_their_length() {
    let still = "((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1))";
    let places = many("(0,0,0)", 6000);
    too_often(
        "usd-poses",
        &format!(
            "def Skeleton \"Bones\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    uniform token[] joints = [\"Hip\"]
    uniform matrix4d[] bindTransforms = [{still}]
    uniform matrix4d[] restTransforms = [{still}]
    rel skel:animationSource = <../Motion>
}}
def SkelAnimation \"Motion\" {{
    uniform token[] joints = [\"Hip\"]
    float3[] translations = [{places}]
    quatf[] rotations = [(1, 0, 0, 0)]
    half3[] scales = [(1, 1, 1)]
}}
def Mesh \"M\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    {TRIANGLE}
    int[] primvars:skel:jointIndices = [0, 0, 0] (interpolation = \"vertex\")
    float[] primvars:skel:jointWeights = [1, 1, 1] (interpolation = \"vertex\")
    rel skel:skeleton = <../Bones>
}}"
        ),
    );
}

#[test]
fn paths_of_a_binary_file_count_before_they_are_built() {
    // Twenty thousand parts below each other: every path repeats all names.
    let count = 20_000u32;
    let pack = |bytes: &[u8]| {
        // One block of LZ4 that is stored as it is.
        let mut out = vec![0, 0xf0];
        let mut left = bytes.len() - 15;
        while left >= 255 {
            out.push(255);
            left -= 255;
        }
        out.push(left as u8);
        out.extend(bytes);
        out
    };
    let long = |value: usize| (value as u64).to_le_bytes();
    // Whole numbers are stored as steps from one to the next.
    let numbers = |list: &[i32]| {
        let mut plain = 0i32.to_le_bytes().to_vec();
        plain.extend(vec![0xff; list.len().div_ceil(4)]);
        let mut last = 0;
        for value in list {
            plain.extend((value - last).to_le_bytes());
            last = *value;
        }
        let packed = pack(&plain);
        [&long(packed.len())[..], &packed].concat()
    };
    let names = [&b"\0"[..], &[b'a'; 300], b"\0"].concat();
    let packed = pack(&names);
    let tokens = [
        &long(2),
        &long(names.len()),
        &long(packed.len()),
        &packed[..],
    ]
    .concat();
    let order: Vec<i32> = (0..count as i32).collect();
    let own = vec![1; order.len()];
    let mut below = vec![-1; order.len()];
    below[order.len() - 1] = -2;
    let paths = [
        &long(order.len())[..],
        &long(order.len()),
        &numbers(&order),
        &numbers(&own),
        &numbers(&below),
    ]
    .concat();
    let mut file = b"PXR-USDC\0\x08\0\0\0\0\0\0".to_vec();
    file.extend([0; 72]);
    let mut table = long(2).to_vec();
    for (name, bytes) in [("TOKENS", tokens), ("PATHS", paths)] {
        let mut title = name.as_bytes().to_vec();
        title.resize(16, 0);
        table.extend(title);
        table.extend([long(file.len()), long(bytes.len())].concat());
        file.extend(bytes);
    }
    let place = long(file.len());
    file[16..24].copy_from_slice(&place);
    file.extend(table);
    let error = refused("usd-paths", "model.usdc", file);
    assert!(error.contains("too much data"), "{error}");
}

#[test]
fn references_that_double_are_refused_at_once() {
    let mut text = "#usda 1.0\nclass \"L0\" {}\n".to_owned();
    for level in 1..40 {
        let below = format!("(references = </L{}>) {{}}", level - 1);
        text += &format!("class \"L{level}\" {{ def \"x\" {below}\ndef \"y\" {below} }}\n");
    }
    text += "def \"All\" (references = </L39>) {}\n";
    let error = refused("usd-double", "model.usda", text);
    assert!(error.contains("too many parts"), "{error}");
}

#[test]
fn layers_that_double_are_refused_at_once() {
    let folder = folder("usd-layers");
    for level in 0..40 {
        let below = format!("@./l{}.usda@", level + 1);
        let text = format!("#usda 1.0\n(\nsubLayers = [{below}, {below}]\n)\n");
        std::fs::write(folder.join(format!("l{level}.usda")), text).unwrap();
    }
    std::fs::write(folder.join("l40.usda"), "#usda 1.0\n").unwrap();
    let error = load(&folder.join("l0.usda"), None).unwrap_err();
    assert!(error.to_string().contains("too many parts"), "{error}");
}

#[test]
fn inputs_in_a_circle_take_no_time() {
    // Five ways at every step, and each leads back to where it starts.
    let ways: String = ["in", "in1", "input", "fg", "value"]
        .map(|name| format!("color3f inputs:{name}.connect = </Look/Mix.outputs:out>\n"))
        .concat();
    let prims = format!(
        "def Material \"Look\" {{
    token outputs:surface.connect = </Look/Paint.outputs:surface>
    def Shader \"Paint\" {{
        uniform token info:id = \"UsdPreviewSurface\"
        color3f inputs:diffuseColor.connect = </Look/Mix.outputs:out>
        token outputs:surface
    }}
    def Shader \"Mix\" {{
        {ways}
        color3f outputs:out
    }}
}}
def Mesh \"M\" (prepend apiSchemas = [\"MaterialBindingAPI\"]) {{
    {TRIANGLE}
    rel material:binding = </Look>
}}"
    );
    let (_, stats, _) = layer("usd-circle", "", &prims);
    assert_eq!(stats.triangles, 1);
}

#[test]
fn steps_named_twice_count_twice() {
    let samples: String = (0..6000).map(|n| format!("{n}: ({n}, 0, 0),")).collect();
    let order = many("\"xformOp:translate\"", 1500);
    let error = refused(
        "usd-steps",
        "model.usda",
        format!(
            "#usda 1.0\ndef Xform \"A\" {{
    double3 xformOp:translate.timeSamples = {{ {samples} }}
    uniform token[] xformOpOrder = [{order}]
    def Mesh \"M\" {{ {TRIANGLE} }}
}}"
        ),
    );
    assert!(error.contains("too much data"), "{error}");
}

#[test]
fn long_turns_count_before_they_are_filled_in() {
    let samples: String = (0..1000)
        .map(|n| format!("{n}: {},", n % 2 * 1_000_000))
        .collect();
    let error = refused(
        "usd-turns",
        "model.usda",
        format!(
            "#usda 1.0\ndef Xform \"A\" {{
    double xformOp:rotateX.timeSamples = {{ {samples} }}
    double3 xformOp:translate = (0, 0, 0)
    double3 xformOp:scale = (1, 1, 1)
    uniform token[] xformOpOrder = [\"xformOp:translate\", \"xformOp:rotateX\", \"xformOp:scale\"]
    def Mesh \"M\" {{ {TRIANGLE} }}
}}"
        ),
    );
    assert!(error.contains("too much data"), "{error}");
}

#[test]
fn names_of_copies_count() {
    let error = refused(
        "usd-long-names",
        "model.usda",
        format!(
            "#usda 1.0\ndef PointInstancer \"All\" {{
    rel prototypes = </All/{name}>
    int[] protoIndices = [{}]
    point3f[] positions = [{}]
    def Mesh \"{name}\" {{ {TRIANGLE} }}
}}",
            many("0", 6000),
            many("(0,0,0)", 6000),
            name = "a".repeat(100_000),
        ),
    );
    assert!(error.contains("too much data"), "{error}");
}

#[test]
fn constant_weights_take_no_time() {
    let points = 30_000;
    let joints: Vec<String> = (0..5000).map(|n| format!("\"j{n}\"")).collect();
    let slots: Vec<String> = (0..5000).map(|n| n.to_string()).collect();
    let still = many("((1,0,0,0), (0,1,0,0), (0,0,1,0), (0,0,0,1))", 5000);
    let prims = format!(
        "def SkelRoot \"Root\" {{
def Skeleton \"Bones\" {{
    uniform token[] joints = [{}]
    uniform matrix4d[] bindTransforms = [{still}]
    uniform matrix4d[] restTransforms = [{still}]
}}
def Mesh \"M\" (prepend apiSchemas = [\"SkelBindingAPI\"]) {{
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, {}]
    point3f[] points = [{}, (1,0,0), (0,1,0)]
    uniform token subdivisionScheme = \"none\"
    int[] primvars:skel:jointIndices = [{}] (elementSize = 5000 interpolation = \"constant\")
    float[] primvars:skel:jointWeights = [{}, 1] (elementSize = 5000 interpolation = \"constant\")
    rel skel:skeleton = </Root/Bones>
}}
}}",
        joints.join(","),
        points - 1,
        many("(0,0,0)", points - 2),
        slots.join(","),
        many("0.001", 4999),
    );
    let (asset, stats, _) = layer("usd-constant", "", &prims);
    assert_eq!(stats.triangles, 1);
    let part = &asset.document.meshes[0].primitives[0];
    let own = asset
        .read_vectors::<4>(part.attributes["JOINTS_0"])
        .unwrap();
    assert!(own.iter().all(|own| own[0] == 4999.0), "{:?}", own[0]);
}

#[test]
fn a_skin_that_does_not_exist_is_told() {
    let mut asset = creature();
    for node in &mut asset.document.nodes {
        node.skin = node.skin.map(|_| Index::new(5));
    }
    let error = usdz::write(&asset).unwrap_err().to_string();
    assert!(error.contains("a skin that does not exist"), "{error}");
}

/// A ball that moves with keyframes at these times.
fn moving(times: &[[f32; 1]], places: &[[f32; 3]], how: &str) -> Asset {
    let mut asset = ball(8, 6);
    let input = asset.add_vectors(times, None, true).unwrap();
    let output = asset.add_vectors(places, None, false).unwrap();
    let mut animation = Animation::default();
    animation.samplers.push(AnimationSampler {
        input,
        output,
        interpolation: Some(how.into()),
        ..AnimationSampler::default()
    });
    animation.channels.push(Channel {
        target: ChannelTarget {
            node: Some(Index::new(0)),
            path: "translation".into(),
            ..ChannelTarget::default()
        },
        ..Channel::default()
    });
    asset.document.push(animation);
    asset
}

#[test]
fn curves_take_few_steps() {
    let mut places = [[0.0; 3]; 6];
    places[4] = [8.0, 0.0, 0.0];
    let asset = moving(&[[0.0], [400.0]], &places, "CUBICSPLINE");
    let (asset, ..) = there_and_back("usdz-curve", &asset);
    let sampler = &asset.document.animations[0].samplers[0];
    let times = asset.read_floats(sampler.input).unwrap();
    assert_eq!((times.len(), times.last()), (65, Some(&400.0)));
    let places = asset.read_vectors::<3>(sampler.output).unwrap();
    // Half way at half time, and slow at the start.
    assert_near(
        [places[32], places[8]],
        [[4.0, 0.0, 0.0], [0.34375, 0.0, 0.0]],
    );
}

#[test]
fn small_models_with_huge_scenes_are_not_written() {
    // One list of keyframes for many nodes.
    let times: Vec<[f32; 1]> = (0..60_000).map(|n| [n as f32]).collect();
    let mut asset = moving(&times, &vec![[0.0; 3]; times.len()], "LINEAR");
    let doc = &mut asset.document;
    for _ in 0..600 {
        let node = doc.push(Node::default());
        doc.scenes[0].nodes.push(node);
        let mut channel = doc.animations[0].channels[0].clone();
        channel.target.node = Some(node);
        doc.animations[0].channels.push(channel);
    }
    let error = usdz::write(&asset).unwrap_err().to_string();
    assert!(error.contains("too many poses"), "{error}");

    // The same points for many parts of a mesh.
    let mut asset = ball(200, 100);
    let parts = &mut asset.document.meshes[0].primitives;
    *parts = vec![parts[0].clone(); 1000];
    let error = usdz::write(&asset).unwrap_err().to_string();
    assert!(error.contains("too many points"), "{error}");

    // A mesh that bends, for many nodes.
    let mut asset = creature();
    let doc = &mut asset.document;
    let body = doc.nodes.iter().find(|node| node.skin.is_some());
    let body = body.unwrap().clone();
    for _ in 0..6000 {
        let node = doc.push(body.clone());
        doc.scenes[0].nodes.push(node);
    }
    let error = usdz::write(&asset).unwrap_err().to_string();
    assert!(error.contains("too many points"), "{error}");
}
