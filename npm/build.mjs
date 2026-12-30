// Writes the npm packages: node npm/build.mjs VERSION PROGRAMS OUTPUT
//
// PROGRAMS holds one folder per platform (linux-x64, win32-x64, ...) with the
// program and its LICENSES.txt inside. OUTPUT gets one package for each, and
// `meshcook`, which depends on all of them; npm installs the one that fits.
// The programs are published under a scope, because the registry takes a row of
// similar new names for spam.
import { chmodSync, copyFileSync, mkdirSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const [version, programs, output] = process.argv.slice(2);
if (!output || !/^\d+\.\d+\.\d+/.test(version)) {
  console.error("usage: node npm/build.mjs VERSION PROGRAMS OUTPUT");
  process.exit(2);
}
const scoped = (platform) => `@tavrin/meshcook-${platform}`;
const root = fileURLToPath(new URL("..", import.meta.url));
const about = {
  version,
  license: "MIT OR Apache-2.0",
  repository: { type: "git", url: "git+https://github.com/Tavrin/meshcook.git" },
};
const write = (folder, content) =>
  writeFileSync(join(folder, "package.json"), `${JSON.stringify(content, null, 2)}\n`);
const legal = (folder) => {
  for (const file of ["LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY.md"]) {
    copyFileSync(join(root, file), join(folder, file));
  }
};

const platforms = readdirSync(programs).sort();
for (const platform of platforms) {
  const [os, cpu] = platform.split("-");
  const file = os === "win32" ? "meshcook.exe" : "meshcook";
  const folder = join(output, `meshcook-${platform}`);
  mkdirSync(folder, { recursive: true });
  copyFileSync(join(programs, platform, file), join(folder, file));
  chmodSync(join(folder, file), 0o755);
  copyFileSync(join(programs, platform, "LICENSES.txt"), join(folder, "LICENSES.txt"));
  legal(folder);
  writeFileSync(
    join(folder, "README.md"),
    `The ${platform} program of [meshcook](https://www.npmjs.com/package/meshcook). Install that instead.\n`,
  );
  write(folder, {
    name: scoped(platform),
    description: `The ${platform} program of meshcook`,
    ...about,
    os: [os],
    cpu: [cpu],
    files: [file, "LICENSES.txt", "THIRD-PARTY.md", "LICENSE-MIT", "LICENSE-APACHE"],
  });
}

const main = join(output, "meshcook");
mkdirSync(main, { recursive: true });
copyFileSync(join(root, "npm/meshcook.js"), join(main, "meshcook.js"));
copyFileSync(join(root, "README.md"), join(main, "README.md"));
legal(main);
write(main, {
  name: "meshcook",
  description: "Turn FBX, OBJ, STL, PLY, USD, Blender and glTF models into game-ready glTF or USDZ. Command line and MCP server",
  ...about,
  keywords: ["gltf", "glb", "fbx", "usd", "usdz", "lod", "ktx2", "gamedev", "mcp", "3d"],
  bin: { meshcook: "meshcook.js" },
  files: ["meshcook.js", "THIRD-PARTY.md", "LICENSE-MIT", "LICENSE-APACHE"],
  engines: { node: ">=18" },
  optionalDependencies: Object.fromEntries(
    platforms.map((platform) => [scoped(platform), version]),
  ),
});
console.log(`${platforms.length + 1} packages in ${output}`);
