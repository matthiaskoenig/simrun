# Service

The service is the HTTP API which the command line, the MCP server, the web app and scripts call, and the controller behind it, which runs the submissions in the background and follows the workflows of the runs. It is the binary `simrun-serve` of the wheel (`crates/simrun-service`, `crates/simrun-backend-argo`) and runs in the cluster as the Deployment `simrun` of `deploy/cluster/simrun.yaml`, the command of its image:

```bash
SIMRUN_CONFIG=/etc/simrun/settings.yaml simrun-serve --host 0.0.0.0 --port 8000 --python /opt/venv/bin/python
```

`simrun serve` (without `--local`) runs it as well. It reads the settings of `SIMRUN_CONFIG`, runs the python task types of the plugins of its `--python` (their units counted by `python -m simrun.unit_serve` and their settings validated by the JSON Schema of their manifests, as the [local service](local.md#the-service) does) and talks to the cluster with kube-rs (the service account of the pod, else `KUBECONFIG`). The setting `backend` names the backend: `argo` (Argo Workflows, Kueue and BuildKit, the default), `local` (the processes of this machine) or `fake` (one in memory, which the test of the image of the service uses); the python names of simrun 0.5 (`simrun.service.argo_backend:backend`, `simrun.service.local_backend:backend`, `simrun.testing:FakeBackend`) are read as these, another name is refused.

## The python service of simrun 0.5

Up to simrun 0.5 the service of a cluster was a python service (FastAPI); since 0.6 it is `simrun-serve`, and the python service is retired. Both have the same API, settings, tokens, records, index and learned resources, so either takes up the runs of the other on one store. A cluster which needs the python service again runs the image and the manifests of the tag 0.5.0 (`deploy/cluster` and `deploy/service/Dockerfile` of 0.5.0, the image `simrun-service:0.5.0` with `SIMRUN_SERVICE=python`, and the settings of 0.5.0, which name the wheel `simrun-bin` beside the one of simrun) on the same store, see [Cluster deployment](deployment.md). The fallback is kept for the release 0.6, until the service of Rust has run on the cluster for a week.

## Authentication

Every route needs a bearer token of the tokens file, a YAML mapping of token to identity:

```yaml title="tokens.yaml"
<token of a person>: {name: mk, kind: person}
<token of an agent>: {name: fit-agent-1, kind: agent, owner: mk}
```

The identity of the token is recorded with the run and decides its priority: the owner of the cluster and the owner's agents get `owner`, other people `standard`, their agents `agent`. The service has no documentation routes, which would answer without a token.

## Endpoints

| method and path | what it does |
| --- | --- |
| `POST /validate` | validate a workflow against the known task types; `{ok, errors}` |
| `POST /estimate` | the resources, the plan and the expected seconds of every task of a submission |
| `POST /runs` | submit a workflow with the provenance of its sources; returns the run in the state `submitting` (201) |
| `GET /runs` | the runs, filtered by `group`, `owner`, `agent` and `state` |
| `GET /runs/{run}` | the record of a run |
| `POST /runs/import` | take a run computed elsewhere (the browser) into the store, so it is listed and served as every other run: an uncompressed tar (`Content-Type: application/x-tar`) of `run.json`, the record of a run which ended (`succeeded`, `failed`, `cancelled`) with an id `YYYYMMDD-HHMMSS-<6 hex>`, and the directories `tasks/<task>/` of the tasks of its workflow with the layout of the store (settings, provenance, `out/`, `units/`, `workers/`, `logs/` with `logs/index.json`, `progress.jsonl`); returns its summary (201). The run gets the identity and the priority of the token, as a submission; it has no workflow (`backend_name` null), nothing pending, and the controller does not follow it. The record keeps the backend which ran the run (`backend`), and a record which names none, as the web app of simrun 0.6.1 and before wrote it, gets `browser`. 422 for a member which is not a regular file or a directory, a path which is not relative, two members of one path, a member outside `run.json` and the directories of the tasks, a pid file, a record which is not valid, not a run id or not ended; 409 for a run the store has, 413 above `max_upload_bytes`. It is unpacked into a hidden directory below `runs/` and renamed into place, so a run appears complete or not at all |
| `GET /me` | the identity of the token |
| `GET /backends` | the backends which run the runs of the service, `{name, kind}` with the kind `local` (this machine) or `cluster`; the web app offers them beside its own, the browser |
| `GET /task-types/{name}/modules/{file}` | the WebAssembly module (`application/wasm`) of a `wasm` implementation of a task type whose `module` is `file`, a path relative to its manifest (which `/task-types/manifests` lists), for the browser; 404 for any other file. The python service has no `wasm` implementations and answers 404 |
| `GET /servers` | the servers of the cluster with their reservation, the cores and memory the scheduler gives the pods of runs (allocatable less the requests of other pods) and the pods of runs on them with their requests |
| `GET /events` | server-sent events: `runs` (the runs, filtered as `GET /runs`, with owner and workflow) and `servers`, each when it changed |
| `GET /runs/{run}/events` | server-sent events: `run` (the record), `progress` and `workers` of a run, each when it changed; it ends after a run ended |
| `GET /runs/{run}/tasks/{task}/workers` | the workers of a task: server, state, attempts, processes, memory and units |
| `GET /runs/{run}/wait` | a long poll: the summary once the run ended or after `timeout` seconds (60, at most 300) |
| `GET /runs/{run}/progress` | the progress of every task: the counts of its ledger and its first and last progress lines |
| `GET /runs/{run}/logs/{task}` | the logs of the pods of a task as text, the last `tail_lines` of each (300, 0 for all) |
| `GET /runs/{run}/outputs/{task}` | the output files of a task, paths relative to the store |
| `POST /snapshots/{name}/missing` | the paths of a file list (path, mode, `sha256` or `link`) whose content the latest snapshot of a source lacks; 413 above 64 MiB |
| `POST /snapshots/{name}` | write a snapshot from a multipart body: `scan` (the git state and the file list as JSON) and `files` (a tar of the missing files); new files are renamed into the snapshot, files and directories keep their modes; 422 for a path outside the tree, a link out of it, a file mode beyond read and execute, a member which is not a listed regular file or a hash which does not match, 409 when the store lost a content meanwhile, 413 above `max_upload_bytes` |
| `POST /runs/{run}/cancel` | cancel a run |
| `DELETE /runs/{run}` | remove an ended run and the snapshots nothing refers to |
| `POST /cleanup` | remove the runs which ended more than `older_than_days` ago, of a `group` or only failed ones (`failed_only`), `dry_run` lists them |
| `GET /usage` | the bytes of the store per group and run |
| `POST /compare` | the provenance and the summaries of the tasks of runs side by side |

`crates/simrun-client` is the client of these endpoints, which the command line and the MCP server use. The document of the API is `frontend/src/api/openapi.json`, from which the web app is typed (`npm run types`); the contract tests of the service (`crates/simrun-service/tests/contract.rs`) check its routes against the paths and methods of the document and its answers against the schemas, so a change of the API changes the document with it, by hand.

## Settings

The service reads a YAML file named by `SIMRUN_CONFIG`:

| setting | meaning |
| --- | --- |
| `store` | the root of the run store, `/store` in the pod |
| `db` | the SQLite file of the learned resources and the index of the runs, on a local volume |
| `tokens` | the YAML file of the tokens, see above |
| `owner` | the person who owns the cluster: their runs and their agents' get the top priority |
| `cluster` | the cluster, see below |
| `poll_s` | seconds between two reconciliations of the controller when no change of a workflow woke it before (5) |
| `events_poll_s` | seconds between two checks of an event stream (0.5) |
| `events_max_s` | seconds after which an event stream ends and the client connects again (300) |
| `default_image` | the image of a run whose model has no `pyproject.toml` |
| `simrun_wheel` | the wheel simrun (the harness of the pods and the python package of the plugins) the images of the environments install |
| `harness_image` | the image of the registry with the wheel in `/opt/simrun/` (the image of the service), which a build of an image of an environment copies it from |
| `python` | the python of the images of the environments (3.14) |
| `build_constraints` | the pinned versions of the build backends, `crates/simrun-service/data/build_constraints.txt` (built into the service) by default |
| `backend` | the backend, `argo` (the default), `local` or `fake` |
| `max_upload_bytes` | the largest body of an upload of a snapshot (2 GiB); the upload is spooled to the temporary directory of the service (`TMPDIR`, else `/tmp`) before it is checked, so that directory must hold this much for every concurrent upload |
| `web` | the directory of the built [web app](web-app.md), served at `/ui/` without a token; `/opt/simrun/web` in the image of the service, `null` for no `/ui/` |

`cluster`, the configuration of the cluster:

| setting | meaning |
| --- | --- |
| `registry` | the registry inside the network, as the nodes and BuildKit name it in image references |
| `registry_url` | the API of the registry as the service reaches it, `http://<registry>` by default |
| `base_image` | the base image of the images of the environments, uv and the python of the service; a repository of the registry by default (`astral-sh/uv:0.13.7-python3.14-trixie-slim@sha256:...`), which the registry mirrors with its digest |
| `system_packages` | the Debian packages the images of the environments install on the base image, the shared libraries which wheels link but do not bundle (`[libexpat1]`, which python-libsbml needs) |
| `namespace` | the namespace of the workflows and their pods (`simrun`) |
| `local_queue` | the Kueue LocalQueue of the pods (`simrun`) |
| `store_claim` | the PersistentVolumeClaim of the run store (`simrun-store`) |
| `store_mount` | the path of the run store in a pod (`/store`) |
| `scratch_path` | the local scratch, a hostPath on the local disk of a node (`/scratch`) |
| `service_account` | the service account of the pods of the workflows (`simrun-workflow`) |
| `buildkit` | the address of the BuildKit daemon (`tcp://buildkitd.simrun:1234`) |
| `buildctl_image` | the image of the job which sends a build to BuildKit |
| `grace_s` | the seconds a worker has to stop after SIGTERM (60) |
| `ttl_after_finished_s` | the seconds a finished workflow is kept (86400) |
| `pod_start_s` | about the seconds from the creation of a pod to its first unit; a split task gets a further pod only while every pod has at least this much work (10), see [Split modes](concepts.md#split-modes) |

To raise a pin of the build backends, point `build_constraints` at a file of your own (or edit `crates/simrun-service/data/build_constraints.txt` for a release) and redeploy the service; the images of the models which use the backend are built again.

## Environment variables

| variable | read by | meaning |
| --- | --- | --- |
| `SIMRUN_URL` | command line, MCP server | the address of the service |
| `SIMRUN_TOKEN` | command line, MCP server | the token of the person or the agent |
| `SIMRUN_STORE` | command line, MCP server | optional: the run store as mounted on the machine of the client, which then writes the snapshots itself instead of uploading them |
| `SIMRUN_CONFIG` | service | the YAML file of the settings |
| `SIMRUN_PYTHON` | command line, MCP server, services, harness | the python of the python task types, see [Installation](installation.md#the-python-of-the-plugins) |
| `KUBECONFIG` | service | the cluster outside of a pod; in the pod the service account |
| `SIMRUN_TASK_DIR`, `SIMRUN_TASK_TYPE`, `SIMRUN_INPUTS`, `SIMRUN_STAGE`, `SIMRUN_EDITABLE`, `SIMRUN_SCRATCH`, `SIMRUN_PROVENANCE`, `SIMRUN_MEMORY_BASE_GB`, `SIMRUN_MEMORY_PER_WORKER_GB`, `SIMRUN_WORKER`, `SIMRUN_ROLE`, `SIMRUN_ATTEMPT`, `SIMRUN_STALE_S`, `SIMRUN_MERGE`, `SIMRUN_NODE`, `SIMRUN_CORES`, `SIMRUN_MEMORY_LIMIT_GB` | pods | the environment of the harness of a pod, set by the workflow (`simrun_core::podspec`), see [Unit ABI](unit-abi.md); `SIMRUN_CORES` caps the cores of a worker and `SIMRUN_MEMORY_LIMIT_GB` is its memory limit without one of its cgroup (the local backend sets both, a pod has the quota and the limit of its cgroup) |
| `SIMRUN_K3D`, `SIMRUN_K3D_KEEP`, `SIMRUN_K3D_CLUSTER`, `SIMRUN_WHEEL` | tests | run the tests on the k3d cluster, keep it, the name of the cluster, a wheel built before, see [Testing](testing.md) |

## Submissions in the background

`POST /runs` validates and plans a run, writes its record in the state `submitting` and returns its id at once. The environment is resolved, the image built and the workflow submitted in the background, in a pool of the controller; a failure lands in the record (the run fails with the message). Two submissions of the same new environment build its image once. The service does not wait for the builds when it stops: a run submitting when the service stopped is resumed at its next start from its record (an image which was pushed is found, a reserved node kept, a workflow which was created taken as submitted).

## The controller

The controller reconciles whenever a workflow of a run changed (the backend watches the workflows; the local backend reports the start and end of every process) and every `poll_s` seconds otherwise: it reads the records of the live runs from the index, the states of their workflows from the backend, records the states of the tasks and the kills for memory, records the reports of the workers as resource observations once a task is final, keeps the logs of the pods in the store, and ends a run when every task is done or one failed. It keeps no state in memory, so a restarted service continues where the one before stopped. A release of a reserved node or a cancellation of a workflow which fails stays in the record and is retried at the next polls.
