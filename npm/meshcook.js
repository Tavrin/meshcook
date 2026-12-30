#!/usr/bin/env node
// Runs the program from the package that npm installed for this platform.
"use strict";

const { spawnSync } = require("node:child_process");

const name = `@tavrin/meshcook-${process.platform}-${process.arch}`;
const file = process.platform === "win32" ? "meshcook.exe" : "meshcook";

let program;
try {
  program = require.resolve(`${name}/${file}`);
} catch {
  console.error(
    `meshcook: there is no program for ${process.platform} on ${process.arch}, or npm skipped ` +
      `the optional package ${name}.\n` +
      "Install it with optional dependencies, or build it with: cargo install meshcook",
  );
  process.exit(2);
}

const { status, signal, error } = spawnSync(program, process.argv.slice(2), { stdio: "inherit" });
if (error) {
  console.error(`meshcook: ${error.message}`);
  process.exit(2);
}
if (signal) {
  process.kill(process.pid, signal);
}
process.exit(status ?? 2);
