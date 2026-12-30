//! The command line and the MCP server.

mod common;

use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use common::{ball, folder};
use meshcook::commands::Access;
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
