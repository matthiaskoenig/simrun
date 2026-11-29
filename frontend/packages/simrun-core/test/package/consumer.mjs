// A project of its own which installed the tarball of the package: it imports
// the package as a page would, validates a workflow file with the core and
// runs demo.squares with the browser backend, in node (a store in memory,
// workers in this thread). `node consumer.mjs <workflow.yaml> <estimate.json>`,
// the manifests of the task types from the golden of the parity tests.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createCore, loadModuleSync, MAX_INSTANCE_GB, pythonJson } from "simrun-core";
import { BrowserBackend, inProcessWorker, MemoryStore, Services } from "simrun-core/browser";

const [workflowFile, goldenFile] = process.argv.slice(2);
const packaged = (specifier) => readFileSync(new URL(import.meta.resolve(specifier)));

loadModuleSync(packaged("simrun-core/simrun_wasm_bg.wasm"));
const core = await createCore(JSON.parse(readFileSync(goldenFile, "utf8")).manifests);

const valid = core.validateYaml(readFileSync(workflowFile, "utf8"));
assert.deepEqual(valid, { ok: true, errors: [] }, `${workflowFile}: ${JSON.stringify(valid)}`);
const refused = core.validateYaml("name: w\ntasks:\n  - id: a\n    type: no.such-type\n");
assert.equal(refused.ok, false);
assert.match(JSON.stringify(refused.errors), /no\.such-type/);
assert.equal(MAX_INSTANCE_GB, 4);
console.log(`${workflowFile}: valid`);

const backend = new BrowserBackend({
  store: new MemoryStore(),
  storeSpec: { kind: "page" },
  core: async () => core,
  pythonJson,
  services: new Services(),
  natives: { "demo.squares": async () => packaged("simrun-core/demo_squares.wasm") },
  fetchModule: async (type) => {
    throw new Error(`no module of ${type}`);
  },
  createWorker: inProcessWorker,
  node: { cores: 2, memoryGb: 4 },
  identity: () => null,
});
const record = await backend.submit({ name: "squares", split: "fastest", tasks: [{ id: "squares", type: "demo.squares", settings: { n: 12 } }] });
await new Promise((resolve) => {
  const check = () => {
    if (["succeeded", "failed", "cancelled"].includes(backend.record(record.id)?.state)) resolve();
  };
  backend.subscribe(check);
  check();
});
const run = backend.record(record.id);
assert.equal(run.state, "succeeded", run.message ?? "");
const summary = new TextDecoder().decode(await backend.outputFile(record.id, "squares", "summary.json"));
assert.equal(summary, '{"sum": 506, "n": 12}');
console.log(`demo.squares in the browser backend: ${summary}`);
backend.close();
