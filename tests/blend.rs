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

/// A `bpy` with a head that has shape keys, a mirrored chair, a cap and a hat
/// with both, and a body on an armature. The hat gets another mesh for each
/// shape key. It tells what the export would hold.
const BPY: &str = r#"
import sys, types
class Thing:
    def __init__(self, **own): self.__dict__.update(own)
class Many(list):
    def foreach_get(self, what, values): values[:] = [self.first] * len(values)
    def foreach_set(self, what, values): self.first = values[0]
def modifier(kind): return Thing(type=kind, show_viewport=True)
def key(name): return Thing(name=name, mute=name == 'smile', value=0.25, slider_min=0, slider_max=1)
def keys(): return Thing(use_relative=True, animation_data=None, key_blocks=[key('Basis'), key('smile')])
def thing(name, keys, *kinds):
    own = Thing(name=name, type='MESH', library=None, instance_collection=None,
                show_only_shape_key=False, active_shape_key_index=0,
                data=Thing(made=name, shape_keys=keys), modifiers=[modifier(k) for k in kinds])
    own.evaluated_get = lambda graph: own
    def add(name, from_mix):
        own.data.shape_keys = own.data.shape_keys or Thing(key_blocks=[])
        own.data.shape_keys.key_blocks.append(Thing(name=name, data=Many()))
        return own.data.shape_keys.key_blocks[-1]
    own.shape_key_add = add
    return own
def bake(own, preserve_all_data_layers, depsgraph):
    kinds = [m.type for m in own.modifiers if m.show_viewport]
    vertices, loops = Many([0] * 3), Many([0] * 3)
    index = own.active_shape_key_index if own.show_only_shape_key else 0
    muted = own.data.shape_keys and own.data.shape_keys.key_blocks[index].mute
    vertices.first, loops.first = 0 if muted else index * 7.0, index if own.name == 'hat' else 0
    return Thing(made=own.name + ' with ' + ' '.join(kinds), shape_keys=None,
                 vertices=vertices, loops=loops)
def told(o):
    keys = o.data.shape_keys.key_blocks if o.data.shape_keys else []
    return ' '.join([o.data.made] + [f'{k.name}={k.data.first} {k.mute}' for k in keys if hasattr(k, 'data')])
def export(filepath, export_apply, **more):
    folder = sys.argv[0].rsplit('/', 1)[0]
    with open(folder + '/export.txt', 'w') as file:
        print(export_apply, *[told(o) for o in objects], sep='\n', file=file)
    with open(folder + '/ball.glb', 'rb') as ball, open(filepath, 'wb') as out:
        out.write(ball.read())
objects = [thing('head', KEYS), thing('chair', None, 'MIRROR'),
           thing('cap', KEYS, 'SUBSURF', 'ARMATURE'), thing('hat', KEYS, 'DECIMATE'),
           thing('body', None, 'MIRROR', 'ARMATURE')]
sys.modules['bpy'] = Thing(
    context=Thing(scene=Thing(objects=objects), evaluated_depsgraph_get=lambda: None,
                  view_layer=Thing(update=lambda: None)),
    data=Thing(meshes=Thing(new_from_object=bake)),
    utils=Thing(blend_paths=lambda absolute, packed: [sys.argv[0].rsplit('/', 1)[0] + '/part.glb']),
    ops=Thing(export_scene=Thing(gltf=export)))
"#;

#[test]
fn modifiers_are_applied_beside_shape_keys() {
    if Command::new("/usr/bin/python3").arg("-V").output().is_err() {
        eprintln!("skipped: this needs Python");
        return;
    }
    for (keys, expected) in [
        (
            "keys()",
            "False\nhead\nchair with MIRROR\n\
             cap with SUBSURF Basis=0.0 False smile=7.0 True\nhat\nbody with MIRROR\n",
        ),
        ("None", "True\nhead\nchair\ncap\nhat\nbody\n"),
    ] {
        let folder = folder(&format!("blend-keys-{}", keys.len()));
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
        // Only the hat still waits for its modifier.
        assert_eq!(
            text.contains("not applied to hat: "),
            keys == "keys()",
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
