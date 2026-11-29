// Builds the WebAssembly modules of the package simrun-core into src/pkg, which
// is gitignored, bundled by vite into the dist/ of the web app and copied into
// the dist/ of the package by scripts/build.mjs: simrun-wasm of the Rust workspace
// (crates/simrun-wasm) with its bindings for the browser (`wasm-bindgen
// --target web`), and the example unit module (crates/simrun-unit-example,
// `wasm32-wasip1`), the native entry `demo.squares` of the browser backend,
// which the page fetches only when a run needs it. `npm run dev`, `build`,
// `test` and `typecheck` of the web app run it first; cargo builds only what
// changed, into CARGO_TARGET_DIR or the target/ of the workspace.
//
// It needs the toolchain of rust-toolchain.toml and the wasm-bindgen CLI of the
// version of Cargo.lock:
//
//   cargo install wasm-bindgen-cli --version <the version of Cargo.lock> --locked
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, readFileSync, statSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const out = fileURLToPath(new URL("../src/pkg", import.meta.url));
const target = process.env.CARGO_TARGET_DIR ? resolve(root, process.env.CARGO_TARGET_DIR) : `${root}target`;
const wasm = `${target}/wasm32-unknown-unknown/wasm/simrun_wasm.wasm`;
const unit = `${target}/wasm32-wasip1/unit/simrun_unit_example.wasm`;
// the modules of the browser, the core after the name section is removed; a
// change which grows one past its budget is a decision, not an accident
const BUDGET_BYTES = 1_250_000;
const UNIT_BUDGET_BYTES = 450_000;

function fail(message) {
  console.error(`npm run wasm: ${message}`);
  process.exit(1);
}

function run(command, args) {
  try {
    return execFileSync(command, args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  } catch (error) {
    if (error.code === "ENOENT") fail(`${command} is not installed, see frontend/packages/simrun-core/scripts/wasm.mjs`);
    fail(`${command} ${args.join(" ")} failed`);
  }
}

const lock = readFileSync(`${root}Cargo.lock`, "utf8");
const pinned = /\[\[package\]\]\nname = "wasm-bindgen"\nversion = "([^"]+)"/.exec(lock)?.[1];
if (!pinned) fail("Cargo.lock has no wasm-bindgen");
const installed = run("wasm-bindgen", ["--version"]).trim().split(" ")[1];
if (installed !== pinned) {
  fail(`wasm-bindgen ${installed} is installed, Cargo.lock has ${pinned}: cargo install wasm-bindgen-cli --version ${pinned} --locked`);
}

run("cargo", ["build", "--locked", "--quiet", "--target", "wasm32-unknown-unknown", "--profile", "wasm", "-p", "simrun-wasm"]);
run("cargo", ["build", "--locked", "--quiet", "--target", "wasm32-wasip1", "--profile", "unit", "-p", "simrun-unit-example"]);
mkdirSync(out, { recursive: true });
run("wasm-bindgen", ["--target", "web", "--remove-name-section", "--remove-producers-section", "--out-dir", out, wasm]);
copyFileSync(unit, `${out}/demo_squares.wasm`);

const kb = (n) => `${Math.round(n / 1024)} KiB`;
function check(name, budget) {
  const module = `${out}/${name}`;
  const bytes = statSync(module).size;
  const gzipped = gzipSync(readFileSync(module), { level: 9 }).length;
  console.log(`${name}: ${kb(bytes)}, ${kb(gzipped)} gzipped`);
  if (bytes > budget) fail(`${name} has ${bytes} bytes, more than the budget of ${budget}`);
}
check("simrun_wasm_bg.wasm", BUDGET_BYTES);
check("demo_squares.wasm", UNIT_BUDGET_BYTES);
