//! Reads `.blend` files: Blender, when it is installed, turns them into
//! glTF in the background.

use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{load_below, Choices, Loaded};
use crate::error::{fail, About as _, Result};
use crate::leave::{Started, Temporary};

/// Names the program when no option does.
const VARIABLE: &str = "MESHCOOK_BLENDER";

/// How long Blender may take.
const PATIENCE: Duration = Duration::from_secs(600);

/// What Blender runs. Modifiers are applied, or else a mirrored model would
/// miss its other half. Blender's exporter cannot do that and keep shape keys,
/// and knows only one answer for the whole scene. So with shape keys in it, all
/// objects get the mesh their modifiers make beforehand. Those with shape keys
/// get it once for each key; where the meshes do not match, the modifiers are
/// left out, and the names of these objects are written beside the model.
const SCRIPT: &str = "\
import bpy, sys
path = sys.argv[sys.argv.index('--') + 1]
more = {'export_all_influences': True} if sys.argv[-1] == 'more-joints' else {}
objects = list(bpy.context.scene.objects)
groups = [o.instance_collection for o in objects if o.instance_collection]
objects += [o for group in groups for o in group.all_objects]
objects = [o for o in dict.fromkeys(objects) if o.type == 'MESH']
keys = any(o.data.shape_keys for o in objects)
made, left = [], []

def bake(o):
    bpy.context.view_layer.update()
    graph = bpy.context.evaluated_depsgraph_get()
    return bpy.data.meshes.new_from_object(
        o.evaluated_get(graph), preserve_all_data_layers=True, depsgraph=graph)

def read(items, what, kind, size):
    values = [kind()] * (len(items) * size)
    items.foreach_get(what, values)
    return values

def bake_keys(o):
    # Blender shows one key at its full strength, whatever moves its value.
    first, places = None, []
    own = o.data.shape_keys
    before = o.show_only_shape_key, o.active_shape_key_index, [k.mute for k in own.key_blocks]
    o.show_only_shape_key = True
    try:
        for index, key in enumerate(own.key_blocks):
            key.mute = False
            o.active_shape_key_index = index
            mesh = bake(o)
            corners = read(mesh.loops, 'vertex_index', int, 1)
            places.append(read(mesh.vertices, 'co', float, 3))
            if first is None:
                first = mesh, corners
            elif corners != first[1] or len(places[-1]) != len(places[0]):
                raise RuntimeError('the modifiers make another mesh for each key')
    finally:
        o.show_only_shape_key, o.active_shape_key_index = before[:2]
        for key, mute in zip(own.key_blocks, before[2]):
            key.mute = mute
    return first[0], places

def put_keys(o, own, places):
    for old, place in zip(own.key_blocks, places):
        new = o.shape_key_add(name=old.name, from_mix=False)
        new.data.foreach_set('co', place)
        for what in 'slider_min', 'slider_max', 'value', 'mute':
            setattr(new, what, getattr(old, what))
    old = own.animation_data
    if not old:
        return
    new = o.data.shape_keys.animation_data_create()
    def copy(source, target, names):
        for name in names:
            if getattr(source, name, None) is not None:
                setattr(target, name, getattr(source, name))
    copy(old, new, ['action', 'action_slot'])
    for track in old.nla_tracks:
        other = new.nla_tracks.new()
        copy(track, other, ['name', 'mute'])
        for strip in track.strips:
            if strip.action:
                part = other.strips.new(strip.name, int(strip.frame_start), strip.action)
                copy(strip, part, ['action_slot', 'action_frame_start', 'action_frame_end',
                                   'scale', 'repeat', 'use_reverse', 'mute'])
    for driver in old.drivers:
        new.drivers.from_existing(src_driver=driver)

for o in objects if keys else []:
    if not any(m.type != 'ARMATURE' and m.show_viewport for m in o.modifiers):
        continue
    own = o.data.shape_keys
    if o.library or own and not own.use_relative:
        left.append(o.name)
        continue
    # The joints bend the mesh later.
    joints = [m for m in o.modifiers if m.type == 'ARMATURE' and m.show_viewport]
    for m in joints:
        m.show_viewport = False
    try:
        made.append((o, *(bake_keys(o) if own else (bake(o), None))))
    except RuntimeError:
        left.append(o.name)
    for m in joints:
        m.show_viewport = True
# Modifiers may look at other objects, which change only now.
for o, mesh, places in made:
    own = o.data.shape_keys
    o.data = mesh
    if places:
        put_keys(o, own, places)
bpy.ops.export_scene.gltf(filepath=path, export_format='GLB', use_visible=True, \
export_apply=not keys, **more)
with open(path + '.read', 'w', encoding='utf-8', errors='surrogateescape') as file:
    file.write('\\n'.join(bpy.utils.blend_paths(absolute=True, packed=False)))
if left:
    with open(path + '.kept', 'w', encoding='utf-8') as file:
        file.write('\\n'.join(left))
";

/// Follows the output for [`SCRIPT`] when more than four joints are wanted.
const MORE_JOINTS: &str = "more-joints";

/// Finds Blender: the one asked for, then the environment, then the `PATH`.
fn find(asked: Option<&Path>) -> Result<PathBuf> {
    let set = std::env::var_os(VARIABLE).filter(|value| !value.is_empty());
    let given = asked.map(Path::to_owned).or(set.map(PathBuf::from));
    if let Some(given) = given {
        // An absolute path does not depend on the folder Blender starts in.
        let full = std::path::absolute(&given)?;
        if full.is_file() {
            return Ok(full);
        }
        return Err(fail!(
            "there is no program {}; --blender or {VARIABLE} should name Blender itself",
            given.display()
        ));
    }
    let name = format!("blender{}", std::env::consts::EXE_SUFFIX);
    let folders = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&folders)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(&name))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            fail!(
                "reading .blend files needs Blender, which was not found; install it, or name \
                 it with --blender or {VARIABLE}"
            )
        })
}

/// Reads a `.blend` file with the help of Blender.
///
/// Nothing in the file runs: Blender starts without the settings of the user
/// and with the scripts of files turned off.
pub(crate) fn load_blend(
    path: &Path,
    blender: Option<&Path>,
    resources: Option<&Path>,
    choices: Choices,
) -> Result<Loaded> {
    std::fs::File::open(path).about(path)?;
    let full = std::path::absolute(path)?;
    let blender = find(blender)?;
    let folder = Temporary::folder()?;
    let place = folder.path();
    let output = place.join("model.glb");
    let log = place.join("log.txt");
    let file = std::fs::File::create(&log).about(&log)?;
    let arguments: [&OsStr; 11] = [
        "--background".as_ref(),
        "--factory-startup".as_ref(),
        // This has to stand before the file.
        "--disable-autoexec".as_ref(),
        "--python-exit-code".as_ref(),
        "1".as_ref(),
        full.as_ref(),
        // Once more, as settings in a file must not win.
        "--disable-autoexec".as_ref(),
        "--python-expr".as_ref(),
        SCRIPT.as_ref(),
        "--".as_ref(),
        output.as_ref(),
    ];
    let started = Started::new(|| {
        Command::new(&blender)
            .args(arguments)
            .args(choices.more_joints.then_some(MORE_JOINTS))
            .current_dir(place)
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file)
            .spawn()
            .about(&blender)
    })?;
    let start = Instant::now();
    let status = loop {
        let status = started.child().try_wait()?;
        if let Some(status) = status {
            break status;
        }
        if start.elapsed() > PATIENCE {
            return Err(fail!(
                "{}: Blender took longer than {} minutes",
                path.display(),
                PATIENCE.as_secs() / 60
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !status.success() || !output.is_file() {
        return Err(fail!(
            "{}: Blender could not export it{}",
            path.display(),
            reason(&log)
        ));
    }
    let mut loaded = load_below(&output, resources, None, choices).map_err(|error| {
        // The path of the temporary file would only confuse.
        let text = error.to_string();
        let own = format!("{}: ", output.display());
        let text = text.strip_prefix(&own).unwrap_or(&text);
        fail!("{}: {text}", path.display())
    })?;
    // Linked files and pictures belong to the input.
    let read = beginning(&place.join("model.glb.read"));
    let read = read.lines().map(|path| Path::new(path).canonicalize());
    loaded.files = read.flatten().collect();
    let names = beginning(&place.join("model.glb.kept"));
    let mut names = names.lines();
    let first: Vec<String> = names.by_ref().take(3).map(|name| short(name, 60)).collect();
    if !first.is_empty() {
        let more = match names.count() {
            0 => String::new(),
            count => format!(" and {count} more"),
        };
        loaded.notes.push(format!(
            "modifiers in Blender were not applied to {}{more}: they make another mesh for each \
             shape key, or the object belongs to another file",
            first.join(", ")
        ));
    }
    Ok(loaded)
}

/// The first part of a text file, empty without one.
fn beginning(path: &Path) -> String {
    let mut text = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(1 << 20).read_to_end(&mut text);
    }
    String::from_utf8_lossy(&text).into_owned()
}

fn short(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

/// The last thing Blender said about an error.
fn reason(log: &Path) -> String {
    let text = beginning(log);
    let error = text.lines().rfind(|line| line.contains("Error"));
    let error = error.map(str::trim);
    error.map_or_else(String::new, |line| format!(": {}", short(line, 200)))
}
