# Development

Contributions are welcome. The repository is [matthiaskoenig/simrun](https://github.com/matthiaskoenig/simrun); development happens against the `develop` branch via pull requests.

## Branch model

Two branches are permanent:

- **`develop`** is the default branch and the branch everything is integrated into. The documentation on [matthiaskoenig.github.io/simrun](https://matthiaskoenig.github.io/simrun) is published from it.
- **`main`** tracks the latest published release. It is fast-forwarded to the released commit by the `sync-main` job of the `CI-CD` workflow after the package went to PyPI, so `main` and the newest version on PyPI always agree. Nothing is developed on `main` and nothing is merged into it by hand.

Work happens on short lived branches off `develop`, which GitHub deletes after the merge. Releases are tagged on `develop`, see [Release](#release).

## Pull requests

Neither branch accepts a direct push, every change goes through a pull request against `develop`. This includes the maintainer, there is no bypass.

A pull request can only be merged once the four required checks are green:

| check | workflow | content |
| --- | --- | --- |
| `tests` | `ci-cd.yml` | the unit tests on python 3.14 and 3.15 on Linux, the plain install, the web app and the Rust workspace |
| `ruff` | `lint.yml` | `ruff check` and `ruff format --check`, with the ruff of `uv.lock` |
| `ty` | `lint.yml` | `ty check` |
| `docs` | `docs.yml` | the strict zensical build including the API reference and the agent files |

`tests` aggregates the test matrix, the job `plain install`, the job `frontend` (the web app with the WebAssembly module of the [Rust workspace](#rust-workspace)) and the jobs `rust lints`, `rust tests` and `rust harness` into a single job, so the name of the required check stays the same when the matrix changes. `plain install` installs the package without extras, as `pip install simrun` does, imports every module and runs `simrun --help`: the test matrix has the extras of `dev`, which would hide a dependency the package needs and does not declare. It is the one job which does not use the lock, see [Dependencies](#dependencies).

The tests on the k3d cluster, the job `cluster` (`cluster.yml`), take about half an hour and are no required check. They run on every push to `develop`, on a release, which waits for them, and when `CI-CD` is started by hand (`workflow_dispatch`). A pull request which changes what runs on the cluster gets the label `cluster`: the tests run once the label is added and with every push after it.

Every job sets up its environment with the action `.github/actions/setup`: uv with its cache of the packages and the interpreters, the python of the job and `uv sync --locked` with the extras of the job, i.e. the versions of `uv.lock`. The key of the cache of uv has the os and the python version but not the job, so jobs on the same python would race to save it and warn `Unable to reserve cache`: only the jobs of the test matrix save the cache (`save-cache: "true"`), the others restore it. The jobs run the same commands as a local environment (`pytest`, `ty check`, `zensical build`), the tests against the package installed as a wheel (`uv sync --no-editable`). A run of a pull request is cancelled by the next push to it; a push to `develop` or `main` is never cancelled, a release waits for the run of its commit. The release builds the distributions without the cache (`cache: "false"`). Dependabot proposes its updates once a month.

Further rules of a pull request:

- conversations have to be resolved before the merge
- an approval is dismissed when new commits are pushed
- the history stays linear, i.e., a pull request is merged with squash or rebase; merge commits are disabled
- the maintainer is the code owner of the repository (`.github/CODEOWNERS`) and is requested for review on every pull request. The rulesets themselves do not require an approval: on a personal repository a ruleset cannot ask for an approval only from somebody else, and requiring one would block the pull requests of the maintainer, who cannot approve their own

[Auto-merge](https://docs.github.com/pull-requests/collaborating-with-pull-requests/incorporating-changes-from-a-pull-request/automatically-merging-a-pull-request) is enabled for the repository, so a pull request can be queued and is merged as soon as the checks pass.

### Repository policies { #repository-policies }

The protection is implemented with [repository rulesets](https://docs.github.com/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets). They are part of the repository in `.github/rulesets/` instead of only living in the web interface, so a change to a policy is reviewed like any other change:

| ruleset | applies to | rules |
| --- | --- | --- |
| `develop.json` | `develop` | pull request required, the four checks above, resolved conversations, linear history, no force push, no deletion. **No bypass, for anybody.** |
| `main.json` | `main` | linear history, no force push, no deletion, no bypass. The fast-forward of the release workflow needs none, only a force push would be rejected |
| `tags.json` | all tags | a tag cannot be deleted or moved, so a release tag keeps pointing at what was released |

Changing a policy means changing the json and applying it:

```bash
.github/rulesets/apply.sh
```

The script is idempotent: it updates the rulesets which exist and creates the missing ones. It also sets the merge settings of the repository, i.e., auto-merge, delete branch on merge, and squash and rebase as the only merge methods. It needs the [github cli](https://cli.github.com) authenticated as a user with admin permission on the repository.

## Setup development environment

Development needs [uv](https://docs.astral.sh/uv/) and a checkout of the repository:

```bash
git clone https://github.com/matthiaskoenig/simrun.git
cd simrun
```

A single sync creates the virtual environment in `.venv`, installs `simrun` into it in editable mode with the Rust binaries of the checkout (the wheel `simrun-bin` built from `crates/simrun-bin` with maturin, which needs the Rust toolchain of `rust-toolchain.toml`, see [the wheel simrun-bin](#the-wheel-simrun-bin)) and adds the complete tooling, in the versions of `uv.lock`:

```bash
uv sync --extra dev
```

The `dev` extra contains everything used below, i.e., pytest, ruff, ty, tox with tox-uv, pre-commit, zensical, bump-my-version and the extra `cwl`, so nothing has to be installed separately. The python version is taken from `.python-version` (currently 3.14). The tools are then run either with `uv run <command>`, which uses the environment without activating it, or from the activated environment (`source .venv/bin/activate`). The commands in this document are written without the `uv run` prefix; prepend it if the environment is not activated.

The last step installs the git hook:

```bash
uv run pre-commit install          # install the hook, once per checkout
uv run pre-commit run --all-files  # check the current state of the repository
```

From now on every commit is checked with ruff (lint and format) and ty, i.e., the same checks that run in continuous integration. On a commit only the changed files are looked at, `--all-files` checks the whole repository and is what a newly added hook should be tried with. The release manifests of Argo Workflows and Kueue in `deploy/cluster` are committed as released and excluded from the hooks.

## Dependencies

The environment is resolved from `uv.lock`, which is committed. It pins every package of the environment, i.e. the dependencies, the extra `cwl` and the tools of `dev`, so a local `uv sync` and continuous integration install the same versions and a result can be reproduced; the image of the service installs simrun with the dependencies of the same lock. Every job which syncs through the action `.github/actions/setup` runs against the lock, and the `ruff` check installs the ruff version of the lock (`version-file: uv.lock`), so continuous integration and `uv run ruff` agree.

Three things do not use the lock on purpose. The job `plain install` resolves from `pyproject.toml` as `pip install simrun` does, i.e. the newest releases within the bounds, so a release of a dependency which breaks simrun shows up there before the lock is moved to it (without simrun-bin, see [the wheel simrun-bin](#the-wheel-simrun-bin)). The tox environments resolve from `pyproject.toml` as well, with simrun-bin built from `crates/simrun-bin` (`deps` of `tox.ini`). The release builds and checks the package with `uvx hatch` and `uvx twine`. The lower bounds in `pyproject.toml` are what a user of the library installs against, the lock only records the versions the development runs with.

After changing a dependency in `pyproject.toml` run `uv lock`: the action syncs with `uv sync --locked`, which fails when `pyproject.toml` and the lock disagree, so the change and the `uv lock` which records it go into the same pull request. `uv lock --upgrade` moves every package of the lock to its newest release, `uv lock --upgrade-package <name>` a single one.

Dependabot keeps the lock current: once a month it opens one pull request which bumps the packages of the lock together, with the prefix `build`, and one which bumps the GitHub Actions, with the prefix `ci`. Its `versioning-strategy: lockfile-only` only changes `uv.lock`, the lower bounds in `pyproject.toml` are never raised by it and change by hand. The revisions of the ruff and ty hooks in `.pre-commit-config.yaml` are the versions of the lock, which dependabot does not update: when such a pull request moves ruff or ty, raise the revision of the hook to the same version. The web app in `frontend/` has a lock of its own, `frontend/package-lock.json`, which a third monthly pull request moves, also with the prefix `build`; it leaves TypeScript below 7, whose native compiler has no API for `vue-tsc` and `openapi-typescript`, and the types of node at the node of continuous integration, 24.

## Testing

The tests are written with pytest, tox runs them against every supported python version (`py3.14`, `py3.15`, see `envlist` in `tox.ini`):

```bash
tox r -e py3.14       # a single environment
tox run-parallel      # every supported python, before a pull request is opened
```

This needs the interpreters, which uv installs with `uv python install 3.14 3.15`. To run the tests directly against the development environment use `pytest`; the tests run in parallel, `-n auto` in the `addopts` of `pyproject.toml` gives pytest-xdist one worker per core, `-n 0` runs everything in one process, which the debugger needs. The tests on the k3d cluster are described in [Testing](testing.md#tests-on-a-k3d-cluster).

## Rust workspace { #rust-workspace }

simrun moves from python to Rust and WebAssembly command by command, see the design `docs/superpowers/specs/2026-11-29-rust-wasm-design.md` and its plan `docs/superpowers/plans/2026-11-29-rust-wasm.md`. The python implementation stays the one which runs until a Rust command replaces it. The workspace is `Cargo.toml` at the root of the repository with the crates in `crates/`, on the toolchain of `rust-toolchain.toml` (rustup installs it with the targets `wasm32-unknown-unknown` and `wasm32-wasip1`):

| crate | content |
| --- | --- |
| `simrun-core` | the model of a workflow and its validation (`simrun.workflow`, `validate_workflow` of the service), YAML read as `yaml.safe_load` reads it and a workflow written as `workflow_yaml` writes it, the validation of settings against the JSON Schema of a task type with the semantics and the messages of pydantic, the manifests of the task types (`simrun.task-type/1`), the planner (`simrun.planner`), the learned resources (`resource_key` and the resolution of `simrun.resources`), the estimate of a workflow (`/estimate`) the environment `SIMRUN_*` and the commands of a pod (`simrun.podspec`) and the CWL document of a run (`simrun.cwl`) |
| `simrun-wasm` | `simrun-core` in the browser for the web app: `wasm32-unknown-unknown` with `wasm-bindgen`, the class `Simrun` of the manifests of a service with `validate`, `validateYaml`, `estimate`, `workflowYaml`, `plan`, `taskTypes` and `browserTasks` (which implementation of each task runs in the browser, or why none does: `browser.rs`) and `taskPlans` (which tasks have a plan and which module of the page plans each before a submission), the client of the API of `simrun-client` (`errorDetail`, the message of a refusal as the command line gives it, `submissionBody`), and `pythonJson` (JSON as python's `json.dumps` writes it, `simrun_core::pyjson`), JSON text in and out |
| `simrun-unit` | the unit ABI `simrun.unit/1` ([Unit ABI](unit-abi.md)): its messages, the native trait of an implementation (`Units`, `Instance`, `TaskFs`) and, with the feature `guest`, the exports of a `wasm32-wasip1` unit module (`export_units!`) |
| `simrun-unit-example` | `demo.squares` as a unit implementation: native in the harness and a unit module, the template of a module and the example of the conformance kit |
| `simrun-exec` | the Rust harness: the carriers (native, wasm in wasmtime, serve, command, the python bridge), the host services, the ledger on a filesystem, cgroup v2 and the memory of a worker, the entries of `simrun-worker`, `simrun-merge` and `simrun-exec` and the conformance kit |
| `simrun-backend-local` | the local backend (`simrun.service.local_backend`): the tasks of the runs as processes of the Rust harness on this machine, cores shared across runs, `docker run` for `command` tasks, retries of a stop, pid files and orphans, the venv of a run with snapshots; its tests build the harness binaries (`cargo build -p simrun-bin --bins`, or `SIMRUN_HARNESS_BIN`) and compare the outputs of a native and a wasm task with the ones of the python backend |
| `simrun-backend-argo` | the cluster backend (`simrun.argo` and `simrun.service.argo_backend`) without its I/O: the Argo workflow of a run as JSON, the manifest Hera writes (`to_argo`: `<task>-w0`, `<task>-extra`, `<task>-merge`, the retry strategy and the `podSpecPatch` of the retry memory, the Kueue labels and priorities, the mounts, reservations and groups, `label_value`), the status of a workflow from the nodes of its DAG (`workflow_status`: the phases of a retried node, the failed attempts with their exit codes and kills for memory), the quantities of Kubernetes as the python client reads them, the requests of a pod, the nodes of the planner of the worker nodes and the pods of a cluster, the placements of the pods of the runs, the pods of the logs of a task, the patches of a reservation (the taint and the label `simrun/reserved`), the URL of the manifest of an image in the registry, the Job of `buildctl` and the `ConfigMap` of its build context; and `kube`, its I/O: the `ArgoBackend` over kube-rs, a runtime of its own on which the synchronous calls of the trait `Backend` run while their caller waits, the watch of the workflows of the runs, the pods, their logs, the nodes, the reservations, the BuildKit Jobs and the registry (`tests/kube.rs` against an API server in memory) |
| `simrun-service` | the service: the HTTP API of `simrun.service.app` in axum (`api`, every route with the bodies, status codes and refusals of the python service, and the WebAssembly modules of the `wasm` implementations of its manifests at `/task-types/{name}/modules/{file}`, which the python service does not have), tokens and identities, `ServiceSettings`, the registry of the task types of the service (the built-in types, the manifests of `SIMRUN_TASK_TYPES` and `share/simrun/task-types/`, the python plugins of its python, the units a python type counts through `python -m simrun.unit_serve`), the edit sessions, the snapshots of uploads, compare, the records with their index, the learned resources, the controller, the environments of the runs (`environment`, `simrun.environment`: the lock of `uv lock` in a writable shadow tree against the snapshots, the build requirements with the pins of `build_constraints.txt`, the Dockerfile and the name of an image), the submission (the environment of a run with a model project, its image built once through the backend, the workflow) and the local service of a project (`local`, `.simrun/`, see [Local mode](local.md#the-rust-service)) |
| `simrun-client` | the client (`simrun.client` and `simrun.snapshot`): the calls of the API over HTTP (ureq) with the retries of `wait`, the event stream of a run and the uploads of snapshots (`missing`, the tar of the lacking files, sent again after a 409 and once after a file changed), the snapshots of working trees with git (`git`: the scan, the provenance and a snapshot into a store mounted here, with the names, manifests, patches and hashes of the python client) and their assembly in a store (`snapshot`, which the service uses for uploads), the plan of the tasks of the types installed here (`plan`: the registry of the harness, a python type through `python -m simrun.unit_serve` in the working tree of the model, the others through their carriers) and the local service of a project as a client finds and starts it (`local`, `ensure_local`, `stop_local`); without the feature `native` only the protocol of the API (`api`: the routes, the bodies, the message of a refusal, the events of a stream) |
| `simrun-cli` | the command line (`simrun.cli`, clap): every command and option, `--json` as the python one prints it, the tables and lines of rich (`rich`, `render`: its widths, wrapping and justification, checked by the goldens `tests/data/output.json` of the python command line), the live view of a run, `simrun edit` (`edit`) |
| `simrun-mcp` | the MCP server on stdio (`simrun.mcp`): the tools as FastMCP lists them (`data/tools.json`, a golden of the python server), the answers with `store`, the refusals as `{"error", "status"}` |
| `simrun-bin` | the binaries and the wheel `simrun-bin` (maturin, `bindings = "bin"`, see [the wheel simrun-bin](#the-wheel-simrun-bin)): `simrun-worker`, `simrun-merge`, `simrun-exec` (the harness, the default, `SIMRUN_HARNESS=python` hands a task to the python one), `simrun-local` (the local service, the default, `SIMRUN_LOCAL_SERVICE=python` runs the python one), `simrun-cli` (the command line), `simrun-mcp-server` (the MCP server) and `simrun-abi` (the conformance kit); its tests run the binaries on task directories with every carrier and the kit on the example module and on faulty ones; `simrun-serve`, the service of a cluster (`simrun_service::cluster`: the settings of `SIMRUN_CONFIG`, the backend of the setting `backend`, the Argo one by default, see [the Rust service](service.md#the-rust-service)) |

```bash
cargo fmt --all                                         # format
cargo clippy --workspace --all-targets -- -D warnings   # lints, pedantic (workspace.lints of Cargo.toml)
cargo test --workspace                                  # the unit tests and the parity tests

# the example unit module and the conformance kit (the tests build the module themselves)
cargo build --target wasm32-wasip1 --profile unit -p simrun-unit-example
cargo run -p simrun-bin --bin simrun-abi -- check target/wasm32-wasip1/unit/simrun_unit_example.wasm --settings '{"n": 5}'

# the tests with the binaries of the checkout, the defaults (`uv sync` installs the wheel of the checkout
# as well, which `SIMRUN_HARNESS_BIN` overrides), and with the python fallback
cargo build -p simrun-bin && SIMRUN_HARNESS_BIN=target/debug uv run pytest
SIMRUN_HARNESS=python SIMRUN_LOCAL_SERVICE=python uv run pytest

# the parity of the Rust harness with the python one, the contract of the Rust local service with the
# python one (the same requests to both) and the tests of --local over both services
SIMRUN_HARNESS_BIN=target/debug uv run pytest tests/test_rust_harness.py tests/test_rust_service.py tests/test_local.py tests/test_cli_local.py

# the module of the web app into frontend/packages/simrun-core/src/pkg (cargo, then wasm-bindgen-cli of the
# version of Cargo.lock: cargo install wasm-bindgen-cli --version <version> --locked) and its parity tests in node
(cd frontend && npm run wasm)
node crates/simrun-wasm/tests/parity.mjs frontend/packages/simrun-core/src/pkg
```

Heavy builds are capped in memory on a workstation, e.g. `systemd-run --user --scope -q -p MemoryMax=24G -p MemorySwapMax=0 -- cargo test --workspace`.

**macOS.** The workspace builds and its tests pass on macOS (arm64 and x86_64) for the local mode (the command line, the local service, the harness, the MCP server, `simrun-abi`; the service of a cluster and the Argo backend only compile): the code of Linux is gated with `#[cfg(target_os = "linux")]`, so macOS has no cgroup (no limit, no usage, no kills of the out of memory killer), reads the process tree, CPU time and memory (the physical footprint) of a worker, the start and command line of a process and the memory of the machine through libproc and sysctl (`simrun_exec::darwin`, the one module with unsafe code) and pins no process to CPUs. The job `rust tests (macos)` of `ci-cd.yml` runs the tests on `macos-15` and `macos-15-intel`, and the job `wheels` builds the wheels of macOS natively (without zig) and runs `examples/squares.yaml` on the Rust service and harness (the python fallback is Linux only); the release does not publish them yet.

**Parity with the python implementation.** The Rust core gives the same refusals with the same messages and the same plans as the python implementation. `scripts/rust_parity.py` runs the python implementation on a corpus and writes its answers, the goldens, into `crates/simrun-core/tests/data/parity/`: the YAML of the examples, of the smoke workflows and of the documentation and YAML edge cases (`yaml.json`), the cases of `tests/test_workflow.py` and every field of a workflow changed to a palette of values (`workflows-*.json`, the answer of `/validate` and of `load_workflow`), every setting of every task type changed to the palette (`settings/<type>.json`, the errors and the dump of the settings model), the cases of `tests/test_planner.py` and a seeded sweep of random plans (`planner.json`), the views of `/task-types` (`views-*.json`), the YAML `/workflows/yaml` writes of the workflows of the corpus and of settings of many texts and values (`workflow-yaml.json`), the resolution of seeded observations and the keys of settings of the learned resources (`resources.json`) the answers of `/estimate` and `/estimate/context` of the service on the fake backend for three clusters (`estimate.json`) the environment and the commands of `simrun.podspec` over records, tasks, types and shapes (`podspec.json`) and the CWL documents of `simrun.cwl.to_cwl` and its refusals over the runs of the Argo goldens and of `tests/test_cwl.py` (`cwl.json`, compared by `crates/simrun-core/tests/cwl.rs`); the outputs of `demo.squares` run by the python local backend go to `crates/simrun-backend-local/tests/data/squares.json`. The goldens of the Argo backend go to `crates/simrun-backend-argo/tests/data/`: the manifests of `to_argo` and its refusals over the runs of `tests/test_argo.py` and a seeded sweep of runs (split tasks of 1, 2 and 8 pods with and without the merge node, unsplit plugin types, `command` tasks with staged inputs, reserved nodes, groups, GPUs, scratch, priorities, the python harness, sources with snapshots; `workflows.json`), the label values (`labels.json`), the statuses of the workflows of `tests/service/test_argo_backend.py` and a seeded sweep of DAGs, retries and failed attempts (`status.json`), the requests of pods over the quantities of Kubernetes (`requests.json`), the nodes of the planner of a node (`nodes.json`) and of a cluster (`cluster-nodes.json`), the placements of pods (`placements.json`), the pods of the logs of a task (`logs.json`), the patches of `reserve` and `unreserve` (`reservations.json`), the URLs of manifests and the Jobs and `ConfigMaps` of builds (`images.json`) and the constants (`constants.json`); `crates/simrun-backend-argo/tests/parity.rs` compares them, without Hera. It also writes the files the core embeds, the JSON Schema of a workflow (`crates/simrun-core/schemas/workflow.schema.json`) and the manifests of the built-in types (`crates/simrun-core/manifests/`). `cargo test` (`crates/simrun-core/tests/parity.rs`) and the node test of the module compare the Rust implementation with the goldens; `tests/test_rust_parity.py` fails when a golden is out of date, so a change of the python implementation which changes an answer needs the goldens written again:

```bash
uv run python scripts/rust_parity.py            # write the goldens
uv run python scripts/rust_parity.py --check    # compare, exit 1 on a difference
```

The goldens of the task types of sbmlsim and their manifests (`crates/simrun-core/tests/data/manifests/sbmlsim/`, the manifests sbmlsim will ship) need sbmlsim installed, e.g. the environment of a checkout of sbmlsim with this checkout of simrun first on the path: `PYTHONPATH=src ../sbmlsim/.venv/bin/python scripts/rust_parity.py`. Without sbmlsim they are left as they are and not checked by `tests/test_rust_parity.py`; `cargo test` checks them always. What a validator of a pydantic model checks beyond its JSON Schema (`field_validator`, `model_validator`) is no part of a manifest and is left out of the goldens: a task type checks it in its `plan`.

`python -m simrun.manifest` writes the manifests of the installed python task types (`simrun.manifest.manifest_of`), the bridge of the python plugins of today to the Rust implementation.

**The module in the web app.** The module, its typed wrapper and the browser backend are the npm package `simrun-core` (`frontend/packages/simrun-core`, see [the package simrun-core](#the-package-simrun-core)). `npm run wasm` in `frontend/` (the script `scripts/wasm.mjs` of the package) builds `simrun-wasm` with the profile `wasm` (`opt-level = "z"`, LTO) into `CARGO_TARGET_DIR` or `target/`, writes the bindings of `wasm-bindgen --target web` without the name section into the gitignored `frontend/packages/simrun-core/src/pkg`, which vite bundles into `frontend/dist` (and the release into the wheel), and fails when the module grows past its budget of 1.25 MB (1.19 MB, 0.42 MB with gzip). It also builds the example unit module (`simrun-unit-example` for `wasm32-wasip1`, the profile `unit`) into `src/pkg/demo_squares.wasm` of the package, the native entry `demo.squares` of the browser backend, which a page fetches only when a run needs it (a budget of 450 KB, 400 KB, 133 KB with gzip). `npm run dev`, `build`, `test` and `typecheck` run it first. The web app loads the core once, when the Editor or the browser backend first needs it (`src/core.ts` of the package).

**The browser backend.** `frontend/packages/simrun-core/src/browser/` runs a workflow in the page ([Running in the browser](web-app.md#running-in-the-browser)): `executor.ts` (the coordinator: the runs, their records and files in the store, the tasks side by side, the ledger, the batches of units, the merge, resume and cancel), `worker-host.ts` and `unit.worker.ts` (a web worker with one instance, started by `worker.ts`), `unit.ts` (the exports of the ABI, the memory cap), `wasi.ts` and `memfs.ts` (the host of WASI preview 1 over files in memory), `store.ts` (OPFS, or memory), `ledger.ts` (the transitions of `simrun_core::ledger`, replaying `ledger.json` in its test), `services.ts` (the host services of the page), `archive.ts` (the zip of a download, the tar of an upload) and `formats.ts` (the records as pydantic writes them, their plans kept as the core wrote them); `src/stores/browser.ts` and `src/stores/targets.ts` of the web app connect it to the Executions and the Editor. Its vitest runs the example module in node, with workers in the same thread (`testing.ts`) and a store in memory, for 1, 2 and 8 workers, and checks the files against those of the local service. A page of the app is cross-origin isolated (the headers of `/ui/` of both services and of the dev server), so a unit which sleeps blocks its worker with `Atomics.wait`. `wasm-opt -Oz` (binaryen) makes it 7 % smaller but compresses worse with gzip, so it is not used; the Unicode tables of `regex` (about 230 KB) stay, since a pattern of a schema matches as pydantic's does.

**Parity of the harness.** The ledger of `simrun-core` (`ledger.rs`, a state machine over a store, with a store in memory) and the one on a directory of `simrun-exec` replay a seeded sequence of the transitions of the python ledger (`ledger.json` of `scripts/rust_parity.py`, every answer and the state after it). `tests/test_rust_harness.py` runs the same split task with the python and the Rust harness, and with both on one ledger, and compares the ledgers, the outputs byte for byte, the fields of the reports and the progress lines; it also runs the python bridge, the carrier `serve` of a python type (`python -m simrun.unit_serve`), the exit codes and `simrun-exec`. The integration tests of `crates/simrun-bin/tests/` run the binaries on task directories with every carrier and the conformance kit on the example module and on faulty ones (its setting `fault`). The smoke workflows run with the Rust harness with `uv run python tests/smoke/run.py --harness rust`.

**Parity of the state of the service.** The records of the runs (`simrun_core::store`) are written byte for byte as pydantic writes them (`model_dump_json(indent=2)`: the floats as pydantic writes them, the datetimes with their offset, naive ones without), a field the Rust code does not know is kept after the known ones. `records.json` of `scripts/rust_parity.py` holds a seeded corpus of records over many field values, texts pydantic reads but writes otherwise (other forms of datetimes, defaults left out, unknown fields) and the records the python service writes in the scenarios of its tests on the fake backend, each with its summaries, its row of the index and the `settings.json` and `provenance.json` of its tasks; `crates/simrun-core/tests/records.rs` and `crates/simrun-service/tests/records.rs` read every record and write it again. The index of the runs (`simrun_service::index`) and the learned resources (`simrun_service::resources`) keep the tables of the python service in the same SQLite file, and `crates/simrun-service/tests/python.rs` writes them with the python of `.venv` and reads them with Rust and the other way round. The controller (`simrun_service::controller`, `submission`, `logs`) runs the tests of `tests/service/test_controller.py` and `tests/service/test_index.py`, ported to `crates/simrun-service/tests/`, on the fake backend of `simrun_service::testing`, and the tests of `tests/service/test_api.py` which resolve, build and submit on the fake backend which runs images (`tests/submission.rs`).

**Parity of the environments.** `simrun_service::environment` locks as `simrun.environment` does, with `uv` of the `PATH` as a subprocess, and refuses with its messages; the pins of the build backends are `build_constraints.txt` of simrun, which `scripts/rust_parity.py` copies to `crates/simrun-service/data/` and the service embeds. `environment.json` of `scripts/rust_parity.py` holds the Dockerfiles and the image references of environments over requirements (with a dependency of git), python versions, system packages, base images, wheels and harness images, the base images of clusters, the normalised names of packages and constraints files; `crates/simrun-service/tests/environment.rs` compares them and runs the tests of `tests/test_environment.py` with a real `uv lock`, and runs the python and the Rust implementation on the same snapshots (the python of `.venv`) and compares the locks, the requirements, the Dockerfiles and the image references. The tests which lock pass without `uv`; the job `rust tests` installs it.

**The contract of the HTTP API.** The Rust service answers the requests of the python service with the same status, headers and bodies, the API of `frontend/src/api/openapi.json`, which the web app is typed with. `scripts/exchanges.py` runs scripted scenarios against the python service on its `FakeBackend` (the app of `create_app` on a socket of the machine, with the settings of a cluster: the tokens of the owner, the owner's agent, another person and their agent, four nodes of which one is reserved, the default image) and writes every request, its status, the headers `content-type`, `content-disposition` and `www-authenticate` and the body into `crates/simrun-service/tests/data/exchanges/<scenario>.json`, with the changes of the backend and of the store between the requests (a workflow started, finished or failed, an attempt killed, a pod placed, a log, the files a worker writes). The ids of runs, edit sessions and their requests are replaced by their order (`<run-0>`), the times by `<time>` and the directory of the service by `<root>`; a request names a run by its placeholder. The scenarios: every path and method of the document (`routes`: 401 without a token, 405 for a method of no route, 404), the read models, the validation and the estimates by every identity (`read_models`), runs from their submission to their end with the priorities of the identities, the reservations of nodes, the states the backend drives them to, the read models of a run, cancel, delete, cleanup, usage and compare (`runs`), the uploads of snapshots (`snapshots`), a service without a default image, a backend of one machine, the import of a run of the browser, an edit session answered by its command, and the event streams. `crates/simrun-service/tests/contract.rs` builds the Rust service with the settings of each recording over the `FakeBackend` of `simrun_service::testing`, replays every exchange and compares, and checks every answer against the response schema of `openapi.json` of its route and status (`jsonschema`, the references resolved against the components; a refusal `{"detail": <text>}` against the shape of a refusal); it also checks that the routes of the router (`simrun_service::api::route_table`) are the paths and methods of the document and that every operation of the document is recorded with a success and a refusal (but the modules of `wasm` implementations, which no python type has). What the Rust service answers differently by design is read in one place, `by_design` of the test: no `ctx` in an error of a validation, and of the text of a validation error of pydantic (the scan or the file list of an upload) the count, title, locations, messages and types, without the input and the link to the documentation of pydantic. `tests/test_exchanges.py` fails when a recording is out of date, so a change of an answer of the python service needs the recordings written again (about 25 s: the submissions of a scenario are a second apart, as the runs are listed by their ids, which begin with the second):

```bash
uv run python scripts/exchanges.py            # write the recordings
uv run python scripts/exchanges.py --check    # compare, exit 1 on a difference
cargo test -p simrun-service --test contract  # replay them against the Rust service
```

In continuous integration three jobs test the workspace in parallel: `rust lints` the format check and the lints (also of the module for `wasm32-wasip1`), `rust tests` the tests with cargo-nextest (the integration tests of `simrun-bin` build the example unit module and run the conformance kit on it) and the doc tests, `rust harness` the whole python test suite with the binaries of the job (`SIMRUN_HARNESS_BIN`), so the Rust harness and the Rust local service are the defaults, with the parity tests of the harness and of the local service (`tests/test_rust_harness.py`, `tests/test_rust_service.py` and the Rust variants of `tests/test_local.py` and `tests/test_cli_local.py`) among them; the test matrix runs the suite with `SIMRUN_HARNESS=python` and `SIMRUN_LOCAL_SERVICE=python`, the fallback. Each has a cache of its own (`Swatinem/rust-cache`), saved from `develop` only. A pull request which changes only files no Rust job reads (the documentation, the release notes, the web app, `deploy/`, the cluster and smoke tests, the other workflows, the markdown files at the root) skips them (the job `changes`); `tests` accepts the skip only then. The job `frontend` builds the module (`.github/actions/wasm`: the toolchain, the cache and the wasm-bindgen of `Cargo.lock`) and runs the node test of the goldens through it and then the checks of the web app. The debug builds compile cranelift and the other crates of wasmtime which compile a unit module with optimizations (`[profile.dev.package.*]` of `Cargo.toml`), which makes the tests which run a module several times faster.

## The package simrun-core { #the-package-simrun-core }

The core of the browser is the npm package [`simrun-core`](https://www.npmjs.com/package/simrun-core), for the web app and for other web pages (as sbmlsim-core ships `sbmlsim-core`): the module of `simrun-wasm` with its bindings (`src/pkg`, built by `npm run wasm`), the typed wrapper (`src/core.ts`, the entry `simrun-core`, with the types of the API of `src/types.ts` and `src/schema.d.ts`, generated from `openapi.json` by `npm run types`), the browser backend (`src/browser/`, the entry `simrun-core/browser` and each of its modules as `simrun-core/browser/<module>`) and the example unit module `demo_squares.wasm`. Its version is the version of simrun; `bump-my-version` moves it in `package.json` of the package and in `frontend/package-lock.json` (`tests/test_version.py`). The package lives in `frontend/packages/simrun-core`, a workspace of the npm project of the web app (`workspaces` of `frontend/package.json`), so `npm ci` in `frontend/` links it into `node_modules/simrun-core` and the app imports it like any other page does (`simrun-core`, `simrun-core/browser/executor`, ...). The app and its tests use the sources of the package, through the export condition `source` (`resolve.conditions` of `vite.config.ts`, `customConditions` of `tsconfig.json`), so the app needs no build of the package; vitest runs the tests of the package with those of the app, and `npm run typecheck` checks the package with its own `tsconfig.json`. A published package has the build in `dist/`: the modules as JavaScript with their declarations (`tsc -p tsconfig.build.json`), `pkg/` with the WebAssembly modules and the bindings, `schema.d.ts` and the license, made by `scripts/build.mjs`, the `prepack` of the package:

```bash
cd frontend
npm run package                                                         # simrun-core-<version>.tgz, npm pack of the workspace
node packages/simrun-core/scripts/check-package.mjs simrun-core-*.tgz   # the tarball in a project of its own
```

`check-package.mjs` installs the tarball into a new project in a temporary directory, runs `test/package/consumer.mjs` there, which imports `simrun-core` and `simrun-core/browser` as a page would, validates `examples/squares.yaml` with the core (the manifests of the golden `estimate.json`) and runs `demo.squares` with the browser backend in node (`MemoryStore`, `inProcessWorker`), and compiles `test/package/consumer.ts` with tsc against the declarations of the package. The job `frontend` runs both on every pull request, the job `npm` of a release before it publishes.

## The wheel simrun-bin { #the-wheel-simrun-bin }

The Rust binaries reach an installation of simrun through the wheel `simrun-bin` (`crates/simrun-bin/pyproject.toml`, maturin with `bindings = "bin"`), a dependency of simrun of the same version (`simrun-bin==<version>` of `pyproject.toml`; both move with `bump-my-version`, `tests/test_version.py`). It installs `simrun-worker`, `simrun-merge`, `simrun-exec`, `simrun-local` and `simrun-abi` into the `bin` of the environment; simrun has no console scripts of these names, and finds the binaries by the files of the installation of the wheel (`simrun.worker.installed_bin`), `SIMRUN_HARNESS_BIN` overrides them. In the environment of a checkout the wheel is built from the workspace: `[tool.uv.sources]` of `pyproject.toml` names `crates/simrun-bin`, so `uv sync` builds it with maturin (release, about a minute after a change of a crate, which the `cache-keys` of its `pyproject.toml` notice) and installs it; `uv sync --no-install-package simrun-bin` leaves it out, and the python harness and the python local service run then.

The release publishes the wheels for linux x86_64 and aarch64, `manylinux_2_28` and `musllinux_1_2` (the binaries linked statically with musl, for Alpine and other images without glibc), and the sdist, built by the job `wheels` of `ci-cd.yml` with maturin and zig on a runner of each architecture:

```bash
uvx --from "maturin[zig]==1.16.0" maturin build --release --locked --zig \
    --compatibility manylinux_2_28 --manifest-path crates/simrun-bin/Cargo.toml --out dist
uvx --from "maturin[zig]==1.16.0" maturin build --release --locked --zig \
    --target x86_64-unknown-linux-musl --compatibility musllinux_1_2 \
    --manifest-path crates/simrun-bin/Cargo.toml --out dist   # rustup target add x86_64-unknown-linux-musl
```

The job installs each wheel and runs its binaries: a manylinux wheel with simrun of the checkout (`uv pip install --no-sources --find-links dist .`), which runs `examples/squares.yaml` on the Rust local service and the Rust harness and on the python ones, a musllinux one in an Alpine container. It runs on a push to `develop` and on a tag for every platform, and for a pull request which changes the Rust workspace or the packaging (`crates/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `pyproject.toml`, `ci-cd.yml`) for x86_64 manylinux only; the cache of each build is saved from `develop`. The job `plain install` installs simrun without simrun-bin (an override whose marker never holds), since no index has the binaries of a version before its release.

## Linting and formatting

Linting and formatting use [ruff](https://docs.astral.sh/ruff/):

```bash
ruff check     # lint
ruff format    # format
```

The rules are in `.ruff.toml`; among them the docstring rules (`D`, google convention), which are enforced for the package and not for `tests/`, and the rules of logging calls (`G`): library code logs with lazy `%s` formatting rather than f-strings.

## Type checking

Type checking is performed with [ty](https://docs.astral.sh/ty/):

```bash
uv run ty check
```

ty resolves the imports in the environment of the project, which `uv sync --extra dev` creates; the `ty` check of continuous integration runs the same command and the pre-commit hook runs it on every commit. The configuration lives in `[tool.ty]` in `pyproject.toml`. Warnings are treated as errors, so the codebase is kept free of diagnostics. Suppress an unavoidable diagnostic with a rule specific `# ty: ignore[rule-name]` rather than a blanket comment.

## Documentation

The documentation is built with [Zensical](https://zensical.org/), the static site generator of the Material for MkDocs authors. The sources are markdown files in `docs/`, the site is configured in `zensical.toml` in the repository root. Nothing rendered is committed: the site is built by the `documentation` workflow on every push and published to [matthiaskoenig.github.io/simrun](https://matthiaskoenig.github.io/simrun) from the `develop` branch.

Build the site into `site/`, strict as continuous integration builds it, i.e. a warning fails the build:

```bash
uv run zensical build --clean --strict
```

For writing, the preview rebuilds on save:

```bash
uv run zensical serve
```

The API reference is rendered from the docstrings by [mkdocstrings](https://mkdocstrings.github.io/); a page in `docs/api/` only contains the module directive:

```markdown
# ledger

::: simrun.ledger
```

Docstrings are therefore the place to document functions and classes, the markdown files provide the narrative around them. Adding a module to the reference means adding such a page, an entry to `nav` in `zensical.toml` and a row of `docs/api/index.md`. Markdown carries no hard line wraps: a paragraph, a list item or a table row is a single line.

### Files for agents { #files-for-agents }

Agents and language models read markdown, not rendered html. `scripts/llms_txt.py` writes the files of the [llms.txt convention](https://llmstxt.org/) into the built site, i.e., [llms.txt](https://matthiaskoenig.github.io/simrun/llms.txt) as an annotated index of all pages, [llms-full.txt](https://matthiaskoenig.github.io/simrun/llms-full.txt) with the complete documentation in a single file, and the markdown of every page next to its html. The markdown of the API reference is generated from the docstrings with `inspect`, since the pages themselves only contain the mkdocstrings directive.

```bash
uv run zensical build --clean --strict
uv run python scripts/llms_txt.py
```

The `documentation` workflow runs both steps, so the files are regenerated with every push. `docs/robots.txt` points crawlers at the sitemap and at these files.

## Release

A release is made from `develop`. Since `develop` only accepts pull requests, the release is prepared on a branch and tagged once that pull request is merged:

1. branch off `develop`: `git switch -c release/x.y.z develop`
2. write the release notes for the version in `release-notes/x.y.z.md` and add them to `docs/release-notes.md`
3. make sure everything passes: `tox run-parallel`, `ruff check`, `uv run ty check`
4. check the version bump: `uvx bump-my-version bump [major|minor|patch] --dry-run -vv`
5. bump the version: `uvx bump-my-version bump [major|minor|patch]`, which updates `src/simrun/__init__.py`, `CITATION.cff`, the version of simrun-bin (`crates/simrun-bin/pyproject.toml` and `Cargo.toml`) and the dependency of simrun on it, the version of the npm package simrun-core (`frontend/packages/simrun-core/package.json` and `frontend/package-lock.json`), the deployment, and `uv.lock` and `Cargo.lock` with `uv lock` and `cargo update --workspace --offline` (its `pre_commit_hooks`), and commits. It does not create the tag; a squash or rebase merge would rewrite the commit and leave the tag behind on a commit which is not part of `develop`
6. push the branch, open the pull request against `develop` and merge it once the checks are green
7. tag the merged commit on `develop` and push the tag:

    ```bash
    git switch develop
    git pull
    git tag x.y.z
    git push origin x.y.z
    ```

    This starts the `CI-CD` workflow, which checks that the tag is the version of the package, builds the sdist and the wheel of simrun and the wheels and the sdist of simrun-bin (the job `wheels`), publishes simrun-bin and then simrun to [PyPI](https://pypi.org/project/simrun/), creates the GitHub release from `release-notes/x.y.z.md` and fast-forwards `main` to the tagged commit; after the release the job `npm` packs the npm package simrun-core of the tag, checks the tarball and publishes it to [npm](https://www.npmjs.com/package/simrun-core) with provenance. It does not run the test matrix again: the merge into `develop` ran it on the same commit, and the job `tested on develop` waits for that run and stops the release unless it passed, so the tag can be pushed right after the merge. Next to it the tests on the k3d cluster run on the tag, and the release waits for them. Check the version before pushing, a tag cannot be moved or deleted afterwards.

    The wheel and the sdist contain the built web app in `simrun/web`, which `simrun serve --local` serves: the job builds `frontend/` (with its WebAssembly module, which needs the Rust toolchain and the wasm-bindgen of `Cargo.lock`, see [the module in the web app](#rust-workspace)) and copies `frontend/dist` to the gitignored `src/simrun/web` before the build (`artifacts` of `pyproject.toml`). A package built without it has no web app, and a checkout serves `frontend/dist` once built. To build the package with the web app locally:

    ```bash
    (cd frontend && npm ci && npm run build)
    rm -rf src/simrun/web && cp -r frontend/dist src/simrun/web
    uvx hatch build
    ```

8. test the installation from PyPI in a fresh environment:

    ```bash
    uv venv --python 3.14
    uv pip install simrun
    .venv/bin/simrun-local --help   # the binaries of simrun-bin
    ```

9. once Zenodo has archived the release, update the citation information, i.e., `date-released` and `doi` in `CITATION.cff` and the DOI badge and the citation of `README.md` and `docs/index.md`. `bump-my-version` only updates the version, not the date and the DOI, which are only known after the release. These changes go in through a pull request like everything else

### PyPI, npm and Zenodo

The package is published with [trusted publishing](https://docs.pypi.org/trusted-publishers/): the job `release` runs in the GitHub environment `pypi` with the permission `id-token: write`, and PyPI accepts the distributions of this workflow without a token. The publisher is registered on PyPI for the projects `simrun` and `simrun-bin`, each with the owner `matthiaskoenig`, the repository `simrun`, the workflow `ci-cd.yml` and the environment `pypi` (for a new project as a pending publisher, which its first upload turns into the project).

The npm package `simrun-core` is published with the [trusted publishing of npm](https://docs.npmjs.com/trusted-publishers) as well: the job `npm` of `ci-cd.yml` runs in the GitHub environment `npm` with the permission `id-token: write` and runs `npm publish --provenance --access public` (npm 11.5.1 or newer, which the job checks), without a token. The trusted publisher of the package on npmjs.com (its settings, **Trusted publishing**, GitHub Actions) names the owner `matthiaskoenig`, the repository `simrun`, the workflow `ci-cd.yml` and the environment `npm`. npm configures a trusted publisher only for a package which exists, unlike the pending publishers of PyPI, so the first version of a package is published by hand by its owner, once; a version which is on npm already is not published again by the job.

[Zenodo](https://zenodo.org) archives every GitHub release of the repository with the metadata of `.zenodo.json` and gives it a DOI; the first release creates the concept DOI, which stands for every version and goes into the badge and the citation.
