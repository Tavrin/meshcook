//! Reading each format.

mod common;

use std::path::Path;

use common::{folder, picture};
use gltf_kit::Asset;
use meshcook::import::load;
use meshcook::scene::world_triangles;
use meshcook::stats::Stats;

fn read(path: &Path) -> (Asset, Stats, Vec<String>) {
    let loaded = load(path, None).unwrap();
    let report = loaded.asset.validate();
    assert!(report.is_valid(), "{}: {:?}", path.display(), report.issues);
    let stats = Stats::new(&loaded.asset).unwrap();
    (loaded.asset, stats, loaded.notes)
}

#[test]
fn obj_with_materials_and_textures() {
    let folder = folder("obj");
    std::fs::create_dir(folder.join("maps")).unwrap();
    std::fs::write(folder.join("maps/Wood.png"), picture(32, 32)).unwrap();
    std::fs::write(
        folder.join("crate.mtl"),
        "newmtl wood\nKd 0.5 0.5 0.5\nmap_Kd C:\\work\\textures\\wood.png\nPr 0.4\n\
         newmtl glass\nKd 0.1 0.2 0.3\nd 0.25\nmap_Bump gone.png\n",
    )
    .unwrap();
    std::fs::write(
        folder.join("crate.obj"),
        "mtllib crate.mtl\no crate\nv 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 2 0 0\nv 2 1 0\n\
         vt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nusemtl wood\nf 1/1 2/2 3/3 4/4\n\
         usemtl glass\nf 2/1 5/2 6/3 3/4\n",
    )
    .unwrap();
    let (asset, stats, notes) = read(&folder.join("crate.obj"));
    assert_eq!(
        (stats.triangles, stats.vertices, stats.draw_calls),
        (4, 8, 2)
    );
    let doc = &asset.document;
    let wood = doc.materials[0].pbr_metallic_roughness.as_ref().unwrap();
    // The picture was found by name although its path is from elsewhere.
    assert!(wood.base_color_texture.is_some());
    assert_eq!(wood.roughness_factor, Some(0.4));
    let glass = doc.materials[1].pbr_metallic_roughness.as_ref().unwrap();
    assert_eq!(doc.materials[1].alpha_mode.as_deref(), Some("BLEND"));
    assert_eq!(glass.base_color_factor.unwrap()[3], 0.25);
    assert!(notes
        .iter()
        .any(|note| note.contains("gone.png is missing")));
    // V points down in glTF.
    let coordinates = doc.meshes[0].primitives[0].attributes["TEXCOORD_0"];
    let positions = doc.meshes[0].primitives[0].attributes["POSITION"];
    let at = asset.read_vectors::<3>(positions).unwrap();
    let origin = at.iter().position(|p| *p == [0.0; 3]).unwrap();
    assert_eq!(
        asset.read_vectors::<2>(coordinates).unwrap()[origin],
        [0.0, 1.0]
    );
}

#[test]
fn stl_text_and_binary_agree() {
    let folder = folder("stl");
    let triangles: [[[f32; 3]; 3]; 4] = [
        [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]],
        [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
        [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]],
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    ];
    let mut text = String::from("solid part\n");
    let mut binary = b"solid is how some binary files start too".to_vec();
    binary.resize(80, 0);
    binary.extend(4u32.to_le_bytes());
    for triangle in triangles {
        text += "facet normal 0 0 0\nouter loop\n";
        binary.extend([0; 12]);
        for corner in triangle {
            text += &format!("vertex {} {} {}\n", corner[0], corner[1], corner[2]);
            binary.extend(corner.iter().flat_map(|v| v.to_le_bytes()));
        }
        text += "endloop\nendfacet\n";
        binary.extend([0; 2]);
    }
    std::fs::write(folder.join("text.stl"), text + "endsolid\n").unwrap();
    std::fs::write(folder.join("binary.stl"), binary).unwrap();
    let (_, a, _) = read(&folder.join("text.stl"));
    let (_, b, _) = read(&folder.join("binary.stl"));
    // Corners at the same place are joined into one closed tetrahedron.
    assert_eq!((a.triangles, a.vertices, a.open_edges), (4, 4, 0));
    assert_eq!(a, b);
}

#[test]
fn ply_text_and_binary_agree() {
    let folder = folder("ply");
    let header = |format: &str| {
        format!(
            "ply\nformat {format} 1.0\ncomment test\nelement vertex 4\nproperty float x\n\
             property float y\nproperty float z\nproperty uchar red\nproperty uchar green\n\
             property uchar blue\nelement face 1\nproperty list uchar int vertex_indices\n\
             end_header\n"
        )
    };
    let corners = [[0.0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mut text = header("ascii");
    let mut little = header("binary_little_endian").into_bytes();
    let mut big = header("binary_big_endian").into_bytes();
    for [x, y] in corners {
        text += &format!("{x} {y} 0 255 188 0\n");
        little.extend([x, y, 0.0].iter().flat_map(|v| v.to_le_bytes()));
        big.extend([x, y, 0.0].iter().flat_map(|v| v.to_be_bytes()));
        little.extend([255, 188, 0]);
        big.extend([255, 188, 0]);
    }
    text += "4 0 1 2 3\n";
    little.push(4);
    big.push(4);
    for index in 0..4i32 {
        little.extend(index.to_le_bytes());
        big.extend(index.to_be_bytes());
    }
    let mut results = Vec::new();
    for (name, bytes) in [("a", text.into_bytes()), ("b", little), ("c", big)] {
        let path = folder.join(format!("{name}.ply"));
        std::fs::write(&path, bytes).unwrap();
        let (asset, stats, _) = read(&path);
        let color = asset.document.meshes[0].primitives[0].attributes["COLOR_0"];
        results.push((stats, asset.read_vectors::<4>(color).unwrap()));
    }
    assert_eq!((results[0].0.triangles, results[0].0.vertices), (2, 4));
    // PLY colours are sRGB; glTF stores light.
    assert!((results[0].1[0][1] - 0.503).abs() < 0.001);
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0], results[2]);
}

#[test]
fn broken_files_are_errors() {
    let folder = folder("broken");
    let cases: [(&str, &[u8]); 10] = [
        ("a.fbx", b"Kaydara FBX Binary  \0\x1a\0"),
        ("a.obj", b"v 0 0 0\nf 1 2 3\n"),
        ("a.stl", b"nothing"),
        ("b.stl", &[0; 90]),
        ("a.ply", b"ply\nformat ascii 1.0\nelement vertex 9\nproperty float x\nproperty float y\nproperty float z\nend_header\n1 2"),
        // Cut in the middle of a face.
        ("c.stl", b"solid a\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\n"),
        ("b.ply", b"ply\nformat ascii 1.0\nelement vertex 1\nproperty float x\nelement vertex 1\nproperty float x\nend_header\n0\n0\n"),
        ("c.ply", b"ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar float vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n3 nan 1 2\n"),
        ("a.glb", b"glTF"),
        ("a.usd", b"#usda 1.0"),
    ];
    for (name, bytes) in cases {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(load(&path, None).is_err(), "{name}");
    }
}

fn area(asset: &Asset) -> f32 {
    let area = |[a, b, c]: [glam::Vec3; 3]| (b - a).cross(c - a).length() / 2.0;
    let triangles = meshcook::scene::world_triangles(asset).unwrap();
    triangles.into_iter().map(area).sum()
}

#[test]
fn obj_oddities_are_read_or_noted() {
    let folder = folder("obj-odd");
    std::fs::write(folder.join("a.mtl"), "newmtl a\nKd 2 0.5 0.5\nd 1.5\n").unwrap();
    let materials = "newmtl b\nKd 0.5\nTr 0.7\nmap_Kd -s 4 4 1 paint.png\n";
    std::fs::write(folder.join("b.mtl"), materials).unwrap();
    std::fs::write(folder.join("paint.png"), picture(8, 8)).unwrap();
    // A dented polygon, a continued line, a name that is not UTF-8, normals
    // for one face only, two material files and an unknown material.
    let text = b"mtllib a.mtl b.mtl\nv 4 0 0\nv 1 1 0\nv 0 4 0\nv 0 0 0\nvn 0 0 1\n\
        g caf\xe9\nusemtl a\nf 1//1 2//1 3//1 4//1\nusemtl b\nf 1 2 \\\n3\n\
        usemtl c\nf 1 2 4\nl 1 4\n";
    std::fs::write(folder.join("odd.obj"), text).unwrap();
    let (asset, stats, notes) = read(&folder.join("odd.obj"));
    assert_eq!(stats.triangles, 4);
    assert!((area(&asset) - (4.0 + 4.0 + 2.0)).abs() < 1e-5);
    let color = |material: usize| {
        let material = &asset.document.materials[material];
        material
            .pbr_metallic_roughness
            .as_ref()
            .unwrap()
            .base_color_factor
            .unwrap()
    };
    assert_eq!(color(0), [1.0, 0.5, 0.5, 1.0]);
    assert!((color(1)[3] - 0.3).abs() < 1e-9);
    let notes = notes.join("\n");
    for part in ["line", "not defined", "-s 4 4 1", "no texture coordinates"] {
        assert!(notes.contains(part), "{part}: {notes}");
    }
}

#[test]
fn ply_oddities_are_read_or_noted() {
    let folder = folder("ply-odd");
    // An element without properties takes no room, whatever its count.
    let text = "ply\nformat ascii 1.0\ncomment no end_header yet\ncomment TextureFile a.png\n\
        element vertex 4\nproperty float x\nproperty float y\nproperty float z\n\
        element junk 9000000000000000000\nelement face 1\n\
        property list uchar int vertex_indices\nproperty uchar red\nproperty uchar green\n\
        property uchar blue\nend_header\n4 0 0\n1 1 0\n0 4 0\n0 0 0\n4 0 1 2 3 255 0 0\n";
    std::fs::write(folder.join("odd.ply"), text).unwrap();
    let (asset, stats, notes) = read(&folder.join("odd.ply"));
    assert_eq!(stats.triangles, 2);
    assert!((area(&asset) - 4.0).abs() < 1e-5);
    let notes = notes.join("\n");
    assert!(
        notes.contains("a.png") && notes.contains("colour"),
        "{notes}"
    );
}

#[test]
fn stl_loops_and_trailing_bytes() {
    let folder = folder("stl-odd");
    let corners = |points: &[[u8; 2]]| -> String {
        let line = |[x, y]: &[u8; 2]| format!("vertex {x} {y} 0\n");
        let lines: String = points.iter().map(line).collect();
        format!("facet normal 0 0 1\nouter loop\n{lines}endloop\nendfacet\n")
    };
    let square = corners(&[[0, 0], [1, 0], [1, 1], [0, 1]]);
    let triangle = corners(&[[3, 0], [4, 0], [3, 1]]);
    let text = format!("solid a\n{square}{triangle}endsolid a\n");
    std::fs::write(folder.join("loops.stl"), text).unwrap();
    let (asset, stats, _) = read(&folder.join("loops.stl"));
    assert_eq!(stats.triangles, 3);
    assert!((area(&asset) - 1.5).abs() < 1e-6);

    // Binary although it starts like text, with bytes after the end.
    let mut bytes = b"solid part".to_vec();
    bytes.resize(80, b' ');
    bytes.extend(1u32.to_le_bytes());
    for number in [
        0.0f32, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
    ] {
        bytes.extend(number.to_le_bytes());
    }
    bytes.extend([0; 5]);
    std::fs::write(folder.join("tail.stl"), bytes).unwrap();
    assert_eq!(read(&folder.join("tail.stl")).1.triangles, 1);
}

#[test]
fn textures_beside_the_model_and_below_the_resources() {
    let folder = folder("resources");
    std::fs::create_dir(folder.join("textures")).unwrap();
    std::fs::write(folder.join("textures/far.png"), picture(8, 8)).unwrap();
    std::fs::write(folder.join("near.png"), picture(16, 16)).unwrap();
    std::fs::write(
        folder.join("m.mtl"),
        "newmtl a\nmap_Kd near.png\nmap_Ke far.png\n",
    )
    .unwrap();
    let text = "mtllib m.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nusemtl a\nf 1/1 2/1 3/1\n";
    std::fs::write(folder.join("m.obj"), text).unwrap();
    let textures = folder.join("textures");
    let mut asset = load(&folder.join("m.obj"), Some(&textures)).unwrap().asset;
    assert_eq!(asset.document.images.len(), 2);

    // The same for a glTF, whose data lies beside it.
    asset.document.images[0].buffer_view = None;
    asset.document.images[0].mime_type = None;
    asset.document.images[0].uri = Some("far.png".into());
    asset.save(folder.join("m.gltf")).unwrap();
    std::fs::rename(folder.join("near.png"), folder.join("other.png")).unwrap();
    let asset = load(&folder.join("m.gltf"), Some(&textures)).unwrap().asset;
    assert!(asset.validate().is_valid());
}

/// A triangle below a parent, moving 10 units along x in one second.
const WALK: &str = r#"; FBX 6.1.0 project file
FBXHeaderExtension: { FBXVersion: 6100 }
Objects: {
 Model: "Model::Child", "Mesh" {
  Properties60: {
   Property: "Lcl Translation", "Lcl Translation", "A", 0,2,3
   Property: "Lcl Scaling", "Lcl Scaling", "A", 1,1,1
  }
  Vertices: 0,0,0,1,0,0,0,1,0
  PolygonVertexIndex: 0,1,-3
 }
 Model: "Model::Parent", "Null" { }
 Material: "Material::Red", "" {
  ShadingModel: "lambert"
  Properties60: { Property: "DiffuseColor", "ColorRGB", "", 1,0,0 }
 }
}
Connections: {
 Connect: "OO", "Model::Parent", "Model::Scene"
 Connect: "OO", "Model::Child", "Model::Parent"
 Connect: "OO", "Material::Red", "Model::Child"
}
Takes: {
 Take: "Walk" {
  LocalTime: 0,46186158000
  ReferenceTime: 0,46186158000
  Model: "Model::Child" {
   Channel: "Transform" {
    Channel: "T" {
     Channel: "X" {
      Default: 0
      KeyVer: 4005
      KeyCount: 2
      Key: 0,0,L,46186158000,10,L
     }
     Channel: "Y" { Default: 2 }
     Channel: "Z" { Default: 3 }
    }
   }
  }
 }
}
"#;

#[test]
fn fbx_with_hierarchy_material_and_animation() {
    let folder = folder("fbx");
    std::fs::write(folder.join("walk.fbx"), WALK).unwrap();
    let (asset, stats, _) = read(&folder.join("walk.fbx"));
    let doc = &asset.document;
    assert_eq!((stats.triangles, stats.vertices), (1, 3));
    let child = doc
        .nodes
        .iter()
        .position(|node| node.name.as_deref() == Some("Child"))
        .unwrap();
    let parent = doc
        .nodes
        .iter()
        .find(|node| node.name.as_deref() == Some("Parent"))
        .unwrap();
    assert!(parent.children.iter().any(|index| index.get() == child));
    let red = doc.materials[0].pbr_metallic_roughness.as_ref().unwrap();
    assert_eq!(red.base_color_factor.unwrap()[1..], [0.0, 0.0, 1.0]);

    let clip = &doc.animations[0];
    assert_eq!(clip.name.as_deref(), Some("Walk"));
    let channel = clip
        .channels
        .iter()
        .find(|channel| channel.target.path == "translation")
        .unwrap();
    assert_eq!(channel.target.node.unwrap().get(), child);
    let sampler = &clip.samplers[channel.sampler as usize];
    let times = asset.read_vectors::<1>(sampler.input).unwrap();
    let places = asset.read_vectors::<3>(sampler.output).unwrap();
    assert!((times.last().unwrap()[0] - 1.0).abs() < 1e-3);
    let (first, last) = (places[0], places[places.len() - 1]);
    // Same proportions as in the file, whatever unit it was converted from.
    let unit = first[1] / 2.0;
    assert!(
        (last[0] - first[0] - 10.0 * unit).abs() < 1e-4 * unit.abs().max(1.0),
        "{first:?} {last:?}"
    );
}

/// A sheet two metres high. Its lower corners follow a bone at the origin, the
/// upper ones a bone one metre up that turns by 90 degrees in one second.
const BEND: &str = r#"; FBX 7.4.0 project file
FBXHeaderExtension: { FBXVersion: 7400 }
GlobalSettings: { Properties70: {
 P: "UpAxis", "int", "Integer", "",1
 P: "UpAxisSign", "int", "Integer", "",1
 P: "FrontAxis", "int", "Integer", "",2
 P: "FrontAxisSign", "int", "Integer", "",1
 P: "CoordAxis", "int", "Integer", "",0
 P: "CoordAxisSign", "int", "Integer", "",1
 P: "UnitScaleFactor", "double", "Number", "",100
} }
Objects: {
 Geometry: 1, "Geometry::Sheet", "Mesh" {
  Vertices: *12 { a: 0,0,0, 1,0,0, 1,2,0, 0,2,0 }
  PolygonVertexIndex: *4 { a: 0,1,2,-4 }
 }
 Model: 2, "Model::Sheet", "Mesh" { }
 Model: 3, "Model::Base", "LimbNode" { }
 Model: 4, "Model::Tip", "LimbNode" {
  Properties70: { P: "Lcl Translation", "Lcl Translation", "", "A",0,1,0 }
 }
 Deformer: 10, "Deformer::Skin", "Skin" { }
 Deformer: 11, "SubDeformer::Base", "Cluster" {
  Indexes: *2 { a: 0,1 }
  Weights: *2 { a: 1,1 }
  Transform: *16 { a: 1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1 }
  TransformLink: *16 { a: 1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1 }
 }
 Deformer: 12, "SubDeformer::Tip", "Cluster" {
  Indexes: *2 { a: 2,3 }
  Weights: *2 { a: 1,1 }
  Transform: *16 { a: 1,0,0,0, 0,1,0,0, 0,0,1,0, 0,-1,0,1 }
  TransformLink: *16 { a: 1,0,0,0, 0,1,0,0, 0,0,1,0, 0,1,0,1 }
 }
 AnimationStack: 20, "AnimStack::Bend", "" { }
 AnimationLayer: 21, "AnimLayer::Base", "" { }
 AnimationCurveNode: 22, "AnimCurveNode::R", "" {
  Properties70: { P: "d|Z", "Number", "", "A",0 }
 }
 AnimationCurve: 23, "AnimCurve::", "" {
  KeyTime: *2 { a: 0,46186158000 }
  KeyValueFloat: *2 { a: 0,90 }
  KeyAttrFlags: *1 { a: 4 }
  KeyAttrDataFloat: *4 { a: 0,0,0,0 }
  KeyAttrRefCount: *1 { a: 2 }
 }
}
Connections: {
 C: "OO",1,2
 C: "OO",2,0
 C: "OO",3,0
 C: "OO",4,3
 C: "OO",10,1
 C: "OO",11,10
 C: "OO",12,10
 C: "OO",3,11
 C: "OO",4,12
 C: "OO",21,20
 C: "OO",22,21
 C: "OP",22,4,"Lcl Rotation"
 C: "OP",23,22,"d|Z"
}
"#;

#[test]
fn fbx_skeletons_bend_the_mesh() {
    let folder = folder("bend");
    std::fs::write(folder.join("bend.fbx"), BEND).unwrap();
    let (mut asset, stats, _) = read(&folder.join("bend.fbx"));
    assert_eq!(stats.skins, [2]);
    let corners = |asset: &Asset| -> Vec<[f32; 3]> {
        let triangles = world_triangles(asset).unwrap();
        let mut corners: Vec<_> = triangles
            .into_iter()
            .flatten()
            .map(|corner| corner.to_array().map(|v| (v * 1e4).round() / 1e4 + 0.0))
            .collect();
        corners.sort_by(|a, b| a.partial_cmp(b).unwrap());
        corners.dedup();
        corners
    };
    let still = [[0.0; 3], [0.0, 2.0, 0.0], [1.0, 0.0, 0.0], [1.0, 2.0, 0.0]];
    assert_eq!(corners(&asset), still);

    // The pose at the end of the animation.
    let clip = asset.document.animations.remove(0);
    for channel in clip.channels {
        let output = clip.samplers[channel.sampler as usize].output;
        let values = asset.read_floats(output).unwrap();
        let node = &mut asset.document[channel.target.node.unwrap()];
        if channel.target.path == "rotation" {
            let last = values.last_chunk::<4>().unwrap();
            node.rotation = Some(last.map(f64::from));
        }
    }
    let bent = [
        [-1.0, 1.0, 0.0],
        [-1.0, 2.0, 0.0],
        [0.0; 3],
        [1.0, 0.0, 0.0],
    ];
    assert_eq!(corners(&asset), bent);
}

#[test]
fn materials_share_what_they_pack_alike() {
    let folder = folder("share");
    std::fs::write(folder.join("r.png"), picture(8, 8)).unwrap();
    let material = |name: &str| format!("newmtl {name}\nmap_Pr r.png\n");
    std::fs::write(folder.join("m.mtl"), material("a") + &material("b")).unwrap();
    let text = "mtllib m.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\n\
        usemtl a\nf 1/1 2/1 3/1\nusemtl b\nf 1/1 3/1 2/1\n";
    std::fs::write(folder.join("m.obj"), text).unwrap();
    let doc = load(&folder.join("m.obj"), None).unwrap().asset.document;
    assert_eq!((doc.materials.len(), doc.images.len()), (2, 1));
}
