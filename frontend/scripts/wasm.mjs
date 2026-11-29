// Builds the WebAssembly module of the web app: simrun-wasm of the Rust
// workspace (crates/simrun-wasm), its bindings for the browser
// (`wasm-bindgen --target web`) into src/wasm/pkg, which is gitignored and
// bundled by vite into dist/. `npm run dev`, `build`, `test` and `typecheck`
// run it first; cargo builds only what changed.
//
// It needs the toolchain of rust-toolchain.toml and the wasm-bindgen CLI of the
// version of Cargo.lock:
//
//   cargo install wasm-bindgen-cli --version <the version of Cargo.lock> --locked
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const root = fileURLToPath(new URL("../..", import.meta.url));
const out = fileURLToPath(new URL("../src/wasm/pkg", import.meta.url));
const wasm = `${root}target/wasm32-unknown-unknown/wasm/simrun_wasm.wasm`;
// the module of the browser, after the name section is removed; a change which
// grows it past the budget is a decision, not an accident
const BUDGET_BYTES = 1_250_000;

function fail(message) {
  console.error(`npm run wasm: ${message}`);
  process.exit(1);
}

function run(command, args) {
  try {
    return execFileSync(command, args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  } catch (error) {
    if (error.code === "ENOENT") fail(`${command} is not installed, see frontend/scripts/wasm.mjs`);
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
mkdirSync(out, { recursive: true });
run("wasm-bindgen", ["--target", "web", "--remove-name-section", "--remove-producers-section", "--out-dir", out, wasm]);

const module = `${out}/simrun_wasm_bg.wasm`;
const bytes = statSync(module).size;
const gzipped = gzipSync(readFileSync(module), { level: 9 }).length;
const kb = (n) => `${Math.round(n / 1024)} KiB`;
console.log(`simrun_wasm_bg.wasm: ${kb(bytes)}, ${kb(gzipped)} gzipped`);
if (bytes > BUDGET_BYTES) fail(`the module has ${bytes} bytes, more than the budget of ${BUDGET_BYTES}`);
