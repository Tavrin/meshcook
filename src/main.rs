//! The command line.

use std::fmt::Display;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use meshcook::bake::Bake;
use meshcook::commands::{Access, Check, Convert, Diff, Inspect, MakeCollider, Merge, Optimize};
use meshcook::error::Result;
use meshcook::mcp::Helper;
use meshcook::repair::Repair;
use meshcook::unwrap::Unwrap;
use serde::Serialize;

/// The allocator of musl has one lock for all threads.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Turn 3D models into game-ready glTF.
///
/// Reads glTF, FBX, OBJ, STL, PLY and USD, and .blend with the help of Blender;
/// writes glTF and .usdz. Exit code 0 means done or passed, 1 that a check
/// failed, 2 an error.
#[derive(Parser)]
#[command(version, max_term_width = 100)]
struct Cli {
    /// Print the report as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show what a model consists of and costs.
    Inspect(Inspect),
    /// Convert a model to glTF or .usdz without changing its content.
    Convert(Convert),
    /// Simplify, add levels of detail, shrink textures, make a collider, compress.
    Optimize(Box<Optimize>),
    /// Make a collision shape.
    Collider(MakeCollider),
    /// Check models against limits; fails when one is broken.
    Check(Box<Check>),
    /// Compare two models: counts and the distance between their surfaces.
    Diff(Diff),
    /// Put several models into one file.
    Merge(Merge),
    /// Close holes, join open edges and turn triangles the right way round.
    Repair(Repair),
    /// Lay the surface flat: texture coordinates without overlaps.
    Unwrap(Unwrap),
    /// Make a light model with textures that show the detail of a heavy one.
    Bake(Box<Bake>),
    /// Serve the commands to coding agents over the Model Context Protocol.
    Mcp {
        /// The only folder the server may read and write.
        #[arg(long, value_name = "DIR", default_value = ".")]
        root: PathBuf,
        /// Let the server start Blender to read .blend files. Blender may read
        /// files outside the folder that such a file refers to.
        #[arg(long)]
        allow_blender: bool,
        /// Stop a call that takes longer than this.
        #[arg(long, value_name = "SECONDS", default_value_t = 600)]
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        timeout: u64,
        /// Run the one call that the server hands over.
        #[arg(long, hide = true)]
        call: bool,
    },
}

/// Says nothing about crashes of the solver behind `unwrap`: it tries another
/// way then, and reports an error when there is none.
fn silence_solver() {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !info.location().is_some_and(|at| at.file().contains("faer")) {
            usual(info);
        }
    }));
}

fn main() -> ExitCode {
    silence_solver();
    let cli = Cli::parse();
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

/// Runs a command; false when a check did not pass.
fn run(cli: Cli) -> Result<bool> {
    let access = Access::anywhere();
    let json = cli.json;
    match cli.command {
        Command::Inspect(options) => print(json, &options.run(&access)?)?,
        Command::Convert(options) => print(json, &options.run(&access)?)?,
        Command::Optimize(options) => print(json, &options.run(&access)?)?,
        Command::Collider(options) => print(json, &options.run(&access)?)?,
        Command::Merge(options) => print(json, &options.run(&access)?)?,
        Command::Repair(options) => print(json, &options.run(&access)?)?,
        Command::Unwrap(options) => print(json, &options.run(&access)?)?,
        Command::Bake(options) => print(json, &options.run(&access)?)?,
        Command::Check(options) => {
            let report = options.run(&access)?;
            print(json, &report)?;
            return Ok(report.passed);
        }
        Command::Diff(options) => {
            let report = options.run(&access)?;
            print(json, &report)?;
            return Ok(report.passed);
        }
        Command::Mcp {
            root,
            allow_blender,
            timeout,
            call,
        } => {
            let patience = Duration::from_secs(timeout);
            let mut access = Access::below(&root)?;
            if allow_blender {
                access = access.with_blender();
            }
            if call {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                meshcook::mcp::end_with_server();
                meshcook::mcp::call(&access, line.as_bytes(), std::io::stdout())?;
                return Ok(true);
            }
            let mut arguments = vec!["mcp".into(), "--call".into(), "--root".into(), root.into()];
            arguments.extend(["--timeout".into(), timeout.to_string().into()]);
            arguments.extend(allow_blender.then(|| "--allow-blender".into()));
            let helper = Helper {
                program: std::env::current_exe()?,
                arguments,
                patience,
            };
            meshcook::mcp::serve_apart(&helper, std::io::stdin().lock(), std::io::stdout())?;
        }
    }
    Ok(true)
}

fn print(json: bool, report: &(impl Serialize + Display)) -> Result<()> {
    let text = if json {
        serde_json::to_string_pretty(report)? + "\n"
    } else {
        report.to_string()
    };
    // A closed pipe, as in `meshcook inspect x | head`, is not an error.
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}
