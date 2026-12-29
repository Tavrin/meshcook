//! Any file is read or refused, and what is made of it is valid glTF.
//!
//! The first byte chooses the format and what is done with the model.
#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use meshcook::commands::{Access, Optimize};
use meshcook::import::load;
use meshcook::stats::Stats;
use meshcook::texture::{decode, looks_like_normals};
use serde_json::json;

fuzz_target!(|data: &[u8]| {
    let Some((choice, data)) = data.split_first() else {
        return;
    };
    let extension = match choice % 8 {
        0 | 1 => "fbx",
        2 | 3 => "obj",
        4 => "stl",
        5 => "ply",
        6 => "glb",
        _ => {
            if decode(data).is_ok() {
                looks_like_normals(data);
            }
            return;
        }
    };
    let folder = std::env::temp_dir().join(format!("meshcook-fuzz-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).expect("a folder to work in");
    let mut model = data;
    if extension == "obj" {
        // What follows a zero byte is the file of the materials.
        let mut parts = data.splitn(2, |byte| *byte == 0);
        model = parts.next().unwrap_or_default();
        let materials = parts.next().unwrap_or_default();
        std::fs::write(folder.join("m.mtl"), materials).expect("a file");
    }
    let input = folder.join(format!("model.{extension}"));
    std::fs::write(&input, model).expect("a file");
    work(&input, *choice / 8);
    let _ = std::fs::remove_dir_all(&folder);
});

fn work(input: &Path, choice: u8) {
    let Ok(loaded) = load(input, None) else {
        return;
    };
    let report = loaded.asset.validate();
    if input.ends_with("model.glb") {
        // A broken glTF file is reported and not repaired.
        if !report.is_valid() {
            return;
        }
    } else {
        assert!(report.is_valid(), "{:?}", report.issues);
    }
    let Ok(stats) = Stats::new(&loaded.asset) else {
        return;
    };
    if stats.triangles > 5_000 || stats.vertices > 20_000 {
        return;
    }
    let output = input.with_extension("glb");
    let options = json!({
        "input": input,
        "output": output,
        "ratio": 0.5,
        // Levels inside the file do not go with joining.
        "lods": if choice & 16 == 0 { vec![0.4] } else { vec![] },
        "collider": if choice & 1 == 0 { "hull" } else { "box" },
        "embed_collider": true,
        "quantize": choice & 2 != 0,
        "compress": choice & 4 != 0,
        "sparse_morphs": choice & 8 != 0,
        "join": choice & 16 != 0,
        "instance": choice & 16 != 0,
        "drop_unused": choice & 16 != 0,
    });
    let options: Optimize = serde_json::from_value(options).expect("known options");
    match options.run(&Access::default()) {
        Ok(_) => {
            let asset = load(&output, None).expect("a file of ours").asset;
            let report = asset.validate();
            assert!(report.is_valid(), "{:?}", report.issues);
        }
        Err(error) => {
            let error = error.to_string();
            assert!(!error.contains("would be invalid"), "{error}");
        }
    }
}
