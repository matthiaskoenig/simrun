# Local mode

The local mode runs a workflow on this machine, without a cluster, a registry or a mounted store. It is the same service, planner, harness, records and [web app](web-app.md) as on the cluster, with a backend which runs the tasks as processes. The time of a run is the time of its processes plus a fraction of a second per task.

```bash
pip install simrun
simrun submit fit.yaml --source model=. --local
simrun outputs <run> <task> --to results
```

## The switch

`--local` on a command makes it talk to the local service of the current directory instead of `SIMRUN_URL`; no environment variable is needed. It is accepted by `submit`, `estimate`, `wait`, `status`, `list`, `logs`, `outputs`, `cancel`, `compare`, `cleanup`, `usage` and `edit`. Without `--local` the same command runs on the cluster, see [Command line](command-line.md).

`submit --local` waits for the run by default and prints a live line per task on a terminal and plain lines otherwise; it exits like `wait` (0 if the run succeeded, 1 if it failed or was cancelled, 2 on `--timeout`). `--no-wait` returns at once with the run, as on the cluster.

## The service of a project

The local service keeps everything in `.simrun/` of the current directory, like `.venv`: `store/` (`runs/`, `snapshots/`), `scratch/`, `envs/` (the environments of the runs with `--snapshot`), the index `simrun.sqlite`, the generated tokens `tokens.yaml`, `service.json`, `service.log` and a `.gitignore` of everything, so none of it lands in git. It listens on `127.0.0.1` on a free port only.

A `--local` command starts the service in the background when none runs, waits for its `service.json` and uses it. The service exits after 30 minutes without a request and without a live run, and a stopped service is started again by the next command. The service runs the python, the simrun and the task types of the command which started it; `service.json` records them, and a command whose environment differs (another venv, a new or upgraded plugin, another simrun) restarts a service in the background which has no live run and no open request, else it warns and uses the running one. `simrun serve --local --stop` stops the service of the directory (its runs are cancelled) and waits for its end.

`simrun serve --local` runs the service in the foreground instead and prints its address; Ctrl-C, SIGTERM or SIGHUP cancels the runs and waits for their processes (up to 60 s, printing what it waits for), so no process of a run outlives a graceful stop. A service killed without its cleanup (SIGKILL, the out of memory killer) leaves the processes of its runs running; the next service of the directory kills them when it starts. One service runs per directory. See [serve](command-line.md#serve) for the file `service.json` and the check of the instance before the token is sent.

## The Rust service

The local service has two implementations: the Rust one (`crates/simrun-service`, the binary `simrun-local` of the wheel `simrun-bin`, which simrun depends on), the default, and the python one (`simrun.local`), the fallback. A `--local` command starts the Rust service in the background, and `simrun serve --local` runs it in the foreground in its own process; with `SIMRUN_LOCAL_SERVICE=python` both run the python service instead:

```bash
simrun submit examples/squares.yaml --local                            # the Rust service
SIMRUN_LOCAL_SERVICE=python simrun submit examples/squares.yaml --local   # the python one
```

The binaries are those of the installed wheel `simrun-bin` (found by the files of its installation, not on `PATH`), or of the directory `SIMRUN_HARNESS_BIN`, e.g. the ones of a checkout (`cargo build -p simrun-bin`, then `SIMRUN_HARNESS_BIN=$PWD/target/debug`). Without the binaries, as in an environment synced with `--no-install-package simrun-bin`, the service is the python one; `SIMRUN_LOCAL_SERVICE=rust` or a `SIMRUN_HARNESS_BIN` without `simrun-local` is refused then, another value of `SIMRUN_LOCAL_SERVICE` always.

The Rust service keeps the same `.simrun/` (the store, the index, the tokens, `service.json`, `service.lock` and `start.lock`), answers the same API with the same bodies and refusals, and has the same idle exit, `/local/instance`, `/local/stop` and end, so either service uses the files of the other, and `simrun serve --local --stop` stops either. The command passes it its python (`--python`, the python of the python task types, of their units and of the tasks), the environment `service.json` records (`--environment`: the python, the simrun version and the hash of the task types of the command), so a command of another environment restarts it as it restarts the python service, and the built web app (`--web`). The Rust service runs every task through the Rust harness, a python task type through its bridge to the python harness. The python service runs a task through the Rust harness as well when the binaries are installed (see [the Rust harness](unit-abi.md#the-rust-harness)), and through the python one with `SIMRUN_HARNESS=python`.

What differs from the python service: a validation error of a body or a parameter lists `type`, `loc`, `msg` and `input` of every error, without the `ctx` of pydantic; the refusal of an upload of a snapshot whose scan or file list is invalid names the location, the message and the type of every error, without its input and the link to the documentation of pydantic; the settings of a python task type are validated against the JSON Schema of its manifest, so a validator of its settings model which the schema does not hold is checked by the harness when the task runs, not at the submission; and the logs and the reports of a run are those of the Rust harness.

## The web app

The service serves the web app at `/ui/`: the Executions with live updates, and the Editor (`simrun edit --local`). The wheel ships the built app (`simrun/web`); a checkout serves `frontend/dist` once it is built, see [Development](development.md). The app asks for a token: the one in `.simrun/service.json`. The server strip shows this machine as the one server.

![The web app of the local service: a run of three tasks on this machine](images/executions-running.png)

## How tasks run

The `LocalBackend` of the service runs the pods of a run as processes of this machine:

- a split task is one coordinator process (`simrun-worker`) with the processes of its share of the cores (see below), which computes the units and merges them itself; there are no extra workers, and the plan (also of `estimate --local`) has one pod
- a task of a plugin type runs through `simrun-exec`, without an image: in the environment of the service, activated (its python first on `PATH`), and with the working tree of the model first on `PYTHONPATH`, as `python -m` in the checkout
- a `command` task runs its args directly by default, or in its image with `docker run` when the run is submitted with `--docker`; the run records which. The store and the scratch directory are mounted at the same paths
- a task starts when the tasks it reads from succeeded and its share of the cores and the memory of the machine is free; the waiting tasks of all runs of the service are admitted in the order of their submission, and a waiting task is `queued` (see [Shares of the machine](#shares-of-the-machine))
- a process stopped from outside (no exit code, 137 or 143) is retried as on the cluster, after a kill (137) with the retry memory per process, so the harness runs fewer processes; there is no memory limit per task, a process which takes too much is killed by the out of memory killer of the machine

The backend sets `SIMRUN_CORES` (the cores of its share), `SIMRUN_MEMORY_LIMIT_GB` (the memory of its share, by which the harness sizes its pool of processes; nothing kills a process above it) and `SIMRUN_MEMORY_SOURCE=process` in the environment of a process, and runs it on the CPUs of its cores (its CPU affinity, `--cpuset-cpus` for a container), so a program which sizes its pool by the CPUs it may use (`os.process_cpu_count()`, as sbmlsim does) starts as many processes as it has cores: the processes share the cgroup of the machine or of the session, so the harness measures the memory of its own process tree in `/proc` instead of the one of the cgroup, and learns the resources of a task from it as on the cluster. The scratch directories are in `.simrun/scratch/`, the logs of every process are in `.simrun/store/runs/<run>/tasks/<task>/logs/`, and `simrun logs` reads them as it does on the cluster.

## Shares of the machine

The plan of a task is the most it can use: a split task no more processes than it has units and than the memory of the machine holds (base memory plus the learned memory per process), a task of a type which `uses_cores` the cores the memory holds, any other task one process, a `command` task the cores and memory of its settings. The backend admits the waiting tasks with a share of what the running ones leave (`simrun.admission`, `simrun_core::admission`):

1. the waiting tasks are admitted in their order (of the runs, then of the DAG) with their fewest cores, one, or the cores of a `command` task, and the memory of these, until one does not fit the free cores or the free memory; that one waits, and so do the tasks after it, so a large task is not passed by smaller ones forever (alone on an idle machine a task starts even when its memory is more than the machine's)
2. the free cores are then given one by one to the admitted task which, by its learned work, would end last (`work / cores`), as long as it can use more and the memory of one more process fits, so independent tasks run side by side and the longest one gets the most cores

The work of a task is learned from the reports of its earlier runs: the seconds of its units in one process for a split task, the seconds times the processes of its worker (the cores it held) for an unsplit one, the median of the last runs of the same settings, else of its resource key. A task without learned work counts as the largest learned work of the tasks admitted with it, and tasks without any share equally. The memory of a share is the base memory plus the memory per process of its cores, whole GiB, and the shares of all tasks stay within the physical memory of the machine. The cores of the machine are its CPUs in an order which gives a task whole cores first: one thread of every physical core before the second threads (hyperthreads), the fastest cores first; a task runs on the CPUs of its cores.

The result of a task does not depend on its share: the units and their outputs are the same with any number of processes.

## Sources

Locally the sources are recorded, not copied: the provenance (branch, commit, uncommitted files, the hash of the diff) is stored as on the cluster, and the processes run with the python environment of the command, so the code is the working tree as installed in it, e.g. editable. Nothing is snapshotted or installed, which keeps a run as fast as running the code by hand.

`--snapshot` on `submit` and `edit` copies the working trees into `snapshots/`, when a run must not see later changes of the tree. The run gets an environment of its own, a venv in `.simrun/envs/<run>/` which sees the packages of the command's python, and the snapshots are installed into it as editable packages without their dependencies, never into the environment of the command; the harness runs with its python, and a `command` task finds it first on `PATH`. The installer is `uv` (else `pip`), which builds the snapshots with their build backends from the index or its cache. The venv is removed at the end of the run.

## What differs from the cluster

| | cluster | local |
| --- | --- | --- |
| the machines | the servers of the cluster | this machine |
| priorities and preemption | Kueue, six priority classes | none, the tasks run in the order of submission |
| reservations of nodes | yes | refused |
| images | built with BuildKit per environment | none; a `command` may use its image with `--docker` |
| sources | snapshots, installed in the image | provenance only, unless `--snapshot`: installed in a venv of the run |
| store | shared drive, or uploads through the API | `.simrun/store/` |
| extra workers of a split task | spread over idle servers | none, one worker with all cores |

The records, logs and outputs have the layout of a cluster run, see [Concepts](concepts.md).
