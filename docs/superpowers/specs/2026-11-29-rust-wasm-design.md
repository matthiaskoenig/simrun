# simrun in Rust and WebAssembly: design

Status: phases 1 and 2 implemented (`crates/simrun-core`, `crates/simrun-wasm`, the Editor of the web app on the module), the later phases are planned in `docs/superpowers/plans/2026-11-29-rust-wasm.md`. Date: 2026-11-29.

## Decisions of the maintainer

These are binding and the rest of the design follows from them:

1. **Everything in Rust**: the command line, the service (the HTTP API, today FastAPI), the Argo/Kueue/Kubernetes backend (kube-rs), the local backend, the harness of the pods (`simrun-worker`, `simrun-merge`, `simrun-exec`) and the MCP server. `pip install simrun` keeps working (a maturin wheel of binaries), cargo and npm where they fit.
2. **WebAssembly** for the planner and the validation in the web app (the same code as the service), for task units, and for the whole client in the browser. One workflow runs on several execution backends: the **browser** (wasm, web workers), **local** (native, rayon and processes) and the **cluster** (Argo and Kueue pods). A task type declares which implementations it has (a wasm module, native code, a command) and the backend picks one.
3. **Task types are manifests**: data (JSON or TOML) with the schema of the settings, the ports, the resource hints, whether it splits into units, and its implementations, whose plan, units and merge are commands (sbmlsim has `python -m sbmlsim.run plan|unit|merge`) or wasm or native entry points. Any language can provide a task type; sbmlsim ships its manifests.

The user's words for 2: "This should run efficiently in the browser, similar to local compute (with rust/rayon) and on a cluster. I.e. different ways of executing the same workflows depending on the registered backend."

## Goals and constraints

- The python implementation keeps working and is replaced component by component; each replacement is gated by parity tests against the python implementation on the same inputs.
- Existing stores stay readable: `runs/<id>/run.json`, the task directories, the ledger, the SQLite files of the index and of the resources. No migration step for a user.
- The HTTP API stays the API of `frontend/src/api/openapi.json`, so the Vue web app keeps working unchanged while its planner, validation and client move to wasm.
- The result of a split task does not depend on the number of pods, processes, threads or web workers, as today.
- sbmlsim's analyses are not reimplemented here: sbmlsim-core implements their units against the unit ABI of this design.
- Quality, simplicity, robustness and long term maintainability over development cost.

## Architecture

```
                       +--------------------------------------------+
                       |                simrun-core                 |   no I/O, no threads,
                       |  value . yaml . schema . workflow .        |   wasm32 and native
                       |  manifest . validate . planner .           |
                       |  resources (resolve) . ledger (state) .    |
                       |  store (layout, records) . abi (messages)  |
                       +--------------------------------------------+
                          ^             ^              ^           ^
        +-----------------+--+   +------+------+  +----+-------+   |
        |   simrun-exec      |   | simrun-     |  | simrun-wasm|   |
        |  executors: native |   | service     |  | wasm-bindgen   |
        |  (rayon), wasm     |   | axum HTTP,  |  | for the web    |
        |  (wasmtime),       |   | controller, |  | app: validate, |
        |  command, serve,   |   | index, auth,|  | plan, client,  |
        |  python (bridge);  |   | edits, SSE  |  | browser backend|
        |  ledger on a fs;   |   +------+------+  +----------------+
        |  the harness bins  |          |
        +--------+-----------+   +------+-------------------+
                 ^               |  backends:               |
                 |               |  simrun-backend-local    |
                 +---------------+  simrun-backend-argo     |
                                 |  (kube-rs, Kueue, Argo)  |
                                 +--------------------------+
        simrun-client (HTTP client, snapshots, plan before submit)
           ^                ^
     simrun-cli         simrun-mcp            (the binaries of the wheel)
```

### Crates

| crate | content | targets |
| --- | --- | --- |
| `simrun-core` | the model of a workflow and its validation, YAML 1.1 as PyYAML reads it, the settings schema validator with pydantic's semantics, manifests and the registry, the planner, the pure part of the resources (`resolve` over observations, `resource_key`), the state machine of the ledger, the layout of the store and the records (`RunRecord`, `TaskPlan`), the messages of the unit ABI. No I/O, no threads, no clock. | native, `wasm32-unknown-unknown` |
| `simrun-exec` | the executors of the implementations of a task type (native, wasm via wasmtime, command, serve, python bridge), the ledger on a filesystem (one rename per transition, as `ledger.py`), the harness of the pods (`simrun-worker`, `simrun-merge`, `simrun-exec`), cgroup v2 limits and memory sampling. | native (linux) |
| `simrun-backend-local` | the backend of `simrun serve --local`: the tasks of a run on this machine, cores shared across runs, the coordinator merges, `--docker` for `command` tasks, pid files and orphans. | native |
| `simrun-backend-argo` | Argo workflows of a run (the manifests Hera writes today), Kueue, node capacity, reservations, BuildKit jobs, the watch of the workflows. kube-rs. | native |
| `simrun-service` | the HTTP API (axum, utoipa for `openapi.json`), auth and identities, the stateless controller, the index (SQLite, rebuilt from the store), logs, compare, cleanup, the edit sessions, the event streams, the web app at `/ui/`. | native |
| `simrun-client` | the client of the API, snapshots of working trees, the environment lock (`uv lock` as a subprocess), the plan of a task before its submission, the local service (`.simrun/`). | native; the HTTP part also wasm |
| `simrun-cli` | the binary `simrun` (clap) and the harness binaries. | native |
| `simrun-mcp` | the MCP server on stdio (`rmcp`). | native |
| `simrun-wasm` | `simrun-core` and the browser client and backend for the web app: wasm-bindgen, JSON text across the boundary, the browser executor of wasm units in web workers. | `wasm32-unknown-unknown` |

Phase 1 adds `simrun-core` and `simrun-wasm`; the others come with their phases. A crate depends only downwards in the picture; `simrun-core` depends on no crate of the workspace.

## Task types as manifests

A manifest of the format `simrun.task-type/1` (implemented in `crates/simrun-core/src/manifest.rs`):

```json
{
  "format": "simrun.task-type/1",
  "name": "sbmlsim.fit",
  "description": "A fit of the parameters of a project",
  "settings": { "...": "the JSON Schema of the settings" },
  "inputs": [],
  "outputs": ["out"],
  "hint": {"memory_base_gb": 0.5, "memory_per_worker_gb": 1.0, "scratch_gb": 0.0, "gpus": 0},
  "checkpoints": true,
  "uses_cores": true,
  "cost_setting": "subset",
  "image": null,
  "pod": "harness",
  "splittable": true,
  "implementations": [
    {"kind": "command",
     "plan": ["python", "-m", "sbmlsim.run", "plan", "fit", "{settings}"],
     "count_units": {"setting": "units"},
     "unit": ["python", "-m", "sbmlsim.run", "unit", "fit", "{settings}", "{index}", "--out", "{out}/out", "--input={input}"],
     "merge": ["python", "-m", "sbmlsim.run", "merge", "fit", "{settings}", "--out", "{out}/out", "--summary", "{out}/summary.json", "--input={input}"]},
    {"kind": "wasm", "module": "sbmlsim-fit.wasm", "sha256": "...", "abi": "simrun.unit/1", "ops": ["plan", "count_units", "unit", "merge"]},
    {"kind": "python", "plan": "sbmlsim.simrun:fit_plan", "count_units": "sbmlsim.simrun:fit_count_units", "unit": "sbmlsim.simrun:fit_compute_unit", "merge": "sbmlsim.simrun:fit_merge"}
  ]
}
```

- **`settings`** is the JSON Schema of the settings as pydantic writes it for a model (`model_json_schema()`, draft 2020-12). It is validated with the semantics of pydantic's lax mode and its messages (see [Validation](#validation)). A TOML manifest names a JSON file of the schema (`settings = "fit.schema.json"`), since TOML has no `null`.
- **`pod`**: `harness`, the pod runs simrun's harness and is sized by the hint and the learned resources; `settings`, the settings name the image, the argv and the resources (`cores`, `memory_gb`, `gpus`, `scratch_gb`), the task runs without the harness and has no implementation: the type `command`, which is a manifest like every other type.
- **`splittable`**: a split task runs `count_units`, then `unit` per index, then `merge`; any other task runs `run`.
- **`implementations`**, in the order of preference of the author. Every implementation provides some of the operations `plan`, `count_units`, `setup` (once per process or instance), `unit`, `merge`, `run`. The kinds:
  - `command`: argv templates per operation with `{settings}` (the file of the settings), `{out}`, `{index}`, `{scratch}` and a part with `{input}` repeated per input port, sorted by port, as `<port>=<path>` (today's rules of `podspec.py`), and `image` (the environment image of the run without). `count_units` may be `{"setting": "<name>"}` (a field of the planned settings, sbmlsim's `units`) or an argv whose output is the number. `serve` (an argv) is a process which speaks the unit protocol on its standard input and output, one JSON message per line: a long lived worker which pays its start (the import of sbmlsim takes seconds) once instead of per unit; a backend prefers it over the argv of `unit`.
  - `wasm`: a module of the unit ABI `simrun.unit/1`, its `sha256` checked before it is instantiated, its `ops`.
  - `native`: Rust compiled into simrun, by the name of its entry (`demo.squares`), also into `simrun-wasm`, so a native entry runs in the browser as well.
  - `python`: `module:function` references run by the python harness (`simrun-worker` of today). The bridge of the python plugins during the transition, retired with the python implementation.
- A manifest is checked when it is read: the format, the schema of the subset, the cost setting is a setting, a `settings` pod has the four resource settings and no implementation, a `harness` pod has an implementation which runs it (`unit` and `merge`, or `run`), an implementation which computes units counts them, a wasm module has the ABI of this version.
- **`/task-types`** answers the view of a manifest (`Manifest::view`), field for field the `TaskTypeView` of today, so the palette of the Editor is unchanged.

**Discovery.** A registry is the built-in types (`command`, `demo.squares`, embedded) and the manifests found in, in this order and without duplicates of a name:

1. the directories of `SIMRUN_TASK_TYPES` (a path list),
2. `<prefix>/share/simrun/task-types/*.{json,toml}` of the environment, where a wheel installs its manifests as data files (as jupyter finds its kernels), so `pip install sbmlsim` registers sbmlsim's types without any code of simrun importing sbmlsim,
3. during the transition, the python entry points `simrun.task_types`, through `python -m simrun.manifest` (`src/simrun/manifest.py`, which writes the manifest of a python `TaskType`).

The service holds the registry of its environment and serves the manifests (`GET /task-types/manifests`, a new route) to the web app, which validates and plans with them in wasm. A wasm module of a manifest is fetched by the browser from the service (`GET /task-types/{name}/modules/{file}`) or from the URL of `module`.

**sbmlsim** ships its 13 manifests in its wheel (`share/simrun/task-types/sbmlsim.*.json`), with the implementation `command` of its command line and, while simrun's python harness exists, `python`. `crates/simrun-core/tests/data/manifests/sbmlsim/` holds the manifests as sbmlsim will ship them, written from its python types by `scripts/rust_parity.py`; the module `sbmlsim/simrun.py` and its dependency on simrun go once the manifests ship. sbmlsim-core adds `wasm` implementations for the kinds it computes (simulate, scan, sensitivity, uncertainty, fit, identifiability) when it implements the unit ABI.

## The unit ABI `simrun.unit/1`

One protocol, three carriers: a WebAssembly module, a process (`serve`) and native Rust (a trait). The messages are JSON.

**Request** `{"op": ..., "settings": {...}, "index": 7, "paths": {"out": "/out", "inputs": {"fit": "/inputs/fit"}, "scratch": "/scratch", "task": "/task"}}`, with `op` one of

| op | result | when |
| --- | --- | --- |
| `describe` | `{"abi": "simrun.unit/1", "ops": [...], "name": "..."}` | once, when the implementation is loaded |
| `plan` | the planned settings | before a submission (the client), seeds, ids and `units` set |
| `count_units` | the number of units | at the submission and in the coordinator |
| `setup` | `null` | once per process or instance, before its first unit |
| `unit` | `null` | per index, the outputs written into `out` |
| `merge` | the summary of the task, or `null` | once all units are done |
| `run` | the summary of the task, or `null` | a task which is not split |

**Response** `{"ok": <result>}` or `{"error": {"kind": "settings" | "failed" | "unsupported", "message": "..."}}`. The host writes a summary into `out/summary.json`, which `compare` reads, as today.

**WebAssembly carrier.** A core module for `wasm32-wasip1` built as a reactor, which exports

```
memory
simrun_abi() -> i32                                  ; 1
simrun_alloc(len: i32) -> i32                        ; a buffer of the module for a request
simrun_free(ptr: i32, len: i32)
simrun_call(ptr: i32, len: i32) -> i64               ; the response, (ptr << 32) | len, freed by the host
```

and imports WASI preview 1 only, plus optionally `simrun.progress(ptr: i32, len: i32)` (a JSON line of progress, which every host provides). The host preopens `/out` (read and write), `/inputs/<port>` (read only), `/scratch` (read and write, per instance) and `/task` (read and write); no environment, no sockets. One instance is one "process": `setup` once, then units one after the other; parallelism is several instances (rayon threads natively, web workers in a browser, processes of pods on the cluster). The memory of an instance is capped at the memory per worker of the plan (`maximum` of the memory, 4 GiB at most for wasm32; memory64 when a unit needs more).

Reasons for a JSON reactor over the component model (WIT): it runs in every browser without a transpile step (jco), in wasmtime and in node with the same few lines of glue, any language with a `wasm32-wasip1` target produces it, and it matches the style of the ABI of sbmlsim-core's model modules. A later `simrun.unit/2` can be a component once WASI 0.3 components run in browsers.

**Process carrier (`serve`).** The same messages, one per line on standard input and output, standard error for logs. The host starts the process with the paths of the task as real directories, sends `describe`, `setup`, then units.

**Native carrier.** A trait in `simrun-exec` (and `simrun-wasm`):

```rust
pub trait Units: Send + Sync {
    fn describe(&self) -> Describe;
    fn plan(&self, settings: Value) -> Result<Value, UnitError>;
    fn count_units(&self, settings: &Value) -> Result<u64, UnitError>;
    fn setup(&self, settings: &Value, fs: &dyn TaskFs) -> Result<(), UnitError>;
    fn unit(&self, settings: &Value, index: u64, fs: &dyn TaskFs) -> Result<(), UnitError>;
    fn merge(&self, settings: &Value, fs: &dyn TaskFs) -> Result<Option<Value>, UnitError>;
    fn run(&self, settings: &Value, fs: &dyn TaskFs) -> Result<Option<Value>, UnitError>;
}
```

`TaskFs` is the filesystem of a task (the directories natively, an in-memory or OPFS store in a browser), the same one the WASI host of the browser serves the modules from.

**Rules of a unit**, unchanged from `simrun.plugins.TaskType`: a unit may run more than once (an evicted worker, a restarted incarnation), so its outputs depend on the settings and the index only and are written atomically (a temporary file, then a rename); a merge reads the units by index. That is what makes the result independent of the split.

## One workflow, several backends

A backend is registered with the service (the cluster service has `argo`, the local service `local`) or with the client (`browser` in the web app). A run runs on one backend, named by the submission (`--backend`) or by the default of the service. The plan, the validation and the resources are those of `simrun-core` on every backend; the difference is who runs the units:

| backend | runs a task | picks an implementation | parallelism | the store |
| --- | --- | --- | --- | --- |
| browser | in web workers of the page | native (compiled into the module), wasm | one instance per web worker, `navigator.hardwareConcurrency` | in the browser (OPFS), the layout of `runs/<id>/`; a run can be uploaded to a service |
| local | on this machine | native > wasm (wasmtime) > `serve` > command > python | rayon threads for native and wasm, processes for the others, cores shared across runs | `.simrun/` of the project |
| cluster | in pods of an Argo workflow admitted by Kueue | in the pod, as the local backend (the harness is the same code) | pods by the planner, processes or threads in a pod | the NFS store |

The ledger is one state machine in `simrun-core` (`pending`, `claimed`, `done`, heartbeats, stale claims released) with two stores: a directory with one rename per transition (local and cluster, as `ledger.py`) and memory (the browser). The coordinator merges (as today), so a split task has no merge pod.

A task whose type has no implementation for a backend is refused by the validation for that backend (`task 'report': sbmlsim.report has no implementation which runs in the browser`), before anything runs.

The planner plans pods for the cluster. The local and browser backends size by the same shape (processes, memory per worker) of a single node: the machine, or the browser with its cores and a memory budget.

## Validation

The validation is `simrun-core` in every place: the service, the client, the web app (wasm). It gives the same refusals with the same messages as the python implementation, which the parity tests check:

- **YAML** is YAML 1.1 as `yaml.safe_load` reads it (`yes`/`on` booleans, `017` octal, `1:30` sexagesimal, `1e3` a string, timestamps, merge keys), so an existing workflow file means what it meant. The syntax is parsed by `saphyr-parser`, the scalars resolved with PyYAML's resolvers.
- **A workflow** is validated against the JSON Schema of the python model `Workflow` (embedded, kept equal by a test), then its structure: unique ids, inputs `<task>.<port>` of known tasks, no cycle, with the messages of `workflow.py`. `/validate` answers the structure as pydantic reports the error of a model validator (`Value error, cycle among tasks: a, b`), `load_workflow` as `WorkflowError`.
- **Settings** are validated against the schema of their manifest with the semantics of pydantic's lax mode (`"3"` is an integer, `2.0` an integer, `"yes"` a boolean, a union tries its members strictly first), every error as pydantic reports it (`loc: msg`, the labels of the members of a union, `Extra inputs are not permitted`), plus `unknown setting`, the staging and the ports of `validate_workflow`. The schema is a subset of JSON Schema (the keywords pydantic writes for the types of a workflow); a manifest with another keyword is refused, so no constraint is dropped silently.
- What a pydantic validator checks beyond its schema (`field_validator`, `model_validator`, in sbmlsim the draws of a band, the version of a release, the report of an adopted fit) is not part of a manifest: the type checks it in its `plan`, which the client runs before a submission. sbmlsim moves those checks into its plan or into its schema (a `pattern` for the version).
- Not reproduced: the multi-line text of a pydantic `ValidationError` in the refusal of `load_workflow` (with its link to the docs of a pydantic version); the Rust refusal has the same lines `loc` and message.

## Store and records

The store keeps its layout (`runs/<id>/run.json`, `tasks/<task>/{settings.json, provenance.json, out/, units/, workers/, logs/, progress.jsonl}`, `snapshots/`, `edits/`). The records are serde structs with the field names, enums and defaults of the pydantic models (`RunRecord`, `RunState`, `TaskState`, `TaskPlan` as `dataclasses.asdict` writes it, `SourceProvenance`); a field the Rust code does not know is kept on a rewrite (a `#[serde(flatten)]` map of the rest), so a record written by a newer or older version loses nothing. Datetimes are written as pydantic writes them (ISO 8601, UTC). The SQLite index is rebuilt from the records at start (as today, no migration); the SQLite file of the resources keeps its table `observations` and its key text (`type\x1fmodel\x1fvariant`). Compatibility tests read every record the python tests and the smoke runs write, and round trip them.

No migration of `run.json` is needed; a format version (`"format": 1`) is not added, since the python implementation would ignore it and the Rust one reads the records without it.

## The HTTP API

The Rust service serves the routes of `frontend/src/api/openapi.json` (32 paths) with the same bodies, status codes and refusals (422 with the joined errors, 409, 404). Its OpenAPI document is generated (utoipa) and compared with the committed `openapi.json` after a normalization (key order, titles), so `schema.d.ts` of the web app stays valid. Recorded exchanges of the python service on the `FakeBackend` (requests and responses of the tests of `tests/service/`) are replayed against the Rust service in the contract tests. The event streams (`/events`, `/runs/{id}/events`, the edit sessions) keep their SSE events.

New routes for the browser: `GET /task-types/manifests` (the manifests of the registry), `POST /estimate/context` (what `/estimate` plans with besides the workflow for the sources of a submission: the priority of the caller, the nodes with their reservations, `pod_start_s`, whether the backend runs extra workers, the model and the last observations of every key of the model; it refuses sources without snapshots as a submission does) and the modules of wasm implementations. The web app then validates and plans in wasm while it edits, and the service stays the authority at the submission.

## The web app

1. Phase 2 (done): the Editor validates a draft in wasm on every change (no debounce, no request, offline), the estimate of the workflow (`simrun-core::estimate`, the answer of `/estimate`) is computed in the browser with the context of `/estimate/context` (asked again after 30 s or a change of the sources), `/validate` is called only at a save or a run and its answer replaces the browser's. A type whose units are counted by python (`count_units`) is estimated by the service; a python type names the setting of its units with `units_setting` (`demo.squares`: `n`), which its manifest writes as `count_units: {"setting": ...}`, so the browser counts them. The download of the YAML is written in the browser (`yaml::dump`, PyYAML's emitter with the representer of `simrun.workflow`, a literal block for a text of several lines, which no longer depends on the import of hera). The module is built by the frontend build (`npm run wasm`: cargo and `wasm-bindgen --target web` without the name section), loaded once, when the Editor opens, and kept under a budget of 1.25 MB (1.16 MB, 0.40 MB gzip).
2. Later: the client of the API (`src/api/`) moves to `simrun-wasm` (one client for the command line and the browser), and the browser backend runs workflows in the page.

## Packaging and release

- **Transition**: the python package `simrun` (hatchling) stays as it is and gains a dependency `simrun-bin`, a maturin wheel (`bindings = "bin"`) of the Rust binaries built from the workspace (`manylinux` x86_64 and aarch64, musl static binaries for the pods). A component switches from python to Rust when its parity is green; the python `simrun` console script dispatches the commands which exist in Rust to the binary and runs the others itself, so the command line moves command by command.
- **End**: `simrun` on PyPI is the maturin wheel itself (the binaries `simrun`, `simrun-mcp`, `simrun-worker`, `simrun-merge`, `simrun-exec`), the python code is removed, `pip install simrun` installs the binaries. The images of the environments get the harness from the wheel as today.
- **cargo**: the crates are published to crates.io once their API settles (`cargo install simrun`); until then `publish = false`, version `0.1.0` of the workspace, independent of the version of the python package.
- **npm**: `simrun-core` (the module of `simrun-wasm`, its bindings and the browser backend), used by the web app and by other web pages, as sbmlsim-core ships `sbmlsim-core`.
- The release workflow builds the wheels with maturin (as sbmlsim-core does), the npm package and the GitHub release from `release-notes/<version>.md`; the versions of the python package, the crates and the npm package move together once the python package is the maturin wheel.

## Tests

- **Unit tests** of every crate (`cargo test`), the behaviour of the python tests ported with the component: each python test of a component has its Rust counterpart before the component switches.
- **Parity tests** (phase 1 onwards): `scripts/rust_parity.py` runs the python implementation on a corpus and writes goldens; `cargo test` and the node test of the wasm module compare the Rust implementation with them; `tests/test_rust_parity.py` fails when a golden is out of date. Phase 1 covers YAML (76 texts), workflows (546 cases of `/validate` and `load_workflow`, 2 for sbmlsim), settings (3125 cases over the 15 task types: the errors of every case, the dump of the settings model of 243 valid ones) and the planner (334 cases: the cases of `tests/test_planner.py` and a seeded sweep of 300), and the views of `/task-types`; the node test runs 947 of these cases through the wasm module. Later phases add goldens of their component: the Argo manifests of a run (Hera's output against kube-rs's), the records, the ledger transitions and the outputs of the harness on the same units, the exchanges of the API.
- **End to end**: the smoke workflows (`tests/smoke/*.yaml`, the analyses of sbmlsim and pkdb_models) run through the Rust implementation locally and on the k3d cluster (`tests/cluster/`) with the same results as through the python one: the summaries and the outputs of every task compared, the split varied (1, 2 and 8 pods) for the result independent of the split.
- **Browser**: the web app's tests (vitest) with the module, and a Playwright run of `demo.squares` in the browser backend.
- **CI** stays fast: `rust` (fmt, clippy, tests) and `wasm` (build, bindings, node parity) are part of the required check `tests`; the cache of the builds is saved from `develop` only; the cluster job stays on pushes to develop, tags and the label `cluster`.

## Phases

| phase | content | exit criteria |
| --- | --- | --- |
| 1 core | the workspace, `simrun-core` (workflow, validation, YAML, settings schema, manifests, planner), `simrun-wasm`, the manifests of `command`, `demo.squares` and sbmlsim as data, the parity goldens, CI | the parity tests pass natively and in wasm; CI green (this round) |
| 2 web app on wasm | the Editor validates and estimates in wasm; `workflow_yaml` (PyYAML's emitter for the compact YAML), `resources::resolve` and `resource_key` in the core; `GET /task-types/manifests` in the python service | the Editor works offline for validation; parity of `workflow_yaml` and of the resources; the web app's tests green |
| 3 unit ABI and harness | `simrun-exec`: the ABI host for wasm (wasmtime), `serve`, command and native carriers, the python bridge, the ledger on a filesystem, `simrun-worker`/`simrun-merge`/`simrun-exec` in Rust, cgroup limits and reports; `demo.squares` native and as a wasm module; the ABI test kit for sbmlsim-core | the harness of the pods is the Rust one on the k3d cluster; the same outputs and reports as the python harness on the same ledgers; the smoke workflows green |
| 4 local backend | `simrun-backend-local` and the local service in Rust (`simrun serve --local`, `.simrun/`), the HTTP API in axum for the local service | `simrun submit --local` on the Rust service: the tests of `test_local.py` and `test_cli_local.py` ported and green; the store readable by both |
| 5 browser backend | the browser executor in `simrun-wasm` (web workers, OPFS store, in-memory ledger), runs in the web app, upload of a browser run to a service; sbmlsim-core's wasm units when they exist | `demo.squares` and a scan of sbmlsim-core run in the browser with the results of the local backend |
| 6 service and cluster | `simrun-service` (all routes, auth, controller, index, edits, events, logs, compare, cleanup), `simrun-backend-argo` (kube-rs: Argo workflows, Kueue, reservations, BuildKit), snapshots and environments | the contract tests of the API, the k3d tests and the smoke workflows on the Rust service; the web app unchanged against it |
| 7 client, CLI, MCP | `simrun-client`, `simrun-cli` (every command, `--json`, exit codes 0/1/2), `simrun-mcp`, `simrun edit` | the tests of `test_cli.py`, `test_client.py`, `test_mcp.py`, `test_edit.py` ported and green; agents use the Rust MCP server |
| 8 packaging and retirement | `simrun` is the maturin wheel, npm `simrun-core`, the release workflow, sbmlsim ships manifests and drops `sbmlsim/simrun.py`, the python implementation and the python bridge are removed, the goldens become fixtures of the Rust tests | `pip install simrun` installs the Rust binaries; a release published; no python in simrun |

## Decisions made in phase 1 (for confirmation)

1. **Settings are JSON Schema with pydantic's lax semantics.** The schema is what pydantic writes, the validator reproduces pydantic's coercions and messages; validators beyond the schema move into the plan of a type. Alternatives (strict JSON Schema validation with its own messages) would change every message of the Editor and refuse what is accepted today.
2. **YAML 1.1 as PyYAML reads it** for workflow files, not YAML 1.2, so that no existing file changes its meaning.
3. **The text of a pydantic `ValidationError` in `load_workflow` is not reproduced**; the lines `loc: msg` and every structural message are.
4. **Unit ABI as a WASI preview 1 reactor with JSON messages**, not the component model; `serve` as the process carrier of the same protocol.
5. **Manifest discovery** through `share/simrun/task-types/` of the environment and `SIMRUN_TASK_TYPES`, the python entry points bridged by `python -m simrun.manifest` during the transition.
6. **A run runs on one backend**; placing the tasks of one run on several backends is left out.
7. **Transitional packaging** through a dependency `simrun-bin` (maturin) of the python package, then `simrun` itself becomes the maturin wheel; npm package `simrun-core`.
8. **The `command` type is a manifest with `pod: settings`** rather than a special case by name.
9. **The design and the plan are committed** with `git add -f`, although `docs/superpowers/` is gitignored, since the maintainer asked for them in the pull request.
10. **The workspace version is `0.1.0`** and the crates are not published until phase 8.
