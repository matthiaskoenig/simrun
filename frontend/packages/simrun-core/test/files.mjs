// Files of the repository which the tests read in node: the modules of
// `npm run wasm` (the core and the example unit module) and the goldens of the parity tests of the Rust workspace,
// which the python implementation of simrun 0.5 wrote (its `scripts/rust_parity.py`), fixtures since. Vitest
// runs in frontend/, the root of the vite project (the `import.meta.url` of a
// module of a test in jsdom is no file).
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(process.cwd(), "..");
const pkg = resolve(root, "frontend/packages/simrun-core/src/pkg");

export const moduleBytes = () => readFileSync(resolve(pkg, "simrun_wasm_bg.wasm"));

export const unitModuleBytes = () => readFileSync(resolve(pkg, "demo_squares.wasm"));

export const golden = (name) => JSON.parse(readFileSync(resolve(root, "crates/simrun-core/tests/data/parity", name), "utf8"));
