# simrun-bin

The Rust binaries of [simrun](https://pypi.org/project/simrun/), a runner of simulation workflows on a small k3s cluster with Argo Workflows and Kueue, for people and agents. simrun depends on the simrun-bin of its own version; install simrun, not this wheel.

- `simrun-worker`, `simrun-merge`, `simrun-exec`: the harness of a task (the pods of the cluster and the processes of the local backend), with the carriers of the unit ABI `simrun.unit/1` (native, WebAssembly in wasmtime, serve, command) and the python bridge to the task types of python plugins.
- `simrun-local`: the local service of a project directory (`simrun serve --local`).
- `simrun-cli`: the command line (`simrun`).
- `simrun-mcp-server`: the MCP server on stdio (`simrun-mcp`).
- `simrun-abi`: the conformance kit of a unit module.

`SIMRUN_HARNESS=python` runs the python harness of simrun instead, `SIMRUN_LOCAL_SERVICE=python` the python local service. Linux only (x86_64 and aarch64). The documentation is at https://matthiaskoenig.github.io/simrun, the sources at https://github.com/matthiaskoenig/simrun (`crates/`).
