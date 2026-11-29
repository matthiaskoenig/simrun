"""The local backend: the tasks of a run as processes on this machine."""

import dataclasses
import json
import os
import shlex
import signal
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Iterator
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import pydantic
import pytest

from simrun import worker
from simrun.argo import RETRY_LIMIT
from simrun.config import ClusterConfig
from simrun.planner import TaskPlan, plan_task
from simrun.plugins import TaskType, load_task_types
from simrun.resources import ResolvedResources, ResourceKey, ResourceStore
from simrun.service import local_backend
from simrun.service.backend import FailedAttempt
from simrun.service.local_backend import LocalBackend
from simrun.snapshot import SourceProvenance
from simrun.store import RunRecord, RunState, RunStore, TaskState
from simrun.worker import MERGED_MARKER, PROVENANCE_FILE, SETTINGS_FILE, WorkerReport
from simrun.workflow import Priority, SplitMode, Workflow

PYTHON = sys.executable
TYPES = load_task_types()
DEADLINE_S = 30.0
CLUSTER = ClusterConfig(registry="localhost:5000")


@pytest.fixture
def backends(tmp_path: Path) -> Iterator[Callable[..., LocalBackend]]:
    """Local backends on a store in `tmp_path`, every run cancelled at the end."""
    made: list[LocalBackend] = []

    def make(**kwargs: Any) -> LocalBackend:
        backend = LocalBackend(tmp_path / "store", tmp_path / "scratch", **kwargs)
        made.append(backend)
        return backend

    yield make
    for backend in made:
        backend.close()


def _submit(
    backend: LocalBackend, tasks: list[dict[str, Any]], **record: Any
) -> tuple[RunRecord, str]:
    """Write a run of the tasks into the store of the backend and submit it."""
    store = RunStore(backend.store)
    workflow = Workflow(name="local", tasks=tasks)
    record.setdefault("id", store.new_run_id())
    record.setdefault("sources", [])
    run = RunRecord(
        submitted_by="mk",
        owner="mk",
        agent=None,
        priority=Priority.OWNER,
        group=None,
        workflow=workflow,
        image=None,
        reserve=None,
        state=RunState.SUBMITTING,
        tasks=dict.fromkeys((t.id for t in workflow.tasks), TaskState.WAITING),
        plans={},
        backend_name=None,
        created=datetime.now(UTC),
        finished=None,
        message=None,
        **record,
    )
    plans = {task.id: _plan(backend, task) for task in workflow.tasks}
    run = run.model_copy(
        update={"plans": {k: dataclasses.asdict(p) for k, p in plans.items()}}
    )
    store.write(run)
    for task in workflow.tasks:
        task_dir = store.run_dir(run.id) / "tasks" / task.id
        task_dir.mkdir(parents=True, exist_ok=True)
        (task_dir / SETTINGS_FILE).write_text(json.dumps(task.settings))
        (task_dir / PROVENANCE_FILE).write_text("[]")
    return run, backend.submit(run, plans, TYPES, CLUSTER)


def _plan(backend: LocalBackend, task: Any) -> TaskPlan:
    task_type: TaskType = TYPES[task.type]
    hint = task_type.hint
    resources = ResolvedResources(
        memory_base_gb=hint.memory_base_gb,
        memory_per_worker_gb=hint.memory_per_worker_gb,
        scratch_gb=0.0,
        gpus=0,
        seconds_per_unit=None,
        samples=0,
        source="plugin hint",
    )
    units = None
    if task_type.splittable:
        units = task.settings["n"]
    return plan_task(
        task,
        task_type,
        resources,
        backend.nodes(),
        SplitMode.FASTEST,
        Priority.OWNER,
        units,
    )


def _wait(
    backend: LocalBackend, name: str, until: Callable[[Any], bool] | None = None
) -> Any:
    """Poll the status of a run until `until` holds, by default until it ended."""
    deadline = time.monotonic() + DEADLINE_S
    while True:
        status = backend.status(name)
        if (until or (lambda s: s.phase in ("Succeeded", "Failed")))(status):
            return status
        assert time.monotonic() < deadline, status
        time.sleep(0.02)


def _command(task_id: str, code: str, *args: str, cores: int = 1) -> dict[str, Any]:
    return {
        "id": task_id,
        "type": "command",
        "settings": {
            "image": "localhost:5000/tools:1",
            "args": [PYTHON, "-c", code, *args],
            "cores": cores,
            "memory_gb": 0.5,
        },
    }


def _log(backend: LocalBackend, name: str, task_id: str) -> str:
    return "".join(log.text for log in backend.logs(name, task_id))


def _processes_of(directory: Path) -> list[int]:
    """The processes whose environment names a path below `directory`."""
    found: list[int] = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            environ = Path(f"/proc/{entry}/environ").read_bytes()
        except OSError:
            continue
        if str(directory).encode() in environ:
            found.append(int(entry))
    return found


def test_a_split_task_then_a_command_run_to_their_end(backends, tmp_path):
    backend = backends(cores=2)
    squares = {"id": "squares", "type": "demo.squares", "settings": {"n": 20}}
    total = _command("sum", "import sys; print(sys.argv)", "{input}") | {
        "inputs": {"squares": "squares.squares"}
    }
    run, name = _submit(backend, [squares, total])
    assert name == f"simrun-{run.id}"
    status = _wait(backend, name)
    assert status.phase == "Succeeded", status
    assert status.tasks == {"squares-w0": "Succeeded", "sum": "Succeeded"}
    assert status.failed == {}
    task_dir = tmp_path / "store" / "runs" / run.id / "tasks"
    assert (task_dir / "squares" / "out" / MERGED_MARKER).is_file()
    out = task_dir / "squares" / "out" / "squares"
    assert f"squares={out}" in _log(backend, name, "sum")
    # the coordinator ran with the cores of its plan and wrote its report
    report = json.loads(
        (task_dir / "squares" / "workers" / "squares-w0-0.json").read_text()
    )
    assert report["processes"] == 2
    # the memory of its process tree, not the one of the cgroup of the machine
    assert 0 < report["peak_memory_bytes"] < 4 * worker.GIB
    assert report["oom_kills"] == 0
    logs = backend.logs(name, "squares")
    assert [(log.node, log.done) for log in logs] == [("squares-w0", True)]
    assert backend.placements() == []


class _Spec(pydantic.BaseModel):
    pass


def test_a_plugin_command_finds_the_python_of_the_service(
    backends, tmp_path, monkeypatch
):
    # a command template names `python` (`python -m sbmlsim.run ...`): it is the
    # python of the service, as in a pod the python of the image, also when the
    # service runs from a virtual environment which is not activated
    code = (
        "import pathlib, sys; out = pathlib.Path(sys.argv[1]); "
        "out.mkdir(parents=True, exist_ok=True); "
        "(out / 'python').write_text(sys.executable)"
    )
    monkeypatch.setitem(
        TYPES,
        "test.python",
        TaskType(
            name="test.python",
            settings=_Spec,
            outputs=("out",),
            command=f"python -c {shlex.quote(code)} {{out}}",
        ),
    )
    monkeypatch.setenv("PATH", "/nonexistent")
    backend = backends(cores=2)
    run, name = _submit(backend, [{"id": "py", "type": "test.python"}])
    status = _wait(backend, name)
    assert status.phase == "Succeeded", (status, _log(backend, name, "py"))
    out = tmp_path / "store" / "runs" / run.id / "tasks" / "py" / "out"
    assert Path((out / "python").read_text()).parent == Path(sys.executable).parent


def test_a_plugin_command_imports_from_the_root_of_the_model(
    backends, tmp_path, monkeypatch
):
    # the working tree of the model, recorded without a snapshot, comes first on
    # the path of the task, before the PYTHONPATH of the service
    root = tmp_path / "model"
    root.mkdir()
    (root / "simrun_root_probe.py").write_text("VALUE = 'from the root'\n")
    code = (
        "import os, pathlib, sys, simrun_root_probe; out = pathlib.Path(sys.argv[1]); "
        "out.mkdir(parents=True, exist_ok=True); "
        "(out / 'value').write_text(simrun_root_probe.VALUE); "
        "(out / 'path').write_text(os.environ['PYTHONPATH'])"
    )
    monkeypatch.setitem(
        TYPES,
        "test.root",
        TaskType(
            name="test.root",
            settings=_Spec,
            outputs=("out",),
            command=f"python -c {shlex.quote(code)} {{out}}",
        ),
    )
    monkeypatch.setenv("PYTHONPATH", "/service/path")
    model = SourceProvenance(
        name="model",
        branch="main",
        commit="c" * 40,
        dirty=False,
        changed_files=[],
        diff_sha256="0" * 64,
        snapshot="",
        patch=None,
        path=str(root),
    )
    backend = backends(cores=2)
    run, name = _submit(backend, [{"id": "r", "type": "test.root"}], sources=[model])
    status = _wait(backend, name)
    assert status.phase == "Succeeded", (status, _log(backend, name, "r"))
    out = tmp_path / "store" / "runs" / run.id / "tasks" / "r" / "out"
    assert (out / "value").read_text() == "from the root"
    assert (out / "path").read_text() == os.pathsep.join([str(root), "/service/path"])


def test_a_process_reads_its_memory_from_its_process_tree(backends):
    backend = backends()
    code = "import os; print('source', os.environ['SIMRUN_MEMORY_SOURCE'])"
    _, name = _submit(backend, [_command("a", code)])
    assert _wait(backend, name).phase == "Succeeded"
    assert "source process" in _log(backend, name, "a")


def test_a_failed_task_omits_its_dependants(backends):
    backend = backends(cores=2)
    squares = {
        "id": "squares",
        "type": "demo.squares",
        "settings": {"n": 6, "fail_at": 3},
    }
    total = _command("sum", "print('sum')", "{input}") | {
        "inputs": {"squares": "squares.squares"}
    }
    other = _command("other", "print('other')")
    _, name = _submit(backend, [squares, total, other])
    status = _wait(backend, name)
    assert status.phase == "Failed"
    assert status.tasks == {
        "squares-w0": "Failed",
        "sum": "Omitted",
        "other": "Succeeded",
    }
    assert status.failed == {
        "squares-w0": [FailedAttempt(attempt=0, exit_code=worker.EXIT_ANALYSIS)]
    }


def test_cancel_ends_every_process_of_the_run(backends, tmp_path):
    backend = backends(cores=2)
    squares = {
        "id": "squares",
        "type": "demo.squares",
        "settings": {"n": 4, "sleep_s": 1.0},
    }
    after = _command("after", "print('after')", "{input}") | {
        "inputs": {"squares": "squares.squares"}
    }
    run, name = _submit(backend, [squares, after])
    claimed = tmp_path / "store" / "runs" / run.id / "tasks" / "squares" / "units"
    _wait(
        backend,
        name,
        lambda s: (
            s.tasks.get("squares-w0") == "Running"
            and (claimed / "claimed").is_dir()
            and bool(os.listdir(claimed / "claimed"))
        ),
    )
    processes = _processes_of(tmp_path / "store")
    assert processes
    groups = {os.getpgid(pid) for pid in processes}
    backend.cancel(name)
    assert backend.status(name).phase == "Failed"
    deadline = time.monotonic() + DEADLINE_S
    for group in groups:
        while True:
            try:
                os.killpg(group, 0)
            except ProcessLookupError:
                break
            assert time.monotonic() < deadline, f"process group {group} is alive"
            time.sleep(0.05)
    status = _wait(backend, name, lambda s: s.tasks.get("squares-w0") == "Failed")
    assert status.phase == "Failed"
    assert status.tasks == {"squares-w0": "Failed", "after": "Omitted"}
    # stopped on SIGTERM, which is retried, but not in a cancelled run
    assert status.failed == {
        "squares-w0": [FailedAttempt(attempt=0, exit_code=worker.EXIT_TERMINATED)]
    }
    assert backend.placements() == []
    assert _processes_of(tmp_path / "store") == []


def test_cancel_kills_a_process_after_the_grace(backends, monkeypatch):
    monkeypatch.setattr(worker, "GRACE_S", 0.2)
    backend = backends(cores=1)
    stubborn = _command(
        "stubborn",
        "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); "
        "print('ready', flush=True); time.sleep(30)",
    )
    _, name = _submit(backend, [stubborn])
    _wait(backend, name, lambda s: "ready" in _log(backend, name, "stubborn"))
    backend.stop(name)
    status = _wait(backend, name, lambda s: s.tasks["stubborn"] == "Failed")
    assert status.failed == {
        "stubborn": [FailedAttempt(attempt=0, exit_code=128 + signal.SIGKILL)]
    }


def test_tasks_of_two_runs_share_the_cores(backends):
    backend = backends(cores=2)
    code = "import time; time.sleep(0.5)"
    _, first = _submit(backend, [_command("big", code, cores=2)])
    _, second = _submit(backend, [_command("big", code, cores=2)])
    seen_waiting = False
    deadline = time.monotonic() + DEADLINE_S
    while True:
        # one consistent view of both runs: the lock of the backend is reentrant
        with backend._cond:
            a, b = backend.status(first), backend.status(second)
            cores = sum(p.cores for p in backend.placements())
        assert cores <= 2
        assert not (a.tasks.get("big") == "Running" == b.tasks.get("big"))
        if a.tasks.get("big") == "Running" and b.tasks.get("big") == "Pending":
            seen_waiting = True
        if a.phase == "Succeeded" and b.phase == "Succeeded":
            break
        assert time.monotonic() < deadline, (a, b)
        time.sleep(0.01)
    assert seen_waiting


def test_a_task_waits_for_its_dependencies_without_a_phase(backends):
    backend = backends(cores=1)
    first = _command("first", "import time; time.sleep(0.5)")
    second = _command("second", "print('second')", "{input}") | {
        "inputs": {"x": "first.x"}
    }
    _, name = _submit(backend, [first, second])
    status = backend.status(name)
    assert status.phase == "Running"
    assert "second" not in status.tasks
    assert _wait(backend, name).phase == "Succeeded"


def test_a_kill_is_retried_with_the_retry_memory(backends):
    backend = backends(cores=1)
    code = (
        "import os, signal; "
        "print('memory', os.environ['SIMRUN_MEMORY_PER_WORKER_GB'], "
        "os.environ['SIMRUN_MEMORY_LIMIT_GB'], flush=True); "
        "os.environ['SIMRUN_ATTEMPT'] == '0' and os.kill(os.getpid(), signal.SIGKILL)"
    )
    run, name = _submit(backend, [_command("killed", code)])
    status = _wait(backend, name)
    assert status.phase == "Succeeded"
    assert status.failed == {
        "killed": [FailedAttempt(attempt=0, exit_code=128 + signal.SIGKILL)]
    }
    logs = backend.logs(name, "killed")
    assert [log.node for log in logs] == ["killed", "killed"]
    shape = run.plans["killed"]["shape"]
    first = f"memory {float(shape['per_worker_gb'])} {float(shape['memory_gb'])}"
    retry = (
        f"memory {float(shape['retry_per_worker_gb'])} "
        f"{float(shape['retry_memory_gb'])}"
    )
    assert first in logs[0].text
    assert retry in logs[1].text
    assert RETRY_LIMIT > 1


def test_a_stop_from_outside_is_retried_with_the_first_memory(backends):
    backend = backends(cores=1)
    code = (
        "import os, signal; "
        "print('memory', os.environ['SIMRUN_MEMORY_PER_WORKER_GB'], flush=True); "
        "os.environ['SIMRUN_ATTEMPT'] == '0' and os.kill(os.getpid(), signal.SIGTERM)"
    )
    run, name = _submit(backend, [_command("stopped", code)])
    status = _wait(backend, name)
    assert status.phase == "Succeeded"
    assert status.failed == {
        "stopped": [FailedAttempt(attempt=0, exit_code=worker.EXIT_TERMINATED)]
    }
    logs = backend.logs(name, "stopped")
    per_worker = float(run.plans["stopped"]["shape"]["per_worker_gb"])
    assert [f"memory {per_worker}" in log.text for log in logs] == [True, True]


def test_a_failed_start_fails_the_node_and_frees_its_cores(backends):
    backend = backends(cores=1)
    run_id = RunStore(backend.store).new_run_id()
    # the logs of the task cannot be created: its directory is a file
    logs = backend.store / "runs" / run_id / "tasks" / "broken" / "logs"
    logs.parent.mkdir(parents=True)
    logs.write_text("no directory")
    _, name = _submit(backend, [_command("broken", "pass")], id=run_id)
    status = _wait(backend, name)
    assert status.tasks == {"broken": "Failed"}
    assert status.failed == {
        "broken": [FailedAttempt(attempt=0, exit_code=worker.EXIT_CONFIGURATION)]
    }
    # the cores are free again: a later run starts
    _, later = _submit(backend, [_command("later", "pass")])
    assert _wait(backend, later).phase == "Succeeded"


def test_another_exit_fails_the_node(backends):
    backend = backends(cores=1)
    _, name = _submit(backend, [_command("bad", "raise SystemExit(5)")])
    status = _wait(backend, name)
    assert status.phase == "Failed"
    assert status.tasks == {"bad": "Failed"}
    assert status.failed == {"bad": [FailedAttempt(attempt=0, exit_code=5)]}


def test_docker_missing_fails_the_command_with_a_message(
    backends, tmp_path, monkeypatch
):
    empty = tmp_path / "bin"
    empty.mkdir()
    monkeypatch.setenv("PATH", str(empty))
    backend = backends(cores=1, commands="docker")
    _, name = _submit(backend, [_command("boxed", "print('boxed')")])
    status = _wait(backend, name)
    assert status.phase == "Failed"
    assert status.tasks == {"boxed": "Failed"}
    assert status.failed == {
        "boxed": [FailedAttempt(attempt=0, exit_code=worker.EXIT_CONFIGURATION)]
    }
    assert "docker is not installed" in _log(backend, name, "boxed")


FAKE_DOCKER = """#!{python}
import json, sys, time
with open({calls!r}, "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
print("docker", sys.argv[1:], flush=True)
if sys.argv[1] == "run" and "localhost:5000/slow:1" in sys.argv:
    time.sleep(30)
"""


@pytest.fixture
def docker_calls(tmp_path, monkeypatch) -> Path:
    """A fake docker on the PATH which records its calls, one JSON list per line."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    calls = tmp_path / "docker-calls.jsonl"
    docker = bin_dir / "docker"
    docker.write_text(FAKE_DOCKER.format(python=PYTHON, calls=str(calls)))
    docker.chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}:{os.environ['PATH']}")
    return calls


def _calls(path: Path) -> list[list[str]]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


def test_the_run_chooses_docker(backends, tmp_path, docker_calls):
    """The commands of the run win over the ones of the backend."""
    backend = backends(cores=1)
    run, name = _submit(
        backend, [_command("boxed", "print('boxed')")], local_commands="docker"
    )
    assert _wait(backend, name).phase == "Succeeded"
    [call] = _calls(docker_calls)
    store, scratch = tmp_path / "store", tmp_path / "scratch"
    assert call[:13] == [
        "run",
        "--rm",
        "--init",
        "--name",
        f"simrun-{run.id}-boxed-0",
        "-v",
        f"{store}:{store}",
        "-v",
        f"{scratch}:{scratch}",
        "--user",
        f"{os.getuid()}:{os.getgid()}",
        # the container on the CPU of its core
        f"--cpuset-cpus={backend.cpus[0]}",
        "-e",
    ]
    assert call[-4:] == ["localhost:5000/tools:1", PYTHON, "-c", "print('boxed')"]
    options = call[12:-4]
    assert options[::2] == ["-e"] * (len(options) // 2)
    env = dict(value.split("=", 1) for value in options[1::2])
    task_dir = store / "runs" / run.id / "tasks" / "boxed"
    assert env["SIMRUN_TASK_DIR"] == str(task_dir)
    assert env["SIMRUN_ATTEMPT"] == "0"
    assert env["SIMRUN_MEMORY_LIMIT_GB"] == "1.0"
    assert all(key.startswith("SIMRUN_") for key in env)
    assert "boxed" in _log(backend, name, "boxed")


def test_cancel_kills_the_container(backends, docker_calls, monkeypatch):
    monkeypatch.setattr(worker, "GRACE_S", 0.2)
    backend = backends(cores=1, commands="docker")
    task = _command("boxed", "print('boxed')")
    task["settings"]["image"] = "localhost:5000/slow:1"
    run, name = _submit(backend, [task])
    _wait(backend, name, lambda s: bool(_calls(docker_calls)))
    backend.cancel(name)
    container = f"simrun-{run.id}-boxed-0"
    # the SIGTERM of the cancel, in a thread, and the kill after the end of the
    # client, in either order
    expected = [["kill", "--signal", "TERM", container], ["kill", container]]
    deadline = time.monotonic() + DEADLINE_S
    while not all(call in _calls(docker_calls) for call in expected):
        assert time.monotonic() < deadline, _calls(docker_calls)
        time.sleep(0.02)
    status = _wait(backend, name, lambda s: s.tasks["boxed"] == "Failed")
    assert len(status.failed["boxed"]) == 1


def test_the_callback_follows_the_end_of_a_process(backends):
    backend = backends(cores=1)
    seen: list[dict[str, str]] = []
    names: list[str] = []
    ended = threading.Event()

    def callback() -> None:
        # the callback may call the backend: it is not called under its lock
        if names:
            tasks = backend.status(names[0]).tasks
            seen.append(tasks)
            if tasks.get("quick") == "Succeeded":
                ended.set()

    backend.subscribe(callback)
    _, name = _submit(backend, [_command("quick", "pass")])
    names.append(name)
    assert ended.wait(DEADLINE_S), seen
    assert seen[-1] == {"quick": "Succeeded"}


def test_the_machine_is_the_one_node(backends):
    backend = backends(cores=3, memory_gb=7.5)
    [node] = backend.nodes()
    assert (node.cores, node.memory_gb) == (3, 7.5)
    assert backend.runs_images is False
    assert backend.has_image("anything")
    for call in (
        lambda: backend.reserve(node.name, "r"),
        lambda: backend.unreserve(node.name, "r"),
        lambda: backend.build_image(Path("."), "ref"),
    ):
        with pytest.raises(RuntimeError, match="not on the local backend"):
            call()
    with pytest.raises(KeyError):
        backend.status("simrun-unknown")
    default = LocalBackend(Path("/nonexistent"), Path("/nonexistent"))
    [machine] = default.nodes()
    assert machine.cores == os.process_cpu_count()
    assert machine.memory_gb > 0


def test_placements_of_the_running_processes(backends):
    backend = backends(cores=2)
    code = "print('ready', flush=True); import time; time.sleep(30)"
    run, name = _submit(backend, [_command("slow", code, cores=2)])
    _wait(backend, name, lambda s: "ready" in _log(backend, name, "slow"))
    # the process may print before the backend recorded it
    _wait(backend, name, lambda s: bool(backend.placements()))
    [placement] = backend.placements()
    assert placement.workflow == name
    assert placement.dag_task == "slow"
    assert placement.phase == "Running"
    assert placement.cores == 2
    assert placement.memory_gb == run.plans["slow"]["shape"]["memory_gb"]
    assert placement.attempt == 0
    [log] = backend.logs(name, "slow", tail_lines=1)
    assert log.text == "ready\n"
    assert not log.done


def test_backend_reads_the_settings(tmp_path, monkeypatch):
    config = tmp_path / "simrun.yaml"
    config.write_text(
        f"store: {tmp_path / 'store'}\n"
        f"db: {tmp_path / 'simrun.db'}\n"
        f"tokens: {tmp_path / 'tokens.yaml'}\n"
        "owner: mk\n"
        "cluster: {registry: localhost:5000}\n"
    )
    monkeypatch.setenv("SIMRUN_CONFIG", str(config))
    backend = local_backend.backend()
    assert backend.store == tmp_path / "store"
    assert backend.scratch == tmp_path / "scratch"


def test_a_closed_backend_refuses_a_run(backends):
    backend = backends()
    backend.close()
    with pytest.raises(RuntimeError, match="closed"):
        _submit(backend, [_command("late", "print('late')")])
    assert backend.placements() == []


def _snapshot_source(backend: LocalBackend) -> SourceProvenance:
    """A snapshot in the store of the backend, an empty project."""
    (backend.store / "snapshots" / "m" / "1").mkdir(parents=True)
    return SourceProvenance(
        name="m",
        branch="main",
        commit="0" * 40,
        dirty=False,
        changed_files=[],
        diff_sha256="0" * 64,
        snapshot="snapshots/m/1",
        patch=None,
    )


def test_without_an_installer_a_snapshot_run_fails_with_the_cause(
    backends, monkeypatch
):
    from simrun.service import local_env

    monkeypatch.setattr(local_env.shutil, "which", lambda name, **kw: None)
    monkeypatch.setattr(local_env.importlib.util, "find_spec", lambda name: None)
    backend = backends()
    source = _snapshot_source(backend)
    _, name = _submit(
        backend, [_command("a", "pass"), _command("b", "pass")], sources=[source]
    )
    status = _wait(backend, name)
    assert status.tasks == {"a": "Failed", "b": "Failed"}
    assert status.failed["a"][0].exit_code == worker.EXIT_CONFIGURATION
    assert "neither uv nor pip is installed" in _log(backend, name, "a")
    # the venv is created once: the other task names the log with the cause
    assert "see the log of a" in _log(backend, name, "b")


def test_a_kill_in_a_cancelled_run_is_not_retried(backends, tmp_path):
    backend = backends(cores=1)
    ready = tmp_path / "ready"
    # exits 137 on SIGTERM, as a kill for memory would, which is retried otherwise
    code = (
        "import os, pathlib, signal, sys, time; "
        "signal.signal(signal.SIGTERM, lambda *_: os._exit(137)); "
        "pathlib.Path(sys.argv[1]).touch(); time.sleep(30)"
    )
    _, name = _submit(backend, [_command("a", code, str(ready))])
    deadline = time.monotonic() + DEADLINE_S
    while not ready.exists():
        assert time.monotonic() < deadline
        time.sleep(0.01)
    backend.cancel(name)
    status = _wait(backend, name, lambda s: s.tasks.get("a") == "Failed")
    assert status.failed == {"a": [FailedAttempt(attempt=0, exit_code=137)]}
    time.sleep(0.2)  # no attempt follows
    assert backend.status(name).tasks == {"a": "Failed"}
    assert [log.pod for log in backend.logs(name, "a")] == [f"{name}-a-0"]
    assert backend.placements() == []


def test_ended_runs_leave_the_active_ones_and_only_the_latest_are_kept(
    backends, monkeypatch
):
    monkeypatch.setattr(local_backend, "ENDED_KEPT", 1)
    backend = backends()
    _, first = _submit(backend, [_command("a", "print('first')")])
    assert _wait(backend, first).phase == "Succeeded"
    assert first not in backend._active
    assert backend.status(first).phase == "Succeeded"
    _, second = _submit(backend, [_command("a", "print('second')")])
    assert _wait(backend, second).phase == "Succeeded"
    assert backend._active == {}
    with pytest.raises(KeyError):
        backend.status(first)
    # the logs of a run the backend forgot are read from the store
    assert "first" in _log(backend, first, "a")


def test_kill_orphans_kills_only_the_processes_of_their_files(backends, tmp_path):
    backend = backends()
    sleep = [PYTHON, "-c", "import time; time.sleep(60)"]
    orphan = subprocess.Popen(sleep, start_new_session=True)
    other = subprocess.Popen(sleep, start_new_session=True)
    try:
        logs = backend.store / "runs" / "r1" / "tasks" / "a" / "logs"
        logs.mkdir(parents=True)
        for name, process, argv in (
            ("a-0", orphan, sleep),
            # a reused pid: another command line
            ("a-1", other, [PYTHON, "-c", "pass"]),
        ):
            record = {
                "pid": process.pid,
                "start": local_backend._start_time(process.pid),
                "argv": argv,
                "container": None,
            }
            (logs / f"{name}.pid").write_text(json.dumps(record))
        (logs / "a-2.pid").write_text("not json")
        assert backend.kill_orphans() == 1
        assert orphan.wait(DEADLINE_S) == -signal.SIGKILL
        assert other.poll() is None
        assert list(logs.glob("*.pid")) == []
    finally:
        for process in (orphan, other):
            process.kill()
            process.wait()


def test_a_running_process_is_named_by_its_pid_file(backends, tmp_path):
    backend = backends()
    ready = tmp_path / "ready"
    code = (
        "import pathlib, sys, time; pathlib.Path(sys.argv[1]).touch(); time.sleep(30)"
    )
    run, name = _submit(backend, [_command("a", code, str(ready))])
    logs = backend.store / "runs" / run.id / "tasks" / "a" / "logs"
    deadline = time.monotonic() + DEADLINE_S
    while not (ready.exists() and (logs / "a-0.pid").exists()):
        assert time.monotonic() < deadline
        time.sleep(0.01)
    record = json.loads((logs / "a-0.pid").read_text())
    assert os.getpgid(record["pid"]) == record["pid"]
    assert record["argv"][-2:] == [code, str(ready)]
    # the backend's own runs are not orphans
    assert backend.kill_orphans() == 0
    backend.cancel(name)
    _wait(backend, name, lambda s: s.tasks["a"] == "Failed")
    assert not (logs / "a-0.pid").exists()  # removed before the end is recorded


class _EchoSettings(pydantic.BaseModel):
    """The settings of `_ECHO`."""

    text: str = "hello"


#: an unsplit type of a plugin with a command and without an image, as the
#: kinds of sbmlsim which are not split (`sbmlsim.simulate`, `sbmlsim.report`)
_ECHO = TaskType(
    name="test.echo",
    settings=_EchoSettings,
    command=(
        f'{PYTHON} -c "import json, pathlib, sys; '
        "pathlib.Path(sys.argv[2]).mkdir(parents=True, exist_ok=True); "
        "pathlib.Path(sys.argv[2], 'echo.txt').write_text("
        "json.loads(pathlib.Path(sys.argv[1]).read_text())['text'])\" "
        "{settings} {out}"
    ),
)


def test_an_unsplit_task_of_a_plugin_runs_without_an_image(
    backends, monkeypatch, tmp_path
):
    """A run without an image runs the command of an unsplit plugin type.

    The local backend runs no images, so a run has none; the command of the type
    ran into `needs the image of the run` before it started.
    """
    monkeypatch.setitem(TYPES, _ECHO.name, _ECHO)
    backend = backends(cores=1)
    run, name = _submit(
        backend, [{"id": "echo", "type": _ECHO.name, "settings": {"text": "hi"}}]
    )
    status = _wait(backend, name)
    assert status.phase == "Succeeded", (status, _log(backend, name, "echo"))
    out = RunStore(backend.store).run_dir(run.id) / "tasks" / "echo" / "out"
    assert (out / "echo.txt").read_text() == "hi"


def _report(backend: LocalBackend, run_id: str, task_id: str) -> dict[str, Any]:
    """The report of the coordinator of a split task."""
    path = backend._task_dir(run_id, task_id) / "workers" / f"{task_id}-w0-0.json"
    return json.loads(path.read_text())


def _squares(task_id: str, sleep_s: float = 0.05) -> dict[str, Any]:
    return {
        "id": task_id,
        "type": "demo.squares",
        "settings": {"n": 40, "sleep_s": sleep_s},
    }


def test_independent_tasks_run_side_by_side_with_a_share_of_the_cores(backends):
    backend = backends(cores=4)
    run, name = _submit(backend, [_squares("a"), _squares("b")])
    assert _wait(backend, name).phase == "Succeeded"
    # each planned with the 4 cores of the machine, admitted with half of them
    assert run.plans["a"]["shape"]["processes"] == 4
    a, b = _report(backend, run.id, "a"), _report(backend, run.id, "b")
    # the harness runs no more processes than the CPUs of the machine
    two = min(2, len(os.sched_getaffinity(0)))
    assert (a["processes"], b["processes"]) == (two, two)

    def span(report: dict[str, Any]) -> tuple[float, float]:
        start = report["started"]
        return start, start + report["prepare_seconds"] + report["seconds"]

    (a0, a1), (b0, b1) = span(a), span(b)
    assert a0 < b1 and b0 < a1, "the tasks overlap"


def test_the_longest_learned_work_gets_the_most_cores(backends, tmp_path):
    resources = ResourceStore(tmp_path / "simrun.sqlite")
    # the key of demo.squares is its `sleep_s`: 0.02 is the long one
    for sleep_s, seconds in ((0.0, 0.01), (0.02, 1.0)):
        key = ResourceKey("demo.squares", "", json.dumps(sleep_s))
        report = WorkerReport(
            worker="w", node="n", processes=1, units_done=[0], unit_seconds=seconds
        )
        resources.record(key, report, base_gb=0.5)
    backend = backends(cores=8, resources=resources)
    run, name = _submit(backend, [_squares("short", 0.0), _squares("long", 0.02)])
    assert _wait(backend, name).phase == "Succeeded"
    assert _report(backend, run.id, "short")["processes"] == 1
    # the harness runs no more processes than the CPUs of the machine
    seven = min(7, len(os.sched_getaffinity(0)))
    assert _report(backend, run.id, "long")["processes"] == seven


def test_a_process_runs_on_the_cpus_of_its_cores(backends):
    if len(os.sched_getaffinity(0)) < 2:
        pytest.skip("one CPU")
    backend = backends(cores=2)
    cpus = backend.cpus
    code = "import os, time; print('cpus', sorted(os.sched_getaffinity(0))); time.sleep(0.5)"
    _, name = _submit(backend, [_command("one", code), _command("two", code)])
    assert _wait(backend, name).phase == "Succeeded"
    seen = sorted(
        line
        for task in ("one", "two")
        for line in _log(backend, name, task).splitlines()
        if line.startswith("cpus")
    )
    assert seen == sorted([f"cpus [{cpus[0]}]", f"cpus [{cpus[1]}]"])


def test_whole_fast_cores_come_first(tmp_path):
    # two cores of two threads at 4.8 GHz, one core of one thread at 3.6 GHz
    for cpu, siblings, frequency in [
        (0, "0-1", 4_800_000),
        (1, "0-1", 4_800_000),
        (2, "2,3", 4_800_000),
        (3, "2,3", 4_800_000),
        (4, "4", 3_600_000),
    ]:
        (tmp_path / f"cpu{cpu}" / "topology").mkdir(parents=True)
        (tmp_path / f"cpu{cpu}" / "cpufreq").mkdir()
        (tmp_path / f"cpu{cpu}/topology/thread_siblings_list").write_text(siblings)
        (tmp_path / f"cpu{cpu}/cpufreq/cpuinfo_max_freq").write_text(f"{frequency}\n")
    assert local_backend.cpu_order([0, 1, 2, 3, 4], tmp_path) == [0, 2, 4, 1, 3]
    assert local_backend.cpu_order([3, 1, 2], tmp_path / "none") == [1, 2, 3]
