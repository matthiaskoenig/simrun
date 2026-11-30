// Checks a tarball of `npm pack` as another project uses it: installs it into
// a new project in a temporary directory, runs test/package/consumer.mjs there
// (the core validates examples/squares.yaml, the browser backend runs
// demo.squares in node) and compiles test/package/consumer.ts with tsc
// against the declarations of the package.
//
//   node scripts/check-package.mjs <simrun-core-X.Y.Z.tgz>
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const tarball = process.argv[2];
if (!tarball) {
  console.error("usage: node scripts/check-package.mjs <simrun-core-X.Y.Z.tgz>");
  process.exit(2);
}
const here = fileURLToPath(new URL("..", import.meta.url));
const root = resolve(here, "../../..");
const project = mkdtempSync(join(tmpdir(), "simrun-core-check-"));
const run = (command, args) => execFileSync(command, args, { cwd: project, stdio: "inherit" });
try {
  writeFileSync(join(project, "package.json"), JSON.stringify({ name: "simrun-core-check", private: true, type: "module" }));
  run("npm", ["install", "--no-audit", "--no-fund", "--ignore-scripts", resolve(tarball)]);
  for (const file of ["consumer.mjs", "consumer.ts"]) copyFileSync(join(here, "test/package", file), join(project, file));
  run(process.execPath, ["consumer.mjs", join(root, "examples/squares.yaml"), join(root, "crates/simrun-core/tests/data/goldens/estimate.json")]);
  const tsc = createRequire(import.meta.url).resolve("typescript/bin/tsc");
  // the declarations of the package are checked as well (no skipLibCheck)
  const compilerOptions = { noEmit: true, strict: true, target: "es2022", lib: ["es2023", "dom", "dom.iterable"], module: "esnext", moduleResolution: "bundler", types: [] };
  writeFileSync(join(project, "tsconfig.json"), JSON.stringify({ compilerOptions, files: ["consumer.ts"] }));
  run(process.execPath, [tsc, "-p", "tsconfig.json"]);
  console.log("the types of the package compile");
} finally {
  rmSync(project, { recursive: true, force: true });
}
