// The parity of the WebAssembly module with the python implementation: the
// goldens of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`) (crates/simrun-core/tests/data/parity)
// through the bindings of `wasm-bindgen --target web` which the web app bundles
// (`npm run wasm` in frontend/ writes them), with the texts of the bodies as the
// service reads them. Run after the build, see "Rust workspace" in
// docs/development.md:
//
//   node crates/simrun-wasm/tests/parity.mjs frontend/packages/simrun-core/src/pkg
import { readFileSync, readdirSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";

const bindings = resolve(process.argv[2] ?? "frontend/packages/simrun-core/src/pkg");
const { initSync, Simrun } = await import(pathToFileURL(join(bindings, "simrun_wasm.js")).href);
initSync({ module: readFileSync(join(bindings, "simrun_wasm_bg.wasm")) });
const data = new URL("../../simrun-core/tests/data/", import.meta.url).pathname;
const read = (path) => JSON.parse(readFileSync(join(data, path), "utf8"));

// the typed encoding of the goldens as JSON text, a float with its point; null
// for a value JSON cannot hold (a key which is no string, a timestamp, nan)
function text(value) {
  if (value === null || typeof value === "boolean" || typeof value === "string") {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    const items = value.map(text);
    return items.includes(null) ? null : `[${items.join(",")}]`;
  }
  if ("int" in value) return value.int;
  if ("float" in value) return /^-?[0-9]/.test(value.float) ? value.float : null;
  if ("timestamp" in value) return null;
  const pairs = value.map.map(([k, v]) => (typeof k === "string" ? [JSON.stringify(k), text(v)] : null));
  if (pairs.includes(null) || pairs.some(([, v]) => v === null)) return null;
  return `{${pairs.map(([k, v]) => `${k}:${v}`).join(",")}}`;
}

const manifests = readdirSync(join(data, "manifests/sbmlsim"))
  .sort()
  .map((f) => read(join("manifests/sbmlsim", f)));
const builtin = new Simrun("[]");
const withSbmlsim = new Simrun(JSON.stringify(manifests));
const failures = [];
let total = 0;

for (const [file, simrun] of [["workflows-builtin.json", builtin], ["workflows-sbmlsim.json", withSbmlsim]]) {
  for (const c of read(join("parity", file))) {
    const body = text(c.data);
    if (body === null || c.validate.crash) continue;
    total += 1;
    const got = simrun.validate(body);
    if (got !== JSON.stringify(c.validate)) failures.push(`${file} ${c.name}: ${got} != ${JSON.stringify(c.validate)}`);
  }
}

for (const c of read("parity/yaml.json")) {
  if (c.error) continue;
  total += 1;
  try {
    builtin.validateYaml(c.text);
  } catch (error) {
    failures.push(`yaml ${c.name}: ${error.message}`);
  }
}

const number = (v) => (v !== null && typeof v === "object" && ("int" in v || "float" in v) ? Number(v.int ?? v.float) : v);
function same(a, b) {
  if (typeof a === "number" || typeof b === "number") return Number(a) === number(b);
  if (Array.isArray(b)) return b.every((x, i) => same(a[i], x));
  if (b !== null && typeof b === "object" && "map" in b) return b.map.every(([k, v]) => same(a[k], v));
  return a === b;
}

for (const c of read("parity/planner.json")) {
  total += 1;
  const settings = c.type.name === "command" ? c.settings : {};
  const request = {
    task: { id: "t", type: c.type.name === "command" ? "command" : c.type.splittable ? "demo.squares" : "command", settings },
    resources: c.resources,
    nodes: c.nodes.map((n) => ({ ...n, allocatable_cores: n.cores, allocatable_memory_gb: n.memory_gb })),
    mode: c.mode,
    priority: c.priority,
    units: c.units,
    pod_start_s: c.pod_start_s,
  };
  // the module knows the builtin types only: the cases of a split type plan
  // as demo.squares, whose settings need `n`, the others are checked natively
  if (c.type.name !== "command" && !c.type.splittable) continue;
  if (c.type.splittable) request.task.settings = { n: 1 };
  try {
    const got = JSON.parse(builtin.plan(JSON.stringify(request)));
    if (!c.plan) failures.push(`planner ${c.name}: planned, python refused it`);
    else if (!same(got.plan, { map: c.plan.map.map(([k, v]) => [k, k === "task_id" ? "t" : v]) })) failures.push(`planner ${c.name}: ${JSON.stringify(got.plan)}`);
  } catch (error) {
    if (!c.crash && error.message !== c.error) failures.push(`planner ${c.name}: ${error.message} != ${c.error}`);
  }
}

for (const c of read("parity/workflow-yaml.json")) {
  total += 1;
  let got = null;
  try {
    got = builtin.workflowYaml(c.body);
  } catch {
    // a refusal, which the golden has as null
  }
  if (got !== c.yaml) failures.push(`workflow yaml ${c.name}: ${JSON.stringify(got)} != ${JSON.stringify(c.yaml)}`);
}

const estimates = read("parity/estimate.json");
const service = new Simrun(JSON.stringify(estimates.manifests));
for (const c of estimates.cases) {
  total += 1;
  const got = JSON.parse(service.estimate(JSON.stringify(c.request), JSON.stringify(estimates.contexts[c.context])));
  const expected = c.status === 200 ? { estimate: c.answer } : { refused: { status: c.status, detail: c.answer.detail } };
  if (!isDeepStrictEqual(got, expected)) failures.push(`estimate ${c.name}: ${JSON.stringify(got)} != ${JSON.stringify(expected)}`);
}

if (failures.length) {
  console.error(`${failures.length} of ${total} cases differ:\n${failures.slice(0, 40).join("\n")}`);
  process.exit(1);
}
console.log(`${total} cases of the goldens agree in the WebAssembly module`);
