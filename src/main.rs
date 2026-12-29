//! The command line.

use std::fmt::Display;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use meshcook::commands::{Access, Check, Convert, Diff, Inspect, MakeCollider, Merge, Optimize};
use meshcook::error::Result;
use serde::Serialize;

/// The allocator of musl has one lock for all threads.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Turn 3D models into game-ready glTF.
///
/// Reads glTF, FBX, OBJ, STL and PLY; writes glTF. Exit code 0 means done or
/// passed, 1 that a check failed, 2 an error.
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
    /// Convert a model to glTF without changing its content.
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
    /// Serve the commands to coding agents over the Model Context Protocol.
    Mcp {
        /// The only folder the server may read and write.
        #[arg(long, value_name = "DIR", default_value = ".")]
        root: PathBuf,
    },
}

fn main() -> ExitCode {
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
        Command::Mcp { root } => {
            let access = Access::below(&root)?;
            meshcook::mcp::serve(&access, std::io::stdin().lock(), std::io::stdout().lock())?;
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
