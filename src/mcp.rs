//! A Model Context Protocol server over standard input and output, so that
//! coding agents can use the commands as tools.

use std::ffi::OsString;
use std::io::{BufRead, Read as _, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

/// A program that runs one call and ends. A call that takes too long, or one
/// that breaks down, then does not take the server with it.
#[derive(Debug, Clone)]
pub struct Helper {
    /// The program, which hands its input and output to [`call`].
    pub program: PathBuf,
    /// Its arguments.
    pub arguments: Vec<OsString>,
    /// How long a call may take.
    pub patience: Duration,
}

/// How long a call that is stopped may take to put things in order.
const GRACE: Duration = Duration::from_secs(3);

impl Helper {
    /// `None` when the call was cancelled.
    fn run(
        &self,
        tool: &Tool,
        arguments: &Value,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Result<Value>> {
        let child = Command::new(&self.program)
            .args(&self.arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => return Some(Err(error.into())),
        };
        // This closes its input, which tells it to end.
        let result = self.ask(&mut child, tool, arguments, cancelled);
        let start = Instant::now();
        while matches!(child.try_wait(), Ok(None)) && start.elapsed() < GRACE {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = child.kill();
        let _ = child.wait();
        result
    }

    fn ask(
        &self,
        child: &mut Child,
        tool: &Tool,
        arguments: &Value,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Result<Value>> {
        let start = Instant::now();
        let broken = || Some(Err(fail!("the program broke down on this input")));
        let (Some(mut input), Some(mut output)) = (child.stdin.take(), child.stdout.take()) else {
            return broken();
        };
        let request = json!({ "name": tool.name, "arguments": arguments });
        // One that has ended already gives no answer either.
        let _ = writeln!(input, "{request}").and_then(|()| input.flush());
        let answer = std::thread::spawn(move || {
            let mut text = Vec::new();
            output.read_to_end(&mut text).map(|_| text)
        });
        while !answer.is_finished() {
            if cancelled() {
                return None;
            }
            if start.elapsed() > self.patience {
                return Some(Err(fail!(
                    "stopped after {} s; try fewer options or a simpler model, or start the \
                     server with a larger --timeout",
                    self.patience.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Ok(Ok(text)) = answer.join() else {
            return broken();
        };
        let Ok(mut answer) = serde_json::from_slice::<Value>(&text) else {
            return broken();
        };
        Some(match answer.get("error").and_then(Value::as_str) {
            Some(error) => Err(fail!("{error}")),
            None => Ok(answer["report"].take()),
        })
    }
}

/// Ends this program when its input closes: the server that started it is gone
/// or no longer wants the answer.
pub fn end_with_server() {
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        crate::leave::leave(2);
    });
}

/// Runs the call that a [`Helper`] sends: reads one line and writes the answer.
pub fn call(access: &Access, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut line = Vec::new();
    input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)?;
    let mut request: Value = serde_json::from_slice(&line)?;
    let tools = tools();
    let name = request["name"].as_str().unwrap_or_default();
    let tool = tools.iter().find(|tool| tool.name == name);
    let tool = tool.ok_or_else(|| fail!("there is no tool named {name:?}"))?;
    let answer = match (tool.run)(access, request["arguments"].take()) {
        Ok(report) => json!({ "report": report }),
        Err(error) => json!({ "error": error.to_string() }),
    };
    writeln!(output, "{answer}")?;
    Ok(output.flush()?)
}

/// Answers requests until the input ends.
pub fn serve(access: &Access, input: impl BufRead, mut output: impl Write) -> Result<()> {
    let tools = tools();
    let run = |_: &Value, tool: &Tool, arguments| Some((tool.run)(access, arguments));
    messages(input, |message| {
        reply(&mut output, answer(&run, &tools, message))
    })
}

/// Like [`serve`], with a program of its own for each call. Meanwhile it
/// answers whether it is alive, and calls can be cancelled.
pub fn serve_apart(helper: &Helper, input: impl BufRead, output: impl Write + Send) -> Result<()> {
    let tools = tools();
    let output = Mutex::new(output);
    let send = |answer| reply(&mut *lock(&output), answer);
    let cancelled: Mutex<Vec<Value>> = Mutex::default();
    let run = |id: &Value, tool: &Tool, arguments| {
        let cancelled = || lock(&cancelled).contains(id);
        helper.run(tool, &arguments, &cancelled)
    };
    std::thread::scope(|scope| {
        let (waiting, next) = mpsc::channel();
        let (tools, run) = (&tools, &run);
        scope.spawn(move || {
            for message in next {
                // When nobody reads the answers, the input ends as well.
                let _ = send(answer(run, tools, message));
            }
        });
        messages(input, |message| {
            let method = message.as_ref().ok().and_then(|m| m["method"].as_str());
            match method {
                Some("ping") => return send(answer(run, tools, message)),
                Some("notifications/cancelled") => {
                    let id = message.unwrap_or_default()["params"]["requestId"].take();
                    let mut cancelled = lock(&cancelled);
                    // Those of long ago were answered.
                    if cancelled.len() >= 1000 {
                        cancelled.remove(0);
                    }
                    cancelled.push(id);
                }
                // This thread ends only after all messages.
                _ => drop(waiting.send(message)),
            }
            Ok(())
        })
    })
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reply(output: &mut impl Write, answer: Option<Value>) -> Result<()> {
    if let Some(answer) = answer {
        writeln!(output, "{answer}")?;
        output.flush()?;
    }
    Ok(())
}

/// Hands over every message, or what is wrong with it.
fn messages(
    mut input: impl BufRead,
    mut handle: impl FnMut(std::result::Result<Value, String>) -> Result<()>,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let whole = line.len() < MAX_LINE as usize || line.ends_with(b"\n");
        if !whole {
            input.skip_until(b'\n')?;
            handle(Err("the message is too long".into()))?;
        } else if !line.trim_ascii().is_empty() {
            handle(serde_json::from_slice(&line).map_err(|error| error.to_string()))?;
        }
    }
}

/// Runs a tool for the request with this id. `None` when it was cancelled.
type Run<'a> = dyn Fn(&Value, &Tool, Value) -> Option<Result<Value>> + 'a;

fn answer(run: &Run, tools: &[Tool], message: std::result::Result<Value, String>) -> Option<Value> {
    match message {
        // Older versions of the protocol allow several at once.
        Ok(Value::Array(requests)) if !requests.is_empty() => {
            let requests = requests.iter();
            let replies = requests.filter_map(|request| answer_one(run, tools, request));
            let replies: Vec<Value> = replies.collect();
            (!replies.is_empty()).then(|| replies.into())
        }
        Ok(request) => answer_one(run, tools, &request),
        Err(error) => Some(failure(Value::Null, -32700, &error)),
    }
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one message, `None` for cancelled calls, for notifications, and
/// for replies, which this server never asked for.
fn answer_one(run: &Run, tools: &[Tool], request: &Value) -> Option<Value> {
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
            let run = || match known(tool, &arguments) {
                Ok(()) => run(&id, tool, arguments),
                Err(error) => Some(Err(error)),
            };
            // One broken file must not end the server.
            let result = catch_unwind(AssertUnwindSafe(run));
            let broken = |_| Some(Err(fail!("the program failed on this input")));
            match result.unwrap_or_else(broken)? {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_hangs_or_breaks_down_is_ended() {
        let run = |script: &str, patience| {
            let helper = Helper {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), script.into()],
                patience: Duration::from_secs(patience),
            };
            let result = helper.run(&tools()[0], &json!({}), &|| false);
            result.unwrap().unwrap_err().to_string()
        };
        let start = Instant::now();
        assert!(run("exec sleep 600", 1).contains("stopped after 1 s"));
        assert!(start.elapsed() < Duration::from_secs(300));
        assert!(run("kill -9 $$", 600).contains("broke down"));
        assert!(run("echo '{\"error\": \"too large\"}'", 600).contains("too large"));
    }
}
