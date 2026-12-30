//! The command line and the MCP server.

mod common;

use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use common::{ball, folder};
use meshcook::commands::{Access, Check, Convert};
use serde_json::{json, Value};

fn meshcook(folder: &Path, arguments: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_meshcook"))
        .args(arguments)
        .current_dir(folder)
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.code().unwrap(),
        String::from_utf8(text).unwrap(),
    )
}

#[test]
fn exit_codes_tell_failed_checks_from_errors() {
    let folder = folder("exit");
    ball(16, 12).save(folder.join("ball.glb")).unwrap();
    std::fs::write(
        folder.join("ok.json"),
        r#"{"max_triangles": 1000, "max_size": 2.5}"#,
    )
    .unwrap();
    std::fs::write(folder.join("typo.json"), r#"{"max_triangle": 1000}"#).unwrap();
    assert_eq!(
        meshcook(&folder, &["check", "ball.glb", "--budget", "ok.json"]).0,
        0
    );
    // A limit on the command line wins over the file.
    let arguments = [
        "check",
        "ball.glb",
        "--budget",
        "ok.json",
        "--max-triangles",
        "10",
    ];
    let (code, text) = meshcook(&folder, &arguments);
    assert_eq!(code, 1);
    assert!(text.contains("352 triangles, at most 10 allowed"), "{text}");
    assert_eq!(meshcook(&folder, &["check", "gone.glb"]).0, 1);
    // The data beside a .gltf file counts too.
    ball(64, 64).save(folder.join("split.gltf")).unwrap();
    let text = std::fs::metadata(folder.join("split.gltf")).unwrap().len();
    let limit = (2.0 * text as f64 / 1e6).to_string();
    let arguments = ["check", "split.gltf", "--max-megabytes", &limit];
    assert_eq!(meshcook(&folder, &arguments).0, 1);
    let (code, text) = meshcook(&folder, &["check", "ball.glb", "--budget", "typo.json"]);
    assert_eq!(code, 2);
    assert!(text.contains("no limit named max_triangle"), "{text}");
    assert_eq!(meshcook(&folder, &["inspect", "gone.glb"]).0, 2);
    // Neither a limit that is no number nor a list of limits can be met.
    let arguments = ["check", "ball.glb", "--max-size", "nan"];
    assert_eq!(meshcook(&folder, &arguments).0, 2);
    std::fs::write(folder.join("list.json"), "[1]").unwrap();
    let arguments = ["check", "ball.glb", "--budget", "list.json"];
    assert_eq!(meshcook(&folder, &arguments).0, 2);
}

#[test]
fn merged_models_keep_their_names() {
    let folder = folder("merge");
    ball(16, 12).save(folder.join("one.glb")).unwrap();
    ball(24, 16).save(folder.join("two.glb")).unwrap();
    let (code, text) = meshcook(&folder, &["merge", "one.glb", "two.glb", "-o", "all.gltf"]);
    assert_eq!(code, 0, "{text}");
    let asset = gltf_kit::Asset::open(folder.join("all.gltf")).unwrap();
    assert!(asset.validate().is_valid());
    let doc = &asset.document;
    let names: Vec<_> = doc.scenes[0]
        .nodes
        .iter()
        .map(|n| doc[*n].name.as_deref())
        .collect();
    assert_eq!(names, [Some("one"), Some("two")]);
}

#[test]
fn agents_can_list_and_call_tools_inside_the_root_only() {
    let folder = folder("mcp");
    let root = folder.join("root");
    std::fs::create_dir(&root).unwrap();
    ball(32, 24).save(root.join("ball.glb")).unwrap();
    ball(8, 6).save(folder.join("secret.glb")).unwrap();
    let call = |id: u32, name: &str, arguments: Value| {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments } })
    };
    let requests = [
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        call(
            2,
            "optimize",
            json!({ "input": "ball.glb", "output": "small.glb", "ratio": 0.5 }),
        ),
        call(
            3,
            "check",
            json!({ "inputs": ["small.glb"], "max_triangles": 100 }),
        ),
        call(4, "inspect", json!({ "input": "../secret.glb" })),
        call(
            5,
            "convert",
            json!({ "input": "ball.glb", "output": "../stolen.glb" }),
        ),
        call(
            6,
            "inspect",
            json!({ "input": "ball.glb", "colour": "red" }),
        ),
        call(7, "inspect", json!({ "input": "../missing/a.glb" })),
        call(8, "inspect", json!({ "input": "missing/a.glb" })),
    ];
    let input: String = requests
        .iter()
        .map(|request| format!("{request}\n"))
        .collect();
    let mut output = Vec::new();
    let access = Access::below(&root).unwrap();
    meshcook::mcp::serve(&access, Cursor::new(input), &mut output).unwrap();
    let replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // One reply for each request; the notification has none.
    assert_eq!(replies.len(), 9);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let optimize = tools
        .iter()
        .find(|tool| tool["name"] == "optimize")
        .unwrap();
    assert_eq!(
        optimize["inputSchema"]["required"],
        json!(["input", "output"])
    );
    assert!(optimize["inputSchema"]["properties"]["scale"].is_object());
    assert!(replies[2]["result"]["structuredContent"]["after"]["triangles"].as_u64() < Some(800));
    assert_eq!(replies[3]["result"]["structuredContent"]["passed"], false);
    for (reply, reason) in [
        (4, "is outside"),
        (5, "is outside"),
        (6, "no argument named"),
        // Not whether it exists there.
        (7, "is outside"),
        (8, "missing/a.glb:"),
    ] {
        assert_eq!(replies[reply]["result"]["isError"], true);
        let text = replies[reply]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains(reason), "{text}");
    }
    assert!(!folder.join("stolen.glb").exists());
}

fn replies(root: &Path, input: &[u8]) -> Vec<Value> {
    let mut output = Vec::new();
    let access = Access::below(root).unwrap();
    meshcook::mcp::serve(&access, Cursor::new(input), &mut output).unwrap();
    let lines = String::from_utf8(output).unwrap();
    let lines = lines.lines();
    lines.map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn odd_messages_do_not_end_the_server() {
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let mut input = b"\xff\xfe\n{\n".to_vec();
    input.extend(vec![b'['; 20_000_000]);
    let rest = format!(
        "\n[{ping},{ping}]\n[]\n{}\n{}\n{ping}\n",
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, r#"{"jsonrpc":"2.0","id":7,"result":{}}"#,
    );
    input.extend(rest.bytes());
    let replies = replies(&folder("odd"), &input);
    let code = |reply: usize| replies[reply]["error"]["code"].as_i64();
    assert_eq!(replies.len(), 7, "{replies:?}");
    assert_eq!([0, 1, 2].map(code), [Some(-32700); 3]);
    assert_eq!(replies[3].as_array().map(Vec::len), Some(2));
    assert_eq!([4, 5].map(code), [Some(-32600); 2]);
    assert_eq!(replies[6]["id"], 1);
}

#[cfg(unix)]
#[test]
fn links_do_not_lead_out_of_the_root() {
    use std::os::unix::fs::symlink;
    let folder = folder("links");
    let (root, outside) = (folder.join("root"), folder.join("outside"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    ball(16, 12).save(root.join("ball.glb")).unwrap();
    // The names of files that do not exist yet.
    for name in ["a.glb", "b.bin", "c.lod1.glb", "d.collision.glb"] {
        symlink(outside.join(name), root.join(name)).unwrap();
    }
    // A model whose data is a link.
    ball(16, 12).save(outside.join("e.gltf")).unwrap();
    std::fs::copy(outside.join("e.gltf"), root.join("e.gltf")).unwrap();
    symlink(outside.join("e.bin"), root.join("e.bin")).unwrap();
    let before = std::fs::read_dir(&outside).unwrap().count();
    let calls = [
        ("convert", json!({ "input": "ball.glb", "output": "a.glb" })),
        (
            "convert",
            json!({ "input": "ball.glb", "output": "b.gltf" }),
        ),
        (
            "optimize",
            json!({ "input": "ball.glb", "output": "c.glb", "lods": [0.5], "lod_files": true }),
        ),
        (
            "optimize",
            json!({ "input": "ball.glb", "output": "d.glb", "collider": "box" }),
        ),
        ("inspect", json!({ "input": "e.gltf" })),
    ];
    for (name, arguments) in calls {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments } });
        let reply = &replies(&root, call.to_string().as_bytes())[0];
        assert_eq!(reply["result"]["isError"], true, "{arguments}: {reply}");
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), before);
}

#[test]
fn damaged_pictures_are_told_and_fail_the_check() {
    let folder = folder("damaged-picture");
    let access = Access::anywhere();
    let mut paths = Vec::new();
    for name in ["whole", "broken"] {
        let mut png = common::picture(64, 64);
        if name == "broken" {
            let middle = png.len() / 2;
            png[middle] ^= 1;
        }
        let mut asset = ball(16, 12);
        common::paint(&mut asset, &png);
        let path = folder.join(name).with_extension("glb");
        asset.save(&path).unwrap();
        paths.push(path);
    }
    let check: Check = serde_json::from_value(json!({ "inputs": paths })).unwrap();
    let report = check.run(&access).unwrap();
    assert!(report.files[0].failures.is_empty(), "{report}");
    let failures = &report.files[1].failures;
    assert!(
        failures[0].contains("the picture paint is damaged"),
        "{report}"
    );
    assert_eq!(failures.len(), 1);

    let output = folder.join("copy.glb");
    let convert = json!({ "input": paths[1], "output": output });
    let convert: Convert = serde_json::from_value(convert).unwrap();
    let notes = convert.run(&access).unwrap().notes;
    assert!(
        notes.iter().any(|note| note.contains("is damaged")),
        "{notes:?}"
    );
}

/// A server with a Blender that never ends.
#[cfg(unix)]
struct Slow {
    folder: std::path::PathBuf,
    server: std::process::Child,
    input: std::process::ChildStdin,
    lines: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
}

#[cfg(unix)]
impl Slow {
    fn new(name: &str) -> Self {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        let folder = folder(name);
        std::fs::create_dir(folder.join("tmp")).unwrap();
        std::fs::write(folder.join("model.blend"), "").unwrap();
        let blender = folder.join("blender");
        std::fs::write(
            &blender,
            "#!/bin/sh\necho $$ > ../../started\nexec sleep 600\n",
        )
        .unwrap();
        std::fs::set_permissions(&blender, PermissionsExt::from_mode(0o755)).unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_meshcook"))
            .args(["mcp", "--allow-blender", "--root"])
            .arg(&folder)
            .env("MESHCOOK_BLENDER", &blender)
            .env("TMPDIR", folder.join("tmp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = server.stdin.take().unwrap();
        let lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let mut slow = Self {
            folder,
            server,
            input,
            lines,
        };
        slow.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "input": "model.blend" } } }));
        slow.wait(|folder| folder.join("started").exists());
        slow
    }

    fn send(&mut self, message: &Value) {
        use std::io::Write as _;
        writeln!(self.input, "{message}").unwrap();
    }

    /// The limit only ends a test that hangs.
    fn wait(&self, done: impl Fn(&Path) -> bool) {
        let start = std::time::Instant::now();
        while !done(&self.folder) {
            assert!(start.elapsed().as_secs() < 300, "nothing happened");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Blender has ended and its folder is gone.
    fn wait_for_order(&self) {
        let id = std::fs::read_to_string(self.folder.join("started")).unwrap();
        self.wait(|folder| {
            let alive = Command::new("kill").args(["-0", id.trim()]).output();
            !alive.unwrap().status.success()
                && folder.join("tmp").read_dir().unwrap().next().is_none()
        });
    }
}

#[cfg(unix)]
#[test]
fn calls_can_be_cancelled_and_the_server_stays_awake() {
    let mut slow = Slow::new("cancelled-call");
    slow.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let mut reply = || -> Value {
        let line = slow.lines.next().unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    };
    assert_eq!(reply()["id"], 2);
    slow.send(
        &json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 1 } }),
    );
    slow.wait_for_order();
    // There is no answer to the first call.
    slow.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }));
    let line = slow.lines.next().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 3);
    drop(slow.input);
    assert!(slow.server.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn nothing_stays_when_the_server_is_killed() {
    let mut slow = Slow::new("killed-server");
    slow.server.kill().unwrap();
    slow.server.wait().unwrap();
    slow.wait_for_order();
}
