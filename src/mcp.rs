//! A Model Context Protocol server over standard input and output, so that
//! coding agents can use the commands as tools.

use std::io::{BufRead, Read as _, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::bake::Bake;
use crate::commands::{Access, Check, Convert, Diff, Inspect, MakeCollider, Merge, Optimize};
use crate::error::{fail, Result};
use crate::repair::Repair;
use crate::unwrap::Unwrap;

/// Protocol versions this server speaks, newest first.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest message read, in bytes.
const MAX_LINE: u64 = 1 << 24;

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: Value,
    writes: bool,
    run: fn(&Access, Value) -> Result<Value>,
}

fn tool<T: JsonSchema + DeserializeOwned, R: Serialize>(
    name: &'static str,
    description: &'static str,
    writes: bool,
    run: fn(&Access, Value) -> Result<Value>,
    _: fn(&T, &Access) -> Result<R>,
) -> Tool {
    let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default();
    if let Some(object) = schema.as_object_mut() {
        object.shift_remove("$schema");
        object.shift_remove("title");
        object.shift_remove("description");
        object.insert("additionalProperties".into(), false.into());
    }
    Tool {
        name,
        description,
        schema,
        writes,
        run,
    }
}

/// Builds a tool from an options type whose `run` does the work.
macro_rules! tools {
    ($($name:literal, $type:ty, $writes:literal, $description:literal;)*) => {
        vec![$(tool::<$type, _>(
            $name,
            $description,
            $writes,
            |access, arguments| {
                let options: $type = serde_json::from_value(arguments)
                    .map_err(|error| fail!("{error}"))?;
                Ok(serde_json::to_value(options.run(access)?)?)
            },
            <$type>::run,
        )),*]
    };
}

fn tools() -> Vec<Tool> {
    tools![
        "inspect", Inspect, false,
            "Measure a 3D model (glTF, FBX, OBJ, STL, PLY, USD): triangles, vertices, draw calls, size in metres, textures, skeletons, animations, open edges, and format errors.";
        "check", Check, false,
            "Check models against limits (triangles, texture size, draw calls, size in metres, ...) and the glTF format. `passed` is false when any limit is broken.";
        "diff", Diff, false,
            "Compare two models: counts that differ, and the largest and mean distance between their surfaces. Use it to verify that an optimized model kept its shape.";
        "convert", Convert, true,
            "Convert a model to glTF (.glb or .gltf) or .usdz without changing its content. Read `notes`: they list what was skipped or not found.";
        "optimize", Optimize, true,
            "Make a model game-ready: simplify to a triangle budget, add levels of detail, shrink or compress textures, make a collision shape, compress geometry. Skeletons, morph targets and animations are kept. Reports the cost before and after and how far the shape deviates.";
        "collider", MakeCollider, true,
            "Write a collision shape for a model: a box, a convex hull, one hull per separate piece, or several parts that follow a shape with holes, such as a room. `gap` tells how far the shape reaches beyond the model.";
        "merge", Merge, true,
            "Put several models into one glTF or .usdz file, each below a node named after its file.";
        "repair", Repair, true,
            "Repair the surface of a model: join open edges, drop doubled and empty triangles, turn triangles the right way round, fill small holes. Reports what was done and what is still open, and in `notes` the option that fills the rest; a clean model stays as it is.";
        "unwrap", Unwrap, true,
            "Give a model texture coordinates without overlaps, all meshes in one picture: for textures where there are none, else as a second set for light maps.";
        "bake", Bake, true,
            "Turn a dense scan or sculpt into a light model with normal, colour, roughness, emissive and occlusion textures that show the detail of the original. Give `triangles` or `ratio` to simplify it, or `onto` with a light model of the same size and place.";
    ]
}

/// Answers requests until the input ends.
pub fn serve(access: &Access, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let tools = tools();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let whole = line.len() < MAX_LINE as usize || line.ends_with(b"\n");
        if !whole {
            input.skip_until(b'\n')?;
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            _ if !whole => Some(failure(Value::Null, -32700, "the message is too long")),
            // Older versions of the protocol allow several at once.
            Ok(Value::Array(requests)) if !requests.is_empty() => {
                let replies: Vec<Value> = requests
                    .iter()
                    .filter_map(|request| answer(access, &tools, request))
                    .collect();
                (!replies.is_empty()).then(|| replies.into())
            }
            Ok(request) => answer(access, &tools, &request),
            Err(error) => Some(failure(Value::Null, -32700, &error.to_string())),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one message, `None` for notifications and for replies, which
/// this server never asked for.
fn answer(access: &Access, tools: &[Tool], request: &Value) -> Option<Value> {
    let is_request = request.get("method").is_some_and(Value::is_string);
    if !is_request && (request.get("result").is_some() || request.get("error").is_some()) {
        return None;
    }
    let id = match request.get("id") {
        None if is_request => return None,
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        _ => return Some(failure(Value::Null, -32600, "not a request with an id")),
    };
    let parameters = request.get("params").cloned().unwrap_or_default();
    let result = match request.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let asked = parameters.get("protocolVersion").and_then(Value::as_str);
            let version = VERSIONS.iter().find(|version| Some(**version) == asked);
            json!({
                "protocolVersion": version.unwrap_or(&VERSIONS[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "meshcook", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Paths are relative to the folder the server was started for. \
                    Inspect a model first, then optimize it, then use diff and check to verify the result.",
            })
        }
        Some("ping") => json!({}),
        Some("tools/list") => {
            let list: Vec<Value> = tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.schema,
                        "annotations": {
                            "readOnlyHint": !tool.writes,
                            "destructiveHint": tool.writes,
                            "idempotentHint": true,
                            "openWorldHint": false,
                        },
                    })
                })
                .collect();
            json!({ "tools": list })
        }
        Some("tools/call") => {
            let name = parameters
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(tool) = tools.iter().find(|tool| tool.name == name) else {
                return Some(failure(
                    id,
                    -32602,
                    &format!("there is no tool named {name:?}"),
                ));
            };
            let arguments = match parameters.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(arguments) => arguments.clone(),
            };
            let run = || known(tool, &arguments).and_then(|()| (tool.run)(access, arguments));
            // One broken file must not end the server.
            let result = catch_unwind(AssertUnwindSafe(run));
            match result.unwrap_or_else(|_| Err(fail!("the program failed on this input"))) {
                Ok(report) => json!({
                    "content": [{ "type": "text", "text": report.to_string() }],
                    "structuredContent": report,
                    "isError": false,
                }),
                Err(error) => json!({
                    "content": [{ "type": "text", "text": error.to_string() }],
                    "isError": true,
                }),
            }
        }
        _ => return Some(failure(id, -32601, "unknown method")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Refuses arguments the tool does not have, which would else be ignored.
fn known(tool: &Tool, arguments: &Value) -> Result<()> {
    let properties = tool.schema.get("properties").and_then(Value::as_object);
    let Some(arguments) = arguments.as_object() else {
        return Err(fail!("the arguments must be a JSON object"));
    };
    for name in arguments.keys() {
        if !properties.is_some_and(|properties| properties.contains_key(name)) {
            return Err(fail!("{} has no argument named {name:?}", tool.name));
        }
    }
    Ok(())
}
