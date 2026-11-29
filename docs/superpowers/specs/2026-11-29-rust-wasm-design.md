# simrun in Rust and WebAssembly: design

Status: phases 1 and 2 implemented (`crates/simrun-core`, `crates/simrun-wasm`, the Editor of the web app on the module); phase 3 implemented (`crates/simrun-unit`, `crates/simrun-unit-example`, `crates/simrun-exec`) with the unit ABI `simrun.unit/1` **frozen** (see [The unit ABI](#the-unit-abi-simrununit1), the changes against the draft of phase 1 in [Changes of the ABI in phase 3](#changes-of-the-abi-in-phase-3)); phase 4 implemented (`crates/simrun-backend-local`, `crates/simrun-service`: the local backend and the local service in Rust, see [Decisions made in phase 4](#decisions-made-in-phase-4-for-confirmation)); 8.1 implemented, pulled forward (`crates/simrun-bin`, the wheel `simrun-bin`: the Rust harness and the Rust local service are the defaults, also in the pods of the cluster, see [Decisions made for the packaging](#decisions-made-for-the-packaging-81-for-confirmation)); phase 5 implemented but for 5.5 (the browser backend of the web app, `frontend/src/browser/`, see [Decisions made in phase 5](#decisions-made-in-phase-5-for-confirmation)); phase 7 implemented (`crates/simrun-client`, `crates/simrun-cli`, `crates/simrun-mcp`: the client, the command line and the MCP server in Rust, the defaults of the console scripts, and the protocol of the client and the plans of a submission in the web app from `simrun-wasm`, see [Decisions made in phase 7](#decisions-made-in-phase-7-for-confirmation)); phase 8 implemented but for 8.2 and 8.3 (simrun is the maturin wheel of its binaries with the python package of the plugins, the python implementation retired, the Rust service of a cluster the default, see [Decisions made in phase 8](#decisions-made-in-phase-8-for-confirmation)); the remaining tasks are planned in `docs/superpowers/plans/2026-11-29-rust-wasm.md`. Date: 2026-11-29.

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
| `simrun-unit` | the unit ABI: the messages, the native trait of an implementation (`Units`, `Instance`, `TaskFs` with a store of directories and one in memory) and, with the feature `guest`, the exports of a unit module (`export_units!`). Only serde. | native, `wasm32-wasip1`, `wasm32-unknown-unknown` |
| `simrun-unit-example` | `demo.squares` as a unit implementation: the native implementation of the harness and a `wasm32-wasip1` module, the template of a module and the example of the conformance kit. | native, `wasm32-wasip1` |
| `simrun-exec` | the executors of the implementations of a task type (native, wasm via wasmtime, command, serve, python bridge), the host services, the ledger on a filesystem (one rename per transition, as `ledger.py`), the harness of the pods (`simrun-worker`, `simrun-merge`, `simrun-exec`), cgroup v2 limits and memory sampling, the conformance kit `simrun-abi`. | native (linux) |
| `simrun-backend-local` | the backend of `simrun serve --local`: the tasks of a run on this machine, cores shared across runs, the coordinator merges, `--docker` for `command` tasks, pid files and orphans. | native |
| `simrun-backend-argo` | Argo workflows of a run (the manifests Hera writes today), Kueue, node capacity, reservations, BuildKit jobs, the watch of the workflows. kube-rs. | native |
| `simrun-service` | the HTTP API (axum, the routes and answers of `openapi.json`), auth and identities, the stateless controller, the index (SQLite, rebuilt from the store), logs, compare, cleanup, the edit sessions, the event streams, the web app at `/ui/`. | native |
| `simrun-client` | the client of the API, snapshots of working trees, the environment lock (`uv lock` as a subprocess), the plan of a task before its submission, the local service (`.simrun/`). | native; the HTTP part also wasm |
| `simrun-cli` | the binary `simrun` (clap) and the harness binaries. | native |
| `simrun-mcp` | the MCP server on stdio (`rmcp`). | native |
| `simrun-wasm` | `simrun-core` and the browser client and backend for the web app: wasm-bindgen, JSON text across the boundary, the browser executor of wasm units in web workers. | `wasm32-unknown-unknown` |

Phase 1 adds `simrun-core` and `simrun-wasm`, phase 3 `simrun-unit`, `simrun-unit-example` and `simrun-exec`; the others come with their phases. The messages of the ABI are in `simrun-unit` rather than in `simrun-core::abi` (the plan's task 3.1), so that a unit module depends on serde only and not on the YAML, schema and planner code of the core. A crate depends only downwards in the picture; `simrun-core` depends on no crate of the workspace.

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
    {"kind": "wasm", "module": "sbmlsim-fit.wasm", "sha256": "...", "abi": "simrun.unit/1", "ops": ["plan", "count_units", "unit", "merge"], "requires": ["sbmlsim.simulation/1"]},
    {"kind": "serve", "argv": ["python", "-m", "sbmlsim.run", "serve", "fit"], "ops": ["plan", "count_units", "setup", "unit", "merge"]},
    {"kind": "python", "plan": "sbmlsim.simrun:fit_plan", "count_units": "sbmlsim.simrun:fit_count_units", "unit": "sbmlsim.simrun:fit_compute_unit", "merge": "sbmlsim.simrun:fit_merge"}
  ]
}
```

- **`settings`** is the JSON Schema of the settings as pydantic writes it for a model (`model_json_schema()`, draft 2020-12). It is validated with the semantics of pydantic's lax mode and its messages (see [Validation](#validation)). A TOML manifest names a JSON file of the schema (`settings = "fit.schema.json"`), since TOML has no `null`.
- **`pod`**: `harness`, the pod runs simrun's harness and is sized by the hint and the learned resources; `settings`, the settings name the image, the argv and the resources (`cores`, `memory_gb`, `gpus`, `scratch_gb`), the task runs without the harness and has no implementation: the type `command`, which is a manifest like every other type.
- **`splittable`**: a split task runs `count_units`, then `unit` per index, then `merge`; any other task runs `run`.
- **`implementations`**, in the order of preference of the author. Every implementation provides some of the operations `plan`, `count_units`, `setup` (once per process or instance), `unit`, `merge`, `run`. The kinds:
  - `command`: argv templates per operation with `{settings}` (the file of the settings), `{out}`, `{index}`, `{scratch}` and a part with `{input}` repeated per input port, sorted by port, as `<port>=<path>` (today's rules of `podspec.py`), and `image` (the environment image of the run without). `count_units` may be `{"setting": "<name>"}` (a field of the planned settings, sbmlsim's `units`) or an argv whose output is the number.
  - `serve`: an `argv` of a process which speaks the unit protocol on its standard input and output, one JSON message per line, its `ops` and the services it `requires`: a long lived worker which pays its start (the import of sbmlsim takes seconds) once instead of per unit; a backend prefers it over the argv of `unit`. (A kind of its own since phase 3, see below.)
  - `wasm`: a module of the unit ABI `simrun.unit/1`, its `sha256` checked before it is instantiated, its `ops` and the host services it `requires` (`<name>/<version>`); a backend runs it only when it provides every one of them.
  - `native`: Rust compiled into simrun, by the name of its entry (`demo.squares`), also into `simrun-wasm`, so a native entry runs in the browser as well.
  - `python`: `module:function` references run by the python harness (`simrun-worker` of today). The bridge of the python plugins during the transition, retired with the python implementation.
- A manifest is checked when it is read: the format, the schema of the subset, the cost setting is a setting, a `settings` pod has the four resource settings and no implementation, a `harness` pod has an implementation which runs it (`unit` and `merge`, or `run`), an implementation which computes units counts them, a wasm module has the ABI of this version, a serve implementation has an argv, a required service is named `<name>/<version>`.
- **`/task-types`** answers the view of a manifest (`Manifest::view`), field for field the `TaskTypeView` of today, so the palette of the Editor is unchanged.

**Discovery.** A registry is the built-in types (`command`, `demo.squares`, embedded) and the manifests found in, in this order and without duplicates of a name:

1. the directories of `SIMRUN_TASK_TYPES` (a path list),
2. `<prefix>/share/simrun/task-types/*.{json,toml}` of the environment, where a wheel installs its manifests as data files (as jupyter finds its kernels), so `pip install sbmlsim` registers sbmlsim's types without any code of simrun importing sbmlsim,
3. during the transition, the python entry points `simrun.task_types`, through `python -m simrun.manifest` (`src/simrun/manifest.py`, which writes the manifest of a python `TaskType`).

The service holds the registry of its environment and serves the manifests (`GET /task-types/manifests`, a new route) to the web app, which validates and plans with them in wasm. A wasm module of a manifest is fetched by the browser from the service (`GET /task-types/{name}/modules/{file}`) or from the URL of `module`.

**sbmlsim** ships its 13 manifests in its wheel (`share/simrun/task-types/sbmlsim.*.json`), with the implementation `command` of its command line and, while simrun's python harness exists, `python`. `crates/simrun-core/tests/data/manifests/sbmlsim/` holds the manifests as sbmlsim will ship them, written from its python types by `scripts/rust_parity.py`; the module `sbmlsim/simrun.py` and its dependency on simrun go once the manifests ship. sbmlsim-core adds `wasm` implementations for the kinds it computes (simulate, scan, sensitivity, uncertainty, fit, identifiability) when it implements the unit ABI.

## The unit ABI `simrun.unit/1`

**Frozen** at the end of phase 3, when the conformance kit passed (`simrun-abi check` on the example module, every carrier, the parity of the harness). A change which a module or a host of version 1 would not understand is `simrun.unit/2`; a revision of version 1 may only add optional fields, which a receiver ignores when it does not know them. The reference for implementers is `docs/unit-abi.md`; this section is the normative summary.

One protocol, four carriers: a WebAssembly module, a process (`serve`), argv templates (`command`) and native Rust (a trait); the python functions of a plugin run in the python harness (the bridge). The messages are JSON.

**Request** `{"op": ..., "settings": {...}, "index": 7, "paths": {"out": "/out", "inputs": {"fit": "/inputs/fit"}, "scratch": "/scratch", "task": "/task"}}`, with `op` one of

| op | fields | result | when |
| --- | --- | --- | --- |
| `describe` | | `{"abi": "simrun.unit/1", "name": "...", "ops": [...], "requires": [...]}` (`requires` may be left out when empty) | once, when the implementation is loaded |
| `plan` | `settings` | the planned settings | before a submission (the client), seeds, ids and `units` set |
| `count_units` | `settings` | the number of units | at the submission and in the coordinator |
| `setup` | `settings`, `paths` | `null` | once per instance, before its first unit |
| `unit` | `settings`, `index`, `paths` | `null` | per index, the outputs written into `out` |
| `merge` | `settings`, `paths` | the summary of the task, or `null` | once all units are done |
| `run` | `settings`, `paths` | the summary of the task, or `null` | a task which is not split |
| `tell` | `answers` (a list, one per request of the ask) or `error` | as the operation it continues | the answers to an `ask` |

**Response**, exactly one key: `{"ok": <result>}`, `{"error": {"kind": "settings" | "failed" | "unsupported", "message": "..."}}` or `{"ask": {"service": "<name>/<version>", "requests": [...]}}`. The host writes a summary into `out/summary.json` (as `json.dumps` writes it), which `compare` reads, as today. `settings` is a configuration error (exit 4 of a worker, and of `count_units`), `failed` a failed unit or merge (exit 3), `unsupported` an operation which is not provided or a service the host does not provide.

**Host services (ask and tell).** sbmlsim-core does not simulate inside its own module: its `compiler.wasm` compiles SBML to a WebAssembly model module which the host instantiates and runs (wasmtime natively, `WebAssembly` in a page), and a WASI preview 1 reactor cannot instantiate a nested module; its drivers of fits and scans are ask/tell (the page's `fitproblem_fit_open/ask/tell`, `runScan`): they hand simulation requests to the host and are told the tables back. The ABI makes this generic as resumable operations:

- `setup`, `unit`, `merge` and `run` may answer `{"ask": {"service": "<name>/<version>", "requests": [...]}}` (`describe`, `plan` and `count_units` may not, since they also run in a client without services),
- the host routes the ask to the service of that name, which answers every request in order, and calls `{"op": "tell", "answers": [...]}`; a host without the service, or a service which failed, calls `{"op": "tell", "error": {...}}`, and the operation answers it (usually with an error),
- the operation answers a `tell` as it answers its request: a result, an error, or the next ask, until `ok` or `error`; the instance keeps the state between an ask and its tell, and the host sends it nothing else meanwhile,
- the same over the carrier `serve` (an ask is a line of the process, the tell a line of the host), and natively (`Instance::call` answers `Response::Ask`),
- a manifest declares the services its `wasm` (and `serve`) implementation requires, `"requires": ["sbmlsim.simulation/1"]`; a backend picks that implementation only when it provides every required service, else it falls back to the next of its order (native, command, python),
- services are pluggable and no part of simrun beyond the routing: a Rust trait (`simrun_exec::services::Service`), a process of a service manifest (`{"format": "simrun.service/1", "name": "...", "argv": [...]}` in `SIMRUN_SERVICES` or `share/simrun/services/`, one line `{"service", "requests"}` answered by `{"answers"}` or `{"error"}`), a JavaScript registration in the browser (phase 5),
- every host provides `simrun.echo/1`, which answers every request with itself; the example unit of the conformance kit asks it (`demo.squares` with `echo: true`).

**Progress.** A module may call the import `simrun.progress(ptr, len)` with a JSON object; a process may write lines `{"progress": {...}}` before a response; a native instance calls `cx.progress`. The host appends `{"time", "worker", "event": "progress", "unit", ...fields}` to `progress.jsonl` of the task.

**Determinism.** Units are deterministic per settings and index across thread counts, carriers and wasm (sbmlsim-core's core units are), so one instance per worker thread or web worker is the parallelism, and nothing is shared between instances.

**WebAssembly carrier.** A core module for `wasm32-wasip1` built as a reactor (its `_initialize` is called when it exports one), which exports

```
memory
simrun_abi() -> i32                                  ; 1
simrun_alloc(len: i32) -> i32                        ; a buffer of the module for a request
simrun_free(ptr: i32, len: i32)                      ; frees the buffer of a response
simrun_call(ptr: i32, len: i32) -> i64               ; the response, (ptr << 32) | len
```

`simrun_call` owns the buffer of the request (the module frees it); the host reads the response and frees it with `simrun_free`. The module imports WASI preview 1 only, plus optionally `simrun.progress(ptr: i32, len: i32)`, which every host provides. The host preopens `/out` (read and write), `/inputs/<port>` (read only; a staged port is its copy in the scratch directory), `/scratch` (read and write, per instance) and `/task` (read and write); no environment, no arguments, no sockets; the standard output and error of the module go to the log of the task. One instance is one "process": `setup` once, then units one after the other; parallelism is several instances (threads of a worker natively, web workers in a browser, processes of pods on the cluster). The memory of an instance is capped at the memory per worker of the plan (`SIMRUN_MEMORY_PER_WORKER_GB`; 4 GiB at most for wasm32, memory64 when a unit needs more): a module beyond it ends its worker with exit 137, retried with more memory, as a process killed for its memory is. A trap is a failed operation, after which the instance is not used again. The temporary files of a module are named with a random part (WASI `random_get`), since instances have no process id.

Reasons for a JSON reactor over the component model (WIT): it runs in every browser without a transpile step (jco), in wasmtime and in node with the same few lines of glue, any language with a `wasm32-wasip1` target produces it, and it matches the style of the ABI of sbmlsim-core's model modules. A later `simrun.unit/2` can be a component once WASI 0.3 components run in browsers.

**Process carrier (`serve`).** The same messages, one per line on standard input and output, standard error for logs. The host starts one process per instance with the paths of the task as real directories, sends `setup`, then units; it may send `describe`. The process ends at the end of its input; it runs in a process group of its own and is killed after the grace of a stop. `python -m simrun.unit_serve <type>` serves a python task type, `simrun-abi serve <module>` a unit module.

**Command carrier.** The argv templates of a `command` implementation, a process per operation: exit 0 done, killed by SIGKILL or exit 137 a kill for memory, any other code a failed operation; `count_units` of a setting or printed, `plan` printed as JSON.

**Native carrier.** A trait in `simrun-unit` (used by `simrun-exec`, and by `simrun-wasm` for the browser):

```rust
pub trait Units: Send + Sync {
    fn describe(&self) -> Describe;
    fn instance(&self) -> Box<dyn Instance>;
}
pub trait Instance: Send {
    fn call(&mut self, request: Request, cx: &Context<'_>) -> Response;
}
pub struct Context<'a> {
    pub fs: &'a dyn TaskFs,         // the files by the paths of a module
    pub progress: &'a dyn Fn(&Json),
}
```

The instance answers the messages, so a native implementation asks the host with `Response::Ask` as a module does, and the same code compiles to a module with `simrun_unit::export_units!`. `TaskFs` is the filesystem of a task by the paths of a module (`/out/...`): directories natively (`DirFs`), memory or OPFS in a browser (`MemoryFs`), the preopens in a module (`StdFs`); its `write` is atomic.

**Rules of a unit**, unchanged from `simrun.plugins.TaskType`: a unit may run more than once (an evicted worker, a restarted incarnation), so its outputs depend on the settings and the index only and are written atomically (a temporary file, then a rename); a merge reads the units by index. That is what makes the result independent of the split.

**The conformance kit.** `simrun-abi check <module> --settings ... [--manifest ...] [--input port=dir] [--service name=argv]` checks a module: its imports and exports, `describe`, the manifest, deterministic `plan` and `count_units`, the outputs and the summary independent of the split (the units in one instance against several instances in reverse order with a unit twice), a merge and a unit again change nothing, atomic writes (a unit interrupted by fuel at a quarter, a half and three quarters of its work leaves no part of an output under its final name), errors instead of traps for a malformed request and an operation not provided, progress objects. sbmlsim-core runs it on its unit modules, with its simulation service as `--service`.

### Changes of the ABI in phase 3

Against the draft of phase 1, which another session implements sbmlsim-core's units against:

1. **Ask and tell (new).** A response may be `{"ask": {"service", "requests"}}`; the new op `tell` (`answers` or `error`) continues the operation; `describe` answers `requires`; a manifest's `wasm` and `serve` implementations declare `requires`; a backend picks them only when it provides the services. Every host provides `simrun.echo/1`.
2. **`serve` is a kind of implementation** (`{"kind": "serve", "argv", "ops", "requires", "image"}`), no longer a field of `command`; a process may write `{"progress": {...}}` lines before a response.
3. **The native trait** is `Units` (`describe`, `instance`) and `Instance::call(request, cx) -> Response`, the messages themselves, instead of a method per operation: the state of an ask lives in the instance, and the same code is a module.
4. **Buffers.** `simrun_call` owns the buffer of the request; the host frees the response with `simrun_free`. A module which exports `_initialize` is initialized first.
5. **Unknown fields are ignored** in requests, errors, asks and descriptions (forward compatible revisions of version 1); a response has exactly one key.
6. **The kinds of errors** map to the exit codes: `settings` 4 (in `count_units`), `failed` 3, `unsupported` 4; a module beyond its memory 137.
7. **Progress** is a JSON object whose fields the host appends to `progress.jsonl` with the event `progress`.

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

The Rust service serves the routes of `frontend/src/api/openapi.json` (32 paths) with the same bodies, status codes and refusals (422 with the joined errors, 409, 404). Its document stays the committed `openapi.json` of the python service, so `schema.d.ts` of the web app stays valid: the routes of the Rust router are checked to be its paths and methods, and recorded exchanges of the python service on the `FakeBackend` (the scenarios of `scripts/exchanges.py` with the settings of a cluster) are replayed against the Rust service in the contract tests, every answer checked against the response schema of the document. The event streams (`/events`, `/runs/{id}/events`, the edit sessions) keep their SSE events.

New routes for the browser: `GET /task-types/manifests` (the manifests of the registry), `POST /estimate/context` (what `/estimate` plans with besides the workflow for the sources of a submission: the priority of the caller, the nodes with their reservations, `pod_start_s`, whether the backend runs extra workers, the model and the last observations of every key of the model; it refuses sources without snapshots as a submission does) and the modules of wasm implementations. The web app then validates and plans in wasm while it edits, and the service stays the authority at the submission.

## The web app

1. Phase 2 (done): the Editor validates a draft in wasm on every change (no debounce, no request, offline), the estimate of the workflow (`simrun-core::estimate`, the answer of `/estimate`) is computed in the browser with the context of `/estimate/context` (asked again after 30 s or a change of the sources), `/validate` is called only at a save or a run and its answer replaces the browser's. A type whose units are counted by python (`count_units`) is estimated by the service; a python type names the setting of its units with `units_setting` (`demo.squares`: `n`), which its manifest writes as `count_units: {"setting": ...}`, so the browser counts them. The download of the YAML is written in the browser (`yaml::dump`, PyYAML's emitter with the representer of `simrun.workflow`, a literal block for a text of several lines, which no longer depends on the import of hera). The module is built by the frontend build (`npm run wasm`: cargo and `wasm-bindgen --target web` without the name section), loaded once, when the Editor opens, and kept under a budget of 1.25 MB (1.16 MB, 0.40 MB gzip).
2. Later: the client of the API (`src/api/`) moves to `simrun-wasm` (one client for the command line and the browser), and the browser backend runs workflows in the page.

## Packaging and release

- **Transition (0.4 and 0.5)**: the python package `simrun` (hatchling) stayed as it was and gained a dependency `simrun-bin`, a maturin wheel (`bindings = "bin"`) of the Rust binaries built from the workspace (`manylinux` x86_64 and aarch64, musl static binaries for the pods). A component switched from python to Rust when its parity was green; the python console scripts dispatched to the binaries, so the command line moved command by command.
- **End (0.6)**: `simrun` on PyPI is the maturin wheel itself (`pyproject.toml` with `bindings = "bin"`, the crate `crates/simrun`, `python-source = "src"`): the binaries `simrun`, `simrun-mcp`, `simrun-serve`, `simrun-local`, `simrun-worker`, `simrun-merge`, `simrun-exec` and `simrun-abi`, the python package of the plugins (`simrun.plugins`, `simrun.manifest`, `simrun.unit_serve`, `simrun.plugins_builtin`, `simrun.demo`) and the web app as data. The python implementation is removed, `pip install simrun` installs the binaries. The images of the environments get the harness from the wheel as before. `simrun-bin` is not released again.
- **cargo**: the crates are published to crates.io once their API settles (`cargo install simrun`); until then `publish = false`, version `0.1.0` of the workspace; the crate `simrun` of the binaries has the version of the wheel.
- **npm**: `simrun-core` (the module of `simrun-wasm`, its bindings and the browser backend), used by the web app and by other web pages, as sbmlsim-core ships `sbmlsim-core`: `frontend/packages/simrun-core`, a workspace of the web app, which uses it from its sources; the job `npm` of a release publishes it at the version of simrun with trusted publishing and provenance.
- The release workflow builds the wheels with maturin and zig after the web app (the jobs `frontend` and `wheels`), publishes them and the sdist to PyPI with trusted publishing and creates the GitHub release from `release-notes/<version>.md`; the versions of the wheel, the crate of the binaries and the npm package move together.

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
| 3 unit ABI and harness | `simrun-exec`: the ABI host for wasm (wasmtime), `serve`, command and native carriers, the python bridge, host services, the ledger on a filesystem, `simrun-worker`/`simrun-merge`/`simrun-exec` in Rust, cgroup limits and reports; `demo.squares` native and as a wasm module; the ABI test kit for sbmlsim-core | the same outputs and reports as the python harness on the same ledgers (done); the smoke workflows green with the Rust harness locally (sbmlsim done); the harness of the pods is the Rust one on the k3d cluster (with the images of `simrun-bin`, 3.10) |
| 4 local backend | `simrun-backend-local` and the local service in Rust (`simrun serve --local`, `.simrun/`), the HTTP API in axum for the local service | `simrun submit --local` on the Rust service: the tests of `test_local.py` and `test_cli_local.py` ported and green; the store readable by both |
| 5 browser backend | the browser executor in `simrun-wasm` (web workers, OPFS store, in-memory ledger), runs in the web app, upload of a browser run to a service; sbmlsim-core's wasm units when they exist | `demo.squares` and a scan of sbmlsim-core run in the browser with the results of the local backend |
| 6 service and cluster | `simrun-service` (all routes, auth, controller, index, edits, events, logs, compare, cleanup), `simrun-backend-argo` (kube-rs: Argo workflows, Kueue, reservations, BuildKit), snapshots and environments | the contract tests of the API, the k3d tests and the smoke workflows on the Rust service; the web app unchanged against it |
| 7 client, CLI, MCP | `simrun-client`, `simrun-cli` (every command, `--json`, exit codes 0/1/2), `simrun-mcp`, `simrun edit` | the tests of `test_cli.py`, `test_client.py`, `test_mcp.py`, `test_edit.py` ported and green; agents use the Rust MCP server |
| 8 packaging and retirement | `simrun` is the maturin wheel, npm `simrun-core`, the release workflow, sbmlsim ships manifests and drops `sbmlsim/simrun.py`, the python implementation and the python bridge are removed, the goldens become fixtures of the Rust tests | `pip install simrun` installs the Rust binaries; a release published; no python in simrun |

## Decisions made for the packaging (8.1, for confirmation)

1. **One crate of binaries**: `crates/simrun-bin` holds every binary (`simrun-worker`, `simrun-merge`, `simrun-exec`, `simrun-abi` moved from `simrun-exec`, `simrun-local` from `simrun-service`, thin mains over the libraries), since maturin packages the binaries of one crate; their integration tests moved with them. Its version is the version of simrun (not the workspace version), bumped with it.
2. **The binaries own the command names**: the wheel installs `simrun-worker`, `simrun-merge` and `simrun-exec` into the `bin` of the environment, and the python package has no console scripts of these names any more, so the commands of a pod are the Rust binaries (no python start before the hand over). `SIMRUN_HARNESS=python` makes a binary replace itself with the python harness (the bridge), `harness: python` of `ClusterConfig` sets it in every pod.
3. **Found by the installation, not by `PATH`**: `simrun.worker.installed_bin` reads the files the installer recorded for the wheel; `SIMRUN_HARNESS_BIN` overrides it. Without the binaries (an environment synced with `--no-install-package simrun-bin`) the python harness and the python local service run; `rust` asked for explicitly without the binaries is an error.
4. **The defaults**: the Rust harness for the python entry points (`hand_over` unless `SIMRUN_HARNESS=python`) and the Rust local service (`rust_service` unless `SIMRUN_LOCAL_SERVICE=python`) when the binaries are found.
5. **The wheels**: manylinux_2_28 and musllinux_1_2 (static) for x86_64 and aarch64, built with maturin and zig on a runner of each architecture, and an sdist; a pull request which changes the Rust workspace or the packaging builds the x86_64 manylinux one. The release publishes simrun-bin before simrun.
6. **A checkout builds the wheel**: `[tool.uv.sources]` makes `crates/simrun-bin` the source of the lock, so `uv sync` and tox build it with maturin (its `cache-keys` name the sources of the workspace); the python jobs of continuous integration leave it out and the job `rust harness` runs the whole suite with the debug binaries of cargo.
7. **The images** of the environments install the wheel next to the simrun wheel (`simrun_bin_wheel` of the settings, required for a build), the service image carries both.

## Decisions made in phase 8 (for confirmation)

1. **simrun is the maturin wheel.** `pyproject.toml` builds with maturin (`bindings = "bin"`, the crate `crates/simrun`, renamed from `simrun-bin`, `python-source = "src"`): the binaries `simrun` (the command line), `simrun-mcp` (the MCP server), `simrun-serve` (the service of a cluster), `simrun-local` (the local service), `simrun-worker`, `simrun-merge`, `simrun-exec` (the harness of the pods) and `simrun-abi` (the conformance kit); the transitional names `simrun-cli` and `simrun-mcp-server` are gone. The python package of the plugins stays in the wheel as the bridge of the binaries to python task types (`simrun.plugins` with `paths_from_env`, `simrun.manifest`, `simrun.unit_serve`, `simrun.plugins_builtin`, `simrun.demo`), with pydantic as its only dependency. The built web app is data of the wheel, installed into `<prefix>/share/simrun/web`; a binary finds it there beside its prefix, or in `frontend/dist` of the checkout it was built or synced in (`target/<profile>/`, `.venv/bin/` next to `crates/simrun`). The version is static in `pyproject.toml`, the crate and `src/simrun/__init__.py`.
2. **simrun-bin is retired, not a shim.** simrun 0.5 depends on `simrun-bin==0.5.0` exactly, so a release of `simrun-bin` 0.6 would serve nobody; the wheel `simrun` carries the binaries. A pip user who upgrades from 0.5 uninstalls `simrun-bin` first (`pip uninstall simrun-bin`), since its files would overlap with the ones of `simrun` and a later uninstall of it would remove them; `uv sync` removes it by itself. The release notes say so.
3. **A python implementation runs as the carrier serve of `python -m simrun.unit_serve`.** The bridge to the python harness (`simrun_exec::bridge`, `SIMRUN_HARNESS=python`, `harness: python` of the cluster configuration) is removed with the python harness: the harness runs an implementation `python` as a process per instance of `python -m simrun.unit_serve <type>`, which imports the plugin once and answers the operations with its functions. Its standard output carries the protocol alone: the descriptor 1 is replaced by the standard error at its start, so a print of a plugin, a library writing to the descriptor 1 or a child process goes to the log. The snapshots of a run are installed for it as for `serve` and `command`.
4. **The environment of the plugins** which a local service records (the python, the version of simrun, the hash of the entry points of the task types) is `python -m simrun.manifest --environment`, which imports no plugin; the console scripts which handed it to the binaries (`simrun.entry`, `SIMRUN_INSTALLATION`) are gone.
5. **The python of the plugins** of a binary is `SIMRUN_PYTHON`, else the python beside the binary (the environment the wheel was installed into), else `python3` of `PATH` (an installation into the user scheme, whose scripts are not beside its python).
6. **The service of a cluster is the Rust one, and the python service is retired.** The criteria of 6.9 hold but the week on the cluster, which cannot be shown before the release. The fallback for the release 0.6 is the image and `deploy/cluster` of the tag 0.5.0 (the python service, `SIMRUN_SERVICE=python`), which reads and writes the same store, index and resources as the service of 0.6, so removing the python implementation does not break the fallback; keeping the python service in 0.6 would have kept most of the python implementation (the service, the controller, the backends, the planner, the records) and its dependencies in the wheel of every plugin. The image of the service runs `simrun-serve`; the backends of the setting `backend` are `argo`, `local` and `fake`, and the python names of 0.5 are read as these.
7. **Windows is refused.** There is no wheel for Windows, and the build backend (`build_backend/simrun_build.py`, maturin behind a check of the platform) refuses a build from the sdist with a message which names WSL 2; the build script of `crates/simrun` refuses a cargo build for Windows. sbmlsim installs the extra `simrun` with the marker `sys_platform != 'win32'`.
8. **The goldens become fixtures.** The goldens of the python implementation were written a last time by its scripts with the changes of this phase (the Dockerfile of an environment with the one wheel, the cluster configuration without `harness`), and are fixtures since: `scripts/rust_parity.py`, `scripts/exchanges.py`, `scripts/openapi.py` and the python tests of the implementation are removed, and a change of an answer changes its fixture by hand in the same commit. `frontend/src/api/openapi.json` is maintained by hand, the contract tests check the service against it. The python tests left are those of the package of the plugins (against the built wheel), of the deployment and of the versions, the tests on k3d and the smoke runner.
9. **`simrun cwl`** writes the CWL workflow of a run (`simrun-core::cwl` over the record and the manifests of the service, `GET /runs/{id}` and `GET /task-types/manifests`) as JSON, which CWL reads as YAML; it refuses a run without an image (a run of the local service) as the python export did.
10. **0.6.0, not 1.0.0.** The plan names no 1.0; 5.5 (the units of sbmlsim-core in the browser) and 8.3 (sbmlsim ships its manifests) stay open, and the week on the cluster is not shown.
11. **Platforms.** macOS arm64 and x86_64 (the local mode; the Linux code gated, processes read through libproc and sysctl in `simrun_exec::darwin`, no cgroup, no CPU pinning; built natively without zig, tested by the job `rust tests (macos)`, #62). Linux: manylinux_2_28 and musllinux_1_2, x86_64 and aarch64, and the sdist.
12. **npm.** The package `simrun-core` (8.2) is the core of the browser, its bindings, the typed wrapper, the browser backend and the types of the API, versioned with simrun; npm configures a trusted publisher only for a package which exists, so its name is created once by hand (a placeholder `0.0.0`) before the first release publishes it from the workflow.

## Decisions made in phase 6 (confirmed by the owner on 2026-11-29)

1. **`openapi.json` stays the document of the API**, written by the python service; the Rust service generates none (no utoipa). The web app is typed with it, and the replay of the recorded exchanges checks every answer of the Rust service against its schemas and the routes against its paths and methods, which a second, generated document would not add to.
2. **The environments live in `simrun-service`**, not in `simrun-client`: the submission of the service is their only user (the lock of `uv lock` in a shadow tree, the build constraints, the Dockerfile and the image name). `Backend::has_image` answers a `Result`, as the python backend raises for a registry which answers neither found nor not found.
3. **The `ArgoBackend` has a runtime of its own** (kube-rs is async, the trait of the backend synchronous): a synchronous call waits on the runtime, which also runs the watch of the workflows.
4. **The CWL export is in Rust** (`simrun-core::cwl`, 6.8), although it is the optional extra `cwl` and its validator (cwl-utils) and runner (cwltool, Toil) are python. The document is made of the environment, the commands and the merge shape of the podspec only, which is `simrun-core::podspec`; with the Argo workflow in Rust, a python CWL export would be the last user of the python podspec and keep python in simrun beyond phase 8. The validation and the runs stay in the python tests: the goldens are the documents `tests/test_cwl.py` validates with cwl-utils and runs with cwltool, so the Rust documents are valid and run as long as they are equal. As in python, no command or route exports a run (`simrun.cwl.export_cwl` is a function of the library); a command which writes the document of a run of the store comes with the retirement of `simrun.cwl` in phase 8.

## Decisions made in phase 7 (confirmed by the owner on 2026-11-29)

1. **The snapshots live in `simrun-client`.** The assembly of a snapshot in a store (`snapshot`, moved from `simrun-service`) is shared by the client, which writes into a store mounted here, and the service, which assembles uploads; `simrun-service` depends on `simrun-client` (re-exported as `simrun_service::snapshots`), and so do the definitions of `service.json` (`simrun_client::local`). The scan of a working tree is `git` of the client.
2. **The plan of a type runs where the type is installed, through the registry of the harness.** A python type is planned by `python -m simrun.unit_serve <type>` in the working tree of the model (so the plan imports from it, as `python -m` there does), any other implementation through its carrier; the `plan` of `unit_serve` answers the fields given and set (`exclude_unset`), which is what the python client sends, and the `native` implementation of a python type in its manifest no longer claims the `plan` (the Rust entry implements the units only). The python of the plugins is the one of the console script (`SIMRUN_PYTHON`), else the one beside the binary; without one there are no python plugins.
3. **The output of rich is reproduced, not approximated.** `simrun-cli::rich` implements the widths (`_calculate_column_widths`, `_collapse_widths`, `ratio_reduce`), the wrapping (`divide_line`) and the justification of rich for the tables of `_table` and for printed text, checked by goldens of the python command line at three widths; on a terminal only the bold markup, the bold header and the italic title are styled, not the highlighter of rich.
4. **The MCP server speaks JSON-RPC by hand**, not with rmcp: the requests FastMCP answers (`initialize`, `ping`, `tools/list`, `tools/call`, the empty lists of prompts and resources, `logging/setLevel`, the cancellation of a request), each call of a tool in a thread of its own; the tools are listed from the golden of the python server, their arguments validated with the schemas of the core (pydantic's lax semantics, the text of a refusal begins as pydantic's), and the server names the version of simrun.
5. **The binaries keep their own names during the transition**: `simrun-cli` and `simrun-mcp-server`, since the console scripts `simrun` and `simrun-mcp` of the python package dispatch to them (`simrun.entry`, `SIMRUN_CLI=python` the fallback, the python of the script and its installation handed over in `SIMRUN_PYTHON` and `SIMRUN_INSTALLATION`); phase 8 names them `simrun` and `simrun-mcp`. `serve` without `--local` runs the python service until the service image runs the Rust one (6.9).

## Decisions made in phase 5 (confirmed by the owner on 2026-11-29)

1. **The executor is TypeScript, its decisions and formats are the core's.** The browser backend (`frontend/src/browser/`) is TypeScript: web workers, OPFS and the host of WASI are browser APIs, which Rust would reach through web-sys and glue of its own. What must equal the other backends comes from `simrun-wasm`: which implementation of a task runs in the browser (`browserTasks`, `crates/simrun-wasm/src/browser.rs`: native over wasm, the services and the ABI of a module, the reason of every implementation which does not run), the plans (`plan`), the settings with their defaults, the workflow as a record writes it, and JSON as python's `json.dumps` writes it (`pythonJson`, `simrun_core::pyjson`, moved from `simrun-exec`). The ledger is a TypeScript state machine with the transitions of `simrun_core::ledger`, which replays `ledger.json` in its test: the Rust ledger and the Rust records cost 36 KB and 80 KB of the module, whose budget of 1.25 MB they would break (the module is 1.19 MB). A record is written by `formats.ts` as pydantic writes it, its plans as the text the core planned them in, so that their floats stay floats.
2. **A native entry in the browser is a module of the page.** `demo.squares` runs as the example unit module (`simrun-unit-example` for `wasm32-wasip1`, the same Rust code as the native entry), bundled with the app and fetched with the first run which needs it, not compiled into `simrun-wasm`: its size, and `std::thread::sleep` has no implementation on `wasm32-unknown-unknown`. The browser prefers native over wasm, as the harness.
3. **A host of WASI of its own.** `wasi.ts` (with `memfs.ts`) is a host of WASI preview 1 written for the unit modules, about 600 lines with its tests, instead of a library: the files of an instance in memory with the atomic rename of a filesystem, the preopens and the read-only inputs of the ABI, sleeping with `Atomics.wait`, nothing else (no arguments, environment or sockets). The memory of an instance is capped by lowering the maximum its memory section declares (`limitMemory`); a module beyond it is recognized by the report of an allocation which failed (Rust's handler writes it before it aborts) or its memory at the cap.
4. **One worker per task, its web workers its processes.** A split task has the one worker `<task>-w0` on the node `browser` whose processes are the web workers, as the local backend runs one pod with a pool. The page keeps the ledger; a worker writes the outputs of its units into the store, then their marks `units/done/<i>`, before it answers; pending and claimed units are not written. A page which resumes a run starts with its done units. A worker is handed a batch of units which takes about 50 ms by the units done so far (one before the first), so that the messages and the many small files of short units do not dominate.
5. **Tasks side by side, the cores of the page shared.** The tasks whose inputs are done run at once; a task plans with the cores the running tasks of every run of the page leave (at least one), as the local backend shares the cores of the machine. The memory budget of the browser is 16 GB, or the `deviceMemory` of a device which reports less than 8 GB.
6. **The app is cross-origin isolated.** Both services serve `/ui/` with `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp` (and so does the dev server), since only an isolated page has `SharedArrayBuffer` and so `Atomics.wait` for a unit which sleeps; without it a worker waits busily, which takes the cores the storage of the browser needs.
7. **An uploaded run is a run of the service.** `POST /runs/import` takes the tar of the directory of a run which ended; the service gives it the identity of the token. The record does not say that it ran in a browser (`backend_name` is null); a field `backend` of `RunRecord` is open.

## Decisions made in phase 4 (confirmed by the owner on 2026-11-29)

1. **The local service is opt-in** (`SIMRUN_LOCAL_SERVICE=rust`, the binary `simrun-local` in `SIMRUN_HARNESS_BIN`): `ensure_local` starts it in the background and `simrun serve --local` replaces itself with it; the python service stays the default until `simrun-bin` (8.1) ships the binary with simrun (4.7).
2. **One crate for the service** (`simrun-service`: the API, the controller, the index, the resources, the edit sessions, the local service) and one for the local backend (`simrun-backend-local`); the trait `Backend` and its types are in `simrun-core::backend`, so the backend crate does not depend on the service.
3. **Every task runs through the Rust harness** on the Rust service (threads for native and wasm units, a process per instance for `serve`, per operation for `command`), a python type through the bridge of the harness to the python harness with the python of the service or of the venv of the run; `SIMRUN_HARNESS` does not apply to it.
4. **Unknown fields of a record are kept** on a rewrite (the python service drops them); the records are written as pydantic writes them, the floats with pydantic's notation.
5. **Settings are validated against the JSON Schema of the manifest** on the Rust service; a validator of a python type beyond its schema runs when its task runs (the harness), as the design of phase 1 decided.
6. **The submission of the Rust service has no environments and images** (a backend which runs images is refused): the Argo backend, the environment lock and the builds come with phase 6.
7. **The units of a type** are counted by its setting, its `serve` or python process (`python -m simrun.unit_serve`, one process per type kept by the service), its command, or in an instance of its native or wasm carrier.

## Decisions made in phase 3 (confirmed by the owner on 2026-11-29)

1. **The ABI is frozen with ask and tell** (the changes above); the ABI messages live in the crate `simrun-unit`, not in `simrun-core`.
2. **The Rust harness is opt-in** with `SIMRUN_HARNESS=rust` and `SIMRUN_HARNESS_BIN` (the python entry points hand over, the local service passes both to its tasks); the python harness stays the default until the switch of a later phase.
3. **The python bridge** runs a type whose implementation is `python` in the python harness, which replaces the Rust process (`exec`, `SIMRUN_HARNESS=python`), so its behaviour is the python one exactly; `python -m simrun.unit_serve` serves a python type through the carrier `serve` as well.
4. **The order of the harness** is native, wasm, serve, command, python, among the implementations which provide the operations and whose services the host has; `SIMRUN_IMPLEMENTATION` forces a kind. A python type declares its Rust implementation with `TaskType.native` (`demo.squares`).
5. **Threads, not processes**: a Rust worker runs one instance per thread (a process per instance for `serve`, per operation for `command`); `cpu_seconds` of a report counts the threads and the reaped processes.
6. **The images of the cluster** get the Rust harness with the wheel `simrun-bin` (8.1); until then the k3d criterion of phase 3 stays open and the cluster runs the python harness.

## Decisions made in phase 1 (confirmed by the owner on 2026-11-29)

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
