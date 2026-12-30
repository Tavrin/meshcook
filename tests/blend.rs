//! Reading `.blend` files, with a script that stands in for Blender.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use common::{ball, folder};

/// Runs the program with a temporary folder of its own, and says whether it
/// passed, what it wrote, and what was left in the temporary folder.
fn meshcook(folder: &Path, arguments: &[&str], input: &str) -> (bool, String, usize) {
    let temporary = folder.join("tmp");
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::write(folder.join("input.txt"), input).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_meshcook"))
        .args(arguments)
        .current_dir(folder)
        .env("TMPDIR", &temporary)
        .env("PATH", "/usr/bin:/bin")
        .env_remove("MESHCOOK_BLENDER")
        .stdin(std::fs::File::open(folder.join("input.txt")).unwrap())
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    let left = std::fs::read_dir(&temporary).unwrap().count();
    let text = String::from_utf8(text).unwrap();
    (output.status.success(), text, left)
}

#[test]
fn blender_is_started_without_running_the_file() {
    let folder = folder("blend");
    std::fs::write(folder.join("model.blend"), "BLENDER").unwrap();
    std::fs::write(folder.join("broken.blend"), "BLENDER").unwrap();
    ball(16, 12).save(folder.join("ball.glb")).unwrap();
    let program = folder.join("stand-in");
    let script = "#!/bin/sh\n\
        here=$(dirname \"$0\")\n\
        echo \"$@\" > \"$here/arguments.txt\"\n\
        case \"$*\" in *broken.blend*) echo 'RuntimeError: no good'; exit 1;; esac\n\
        for word; do [ \"$word\" = more-joints ] || last=$word; done\n\
        cp \"$here/ball.glb\" \"$last\"\n";
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

    let inspect = ["inspect", "model.blend", "--blender", "stand-in"];
    let (passed, text, left) = meshcook(&folder, &inspect, "");
    assert!(passed && text.contains("352"), "{text}");
    assert_eq!(left, 0);
    let given = std::fs::read_to_string(folder.join("arguments.txt")).unwrap();
    let place = |what: &str| given.find(what).unwrap();
    assert!(place("--factory-startup") < place("model.blend"));
    assert!(place("--disable-autoexec") < place("model.blend"));
    assert!(!given.trim_end().ends_with("more-joints"));

    let convert = ["convert", "model.blend", "o.glb", "--more-joints"];
    let blender = ["--blender", "stand-in"];
    let (passed, text, _) = meshcook(&folder, &[&convert[..], &blender].concat(), "");
    assert!(passed, "{text}");
    let given = std::fs::read_to_string(folder.join("arguments.txt")).unwrap();
    assert!(given.trim_end().ends_with(" more-joints"), "{given}");

    let inspect = ["inspect", "broken.blend", "--blender", "stand-in"];
    let (passed, text, left) = meshcook(&folder, &inspect, "");
    assert!(!passed && text.contains("no good"), "{text}");
    assert_eq!(left, 0);

    // The server only starts Blender when it was told so.
    let call = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":\
        {\"name\":\"inspect\",\"arguments\":{\"input\":\"model.blend\"}}}\n";
    let (_, text, _) = meshcook(&folder, &["mcp"], call);
    assert!(text.contains("--allow-blender"), "{text}");
}

#[test]
fn a_missing_blender_is_explained() {
    let folder = folder("no-blender");
    std::fs::write(folder.join("model.blend"), "BLENDER").unwrap();
    let inspect = ["inspect", "model.blend", "--blender", "nowhere"];
    let (passed, text, _) = meshcook(&folder, &inspect, "");
    assert!(!passed && text.contains("no program nowhere"), "{text}");
}

/// A `bpy` with a head that has shape keys, a mirrored chair, a cap with both
/// and a body on an armature. It tells what the export would hold.
const BPY: &str = r#"
import sys, types
class Thing:
    def __init__(self, **own): self.__dict__.update(own)
def modifier(kind): return Thing(type=kind, show_viewport=True)
def thing(name, keys, *kinds):
    own = Thing(name=name, type='MESH', library=None, instance_collection=None,
                data=Thing(made=name, shape_keys=keys), modifiers=[modifier(k) for k in kinds])
    own.evaluated_get = lambda graph: own
    return own
def bake(own, preserve_all_data_layers, depsgraph):
    kinds = [m.type for m in own.modifiers if m.show_viewport]
    return Thing(made=own.name + ' with ' + ' '.join(kinds), shape_keys=None)
def export(filepath, export_apply, **more):
    folder = sys.argv[0].rsplit('/', 1)[0]
    with open(folder + '/export.txt', 'w') as file:
        print(export_apply, *[o.data.made for o in objects], sep='\n', file=file)
    with open(folder + '/ball.glb', 'rb') as ball, open(filepath, 'wb') as out:
        out.write(ball.read())
objects = [thing('head', KEYS), thing('chair', None, 'MIRROR'),
           thing('cap', KEYS, 'SUBSURF'), thing('body', None, 'MIRROR', 'ARMATURE')]
sys.modules['bpy'] = Thing(
    context=Thing(scene=Thing(objects=objects), evaluated_depsgraph_get=lambda: None),
    data=Thing(meshes=Thing(new_from_object=bake)),
    utils=Thing(blend_paths=lambda absolute, packed: [sys.argv[0].rsplit('/', 1)[0] + '/part.glb']),
    ops=Thing(export_scene=Thing(gltf=export)))
"#;

#[test]
fn shape_keys_keep_only_their_own_modifiers() {
    if Command::new("/usr/bin/python3").arg("-V").output().is_err() {
        eprintln!("skipped: this needs Python");
        return;
    }
    for (keys, expected) in [
        (
            "True",
            "False\nhead\nchair with MIRROR\ncap\nbody with MIRROR\n",
        ),
        ("None", "True\nhead\nchair\ncap\nbody\n"),
    ] {
        let folder = folder(&format!("blend-keys-{keys}"));
        std::fs::write(folder.join("model.blend"), "BLENDER").unwrap();
        ball(16, 12).save(folder.join("ball.glb")).unwrap();
        let run = "
arguments = sys.argv
script = arguments[arguments.index('--python-expr') + 1]
exec(compile(script, 'script', 'exec'), {'__name__': '__main__'})
";
        let program = folder.join("stand-in");
        let text = format!("#!/usr/bin/python3\n{}{run}", BPY.replace("KEYS", keys));
        std::fs::write(&program, text).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inspect = ["inspect", "model.blend", "--blender", "stand-in"];
        let (passed, text, _) = meshcook(&folder, &inspect, "");
        assert!(passed, "{text}");
        let export = std::fs::read_to_string(folder.join("export.txt")).unwrap();
        assert_eq!(export, expected);
        // Only the cap still waits for its modifier.
        assert_eq!(
            text.contains("not applied to cap, which"),
            keys == "True",
            "{text}"
        );
        assert!(!text.contains("chair"), "{text}");
        // What the file refers to stays as it is.
        ball(4, 2).save(folder.join("part.glb")).unwrap();
        let convert = [
            "convert",
            "model.blend",
            "part.glb",
            "--blender",
            "stand-in",
        ];
        let (passed, text, _) = meshcook(&folder, &convert, "");
        assert!(!passed && text.contains("belongs to the input"), "{text}");
    }
}
