# simrun-core

The core of [simrun](https://matthiaskoenig.github.io/simrun) for web pages: the code of the service which validates, estimates and plans a workflow, compiled to WebAssembly from the Rust workspace of simrun (`crates/simrun-wasm`), with a typed wrapper, and the **browser backend**, which runs a workflow of WebAssembly units ([the unit ABI](https://matthiaskoenig.github.io/simrun/unit-abi/)) in web workers of the page and keeps its runs in the origin private file system (OPFS) with the layout and the files of the local service. The web app of simrun is built on it. The version is the version of simrun.

```bash
npm install simrun-core
```

## The core

```js
import { createCore } from "simrun-core";

// the manifests of the task types, e.g. GET /task-types/manifests of a service
const manifests = await (await fetch("/task-types/manifests", { headers })).json();
const core = await createCore(manifests); // loads simrun_wasm_bg.wasm once, from beside the module
const result = core.validateYaml(await (await fetch("squares.yaml")).text());
// { ok: true, errors: [] }, as `simrun validate`
```

`createCore(manifests)` gives the `Core` of those task types: `validate(workflow)` (the answer of `POST /validate`), `validateYaml(text)`, `estimate(request, context)` (`POST /estimate` with the context of `POST /estimate/context`), `workflowYaml(workflow)` (`POST /workflows/yaml`), `planText(request)` (the plan of a task) and `browserTasks(request)` (which implementation of each task runs in the browser). `loadModule(source?)` loads the module from another place, `loadModuleSync(bytes)` instantiates it at once (node, tests). The types of the API of the service (`Workflow`, `RunRecord`, `ValidationResult`, ..., and `components` and `paths` of its OpenAPI document) are exported as types.

## The browser backend

```js
import { BrowserBackend, createUnitWorker, MemoryStore, OpfsStore, services } from "simrun-core/browser";
import { createCore, pythonJson } from "simrun-core";

const store = (await OpfsStore.open()) ?? new MemoryStore();
const backend = new BrowserBackend({
  store,
  storeSpec: store.kind === "opfs" ? { kind: "opfs", root: "simrun" } : { kind: "page" },
  core: () => createCore(manifests),
  pythonJson,
  services, // the host services of the page, services.register("<name>/<version>", handler)
  natives: {}, // modules of native entries, e.g. { "demo.squares": () => bytes of simrun-core/demo_squares.wasm }
  fetchModule: async (type, module) => new Uint8Array(await (await fetch(`/task-types/${type}/modules/${module}`, { headers })).arrayBuffer()),
  createWorker: createUnitWorker,
  node: { cores: navigator.hardwareConcurrency, memoryGb: 16 },
  identity: () => null,
});
const run = await backend.submit(workflow);
backend.subscribe((event) => console.log(event, backend.record(run.id)?.state));
```

Every module of the backend is also an entry of its own (`simrun-core/browser/executor`, `.../store`, `.../plans`, `.../services`, `.../archive`, ...), so that a page loads the backend only when it runs a workflow. A unit which sleeps blocks its worker with `Atomics.wait` in a cross-origin isolated page (`Cross-Origin-Opener-Policy: same-origin`, `Cross-Origin-Embedder-Policy: require-corp`). `createUnitWorker` starts `unit.worker.js` from beside the module: a bundler (vite, webpack) emits it, and a page which serves the files of the package unbundled serves them from its own origin, since a browser starts no worker of a script of another origin. `inProcessWorker` (workers in the same thread) and `MemoryStore` run the backend in node. `demo_squares.wasm` is the example unit module, the native entry `demo.squares`.

The package is built from the repository of simrun, `frontend/packages/simrun-core`; see [the web app](https://matthiaskoenig.github.io/simrun/web-app/#the-package-simrun-core) and [development](https://matthiaskoenig.github.io/simrun/development/).
