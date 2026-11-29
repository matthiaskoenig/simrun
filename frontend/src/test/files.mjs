// Files of the repository which the tests read in node: the modules of
// `npm run wasm` (the core and the example unit module) and the goldens of the parity tests of the Rust workspace,
// which the python implementation writes (`scripts/rust_parity.py`). Vitest
// runs in frontend/, the root of the vite project.
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(process.cwd(), "..");

export const moduleBytes = () => readFileSync(resolve(root, "frontend/src/wasm/pkg/simrun_wasm_bg.wasm"));

export const unitModuleBytes = () => readFileSync(resolve(root, "frontend/src/wasm/pkg/demo_squares.wasm"));

export const golden = (name) => JSON.parse(readFileSync(resolve(root, "crates/simrun-core/tests/data/parity", name), "utf8"));
