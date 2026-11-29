// Builds the package into dist/, what `npm pack` and `npm publish` ship (it is
// their `prepack`): the WebAssembly modules (scripts/wasm.mjs, into src/pkg),
// the modules as JavaScript with their declarations (tsc, tsconfig.build.json),
// the modules and the bindings of src/pkg beside them, the generated types of
// the API (src/schema.d.ts) and the license of the repository.
import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL("..", import.meta.url));
const node = (args) => execFileSync(process.execPath, args, { cwd: here, stdio: "inherit" });

node(["scripts/wasm.mjs"]);
rmSync(`${here}dist`, { recursive: true, force: true });
node([createRequire(import.meta.url).resolve("typescript/bin/tsc"), "-p", "tsconfig.build.json"]);
cpSync(`${here}src/pkg`, `${here}dist/pkg`, { recursive: true, filter: (path) => !path.endsWith(".gitignore") });
copyFileSync(`${here}src/schema.d.ts`, `${here}dist/schema.d.ts`);
copyFileSync(`${here}../../../LICENSE`, `${here}LICENSE`);
for (const file of ["dist/index.js", "dist/browser/index.js", "dist/browser/unit.worker.js", "dist/pkg/simrun_wasm_bg.wasm", "dist/pkg/demo_squares.wasm", "LICENSE"]) {
  if (!existsSync(`${here}${file}`)) {
    console.error(`npm run build: ${file} is missing`);
    process.exit(1);
  }
}
