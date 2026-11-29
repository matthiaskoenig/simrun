"""The contract of the Rust local service (`crates/simrun-service`) with the python one.

The python local service and the Rust one run side by side, each in a project
directory of its own, and get the same requests: the task types, validations, the
YAML of a workflow, estimates, submissions which succeed, fail and are cancelled,
the records, the progress, the outputs and their files, the logs, the lists, the
comparisons and the usage, and the refusals (401, 404, 405, 409, 422 of the service
and of the validation of a body or a parameter). The exchanges of the python
service are recorded and the answers of the Rust service compared with them, after
the ids, the times and the directories are normalized; where the harnesses differ
by design (the Rust service runs every task through the Rust harness, so the logs,
the reports and the timings of a run differ) only the shape is compared. The
tests need the binaries, `SIMRUN_HARNESS_BIN` (e.g. `target/debug` after `cargo
build -p simrun-bin`) or the installed wheel simrun-bin; without them they are
skipped.
"""

import json
import os
import re
import subprocess
import sys
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx
import pytest

from simrun import local, worker
from simrun.testing import browser_run_files, run_archive

RUST_BIN = worker.harness_bin()
pytestmark = pytest.mark.skipif(
    RUST_BIN is None or not (RUST_BIN / local.RUST_SERVICE).is_file(),
    reason="the Rust local service is not built: SIMRUN_HARNESS_BIN",
)

DEADLINE_S = 60.0
RUN_ID = re.compile(r"\d{8}-\d{6}-[0-9a-f]{6}")
TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)")
EDIT_ID = re.compile(r"\b[0-9a-f]{12}\b")


@dataclass
class Running:
    """A local service of the test, its process and its client."""

    root: Path
    process: subprocess.Popen[bytes]
    service: local.LocalService
    http: httpx.Client
    ids: dict[str, str] = field(default_factory=dict)

    def call(
        self, method: str, path: str, token: bool = True, **kw: Any
    ) -> httpx.Response:
        headers = {"Authorization": f"Bearer {self.service.token}"} if token else {}
        headers |= kw.pop("headers", {})
        return self.http.request(method, path, headers=headers, **kw)


def _start(root: Path, rust: bool) -> Running:
    root.mkdir()
    env = {k: v for k, v in os.environ.items() if k != local.LOCAL_SERVICE_ENV}
    if rust:
        assert RUST_BIN is not None
        binary = RUST_BIN.resolve() / local.RUST_SERVICE
        env["SIMRUN_HARNESS_BIN"] = str(binary.parent)
        argv = local.rust_service_argv(binary, root)
    else:
        env[local.LOCAL_SERVICE_ENV] = "python"
        argv = [sys.executable, "-m", "simrun", "serve", "--local"]
    process = subprocess.Popen(
        argv,
        cwd=root,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + DEADLINE_S
    while (found := local.read_service(root)) is None:
        assert process.poll() is None, "the service exited"
        assert time.monotonic() < deadline, "the service did not start"
        time.sleep(0.05)
    return Running(root, process, found, httpx.Client(base_url=found.url, timeout=90))


@pytest.fixture
def services(tmp_path: Path) -> Iterator[tuple[Running, Running]]:
    """The python and the Rust local service, stopped at the end."""
    started = [_start(tmp_path / "python", False), _start(tmp_path / "rust", True)]
    try:
        yield started[0], started[1]
    finally:
        for running in started:
            running.http.close()
            running.process.terminate()
            running.process.wait(90)


def _normalize(value: Any, running: Running) -> Any:
    """The ids of runs and sessions by their order, the times and the roots replaced."""
    if isinstance(value, dict):
        # the context of an error of pydantic is not answered by the Rust service
        dropped = {"ctx"} if {"loc", "msg"} <= value.keys() else set()
        return {
            _normalize(k, running): _normalize(v, running)
            for k, v in value.items()
            if k not in dropped
        }
    if isinstance(value, list):
        return [_normalize(v, running) for v in value]
    if isinstance(value, str):
        text = value.replace(str(running.root), "<root>")
        text = TIME.sub("<time>", text)
        for found in RUN_ID.findall(text):
            runs = sum(n.startswith("<run-") for n in running.ids.values())
            name = running.ids.setdefault(found, f"<run-{runs}>")
            text = text.replace(found, name)
        for found in EDIT_ID.findall(text):
            edits = sum(n.startswith("<edit-") for n in running.ids.values())
            name = running.ids.setdefault(found, f"<edit-{edits}>")
            text = text.replace(found, name)
        return text
    return value


def _shape(value: Any) -> Any:
    """The keys and the types of a value, without the values."""
    if isinstance(value, dict):
        return {k: _shape(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_shape(v) for v in value[:1]]
    return type(value).__name__


def _answer(response: httpx.Response) -> Any:
    try:
        return response.json()
    except ValueError:
        return response.text


Compare = Callable[[Any], Any]


def _runs(runs: Any) -> Any:
    """The runs of `GET /runs` by their names: both services list them by id, and the
    ids of runs of one second differ by a random part, so their order is the order of
    the random parts."""
    return sorted(runs, key=lambda r: r["id"]) if isinstance(runs, list) else runs


def _same(
    pair: tuple[Running, Running],
    method: str,
    path: str,
    compare: Compare | None = None,
    token: bool = True,
    **kw: Any,
) -> tuple[Any, Any]:
    """Send a request to both services, compare the status and the normalized body.

    A path or a body may name a run or an edit session of a service by its name
    in `Running.ids` (`<run-0>`, `<edit-0>`), as each service gave its own ids.
    """
    answers = []
    for running in pair:
        named = {name: run_id for run_id, name in running.ids.items()}
        own = path
        for run_id, name in running.ids.items():
            own = own.replace(name, run_id)
        sent = dict(kw)
        if (body := kw.get("json")) is not None:
            text = json.dumps(body)
            for name, run_id in named.items():
                text = text.replace(name, run_id)
            sent["json"] = json.loads(text)
        response = running.call(method, own, token=token, **sent)
        answers.append((response, _normalize(_answer(response), running)))
    (python, python_body), (rust, rust_body) = answers
    assert rust.status_code == python.status_code, (
        path,
        python_body,
        rust_body,
        pair[0].ids,
        pair[1].ids,
    )
    if compare is not None:
        python_body, rust_body = compare(python_body), compare(rust_body)
    assert rust_body == python_body, path
    return answers[0][1], answers[1][1]


def _wait(pair: tuple[Running, Running], name: str, state: str) -> None:
    """Wait until the run of a name has reached a state in both services."""
    for running in pair:
        run_id = next(i for i, n in running.ids.items() if n == name)
        deadline = time.monotonic() + DEADLINE_S
        while running.call("GET", f"/runs/{run_id}").json()["state"] != state:
            assert time.monotonic() < deadline, f"{name} is not {state}"
            time.sleep(0.1)


def _squares(n: int) -> dict[str, Any]:
    return {
        "name": "sq",
        "tasks": [{"id": "squares", "type": "demo.squares", "settings": {"n": n}}],
    }


def _command(code: str) -> dict[str, Any]:
    settings = {
        "image": "localhost:5000/tools:1",
        "args": [sys.executable, "-c", code],
        "cores": 1,
        "memory_gb": 0.5,
    }
    return {
        "name": "cmd",
        "tasks": [{"id": "c", "type": "command", "settings": settings}],
    }


def test_the_read_models_and_the_refusals(services: tuple[Running, Running]) -> None:
    pair = services
    _same(pair, "GET", "/me")
    _same(pair, "GET", "/task-types")
    _same(pair, "GET", "/task-types/manifests")
    _same(pair, "POST", "/validate", json=_squares(3))
    bad = {"name": "w", "tasks": [{"id": "a", "type": "nope"}, {"id": "b"}]}
    _same(pair, "POST", "/validate", json=bad)
    _same(pair, "POST", "/validate", json={"tasks": [{"id": "a"}, {"id": "a"}]})
    _same(pair, "POST", "/validate", json=[1])
    _same(pair, "POST", "/workflows/yaml", json=_squares(2))
    _same(pair, "POST", "/workflows/yaml", json={"name": 1})
    _same(pair, "POST", "/estimate", json={"workflow": _squares(12)})
    _same(pair, "POST", "/estimate/context", json={})
    _same(pair, "POST", "/estimate", json={"workflow": _squares(-1)})
    _same(pair, "POST", "/estimate", json={"workflow": _squares(1), "reserve": "x"})
    _same(pair, "POST", "/runs", json={"workflow": bad})
    _same(pair, "POST", "/runs", json={"sources": 1, "split": "x"})
    _same(pair, "POST", "/cleanup", json={"older_than_days": -1})
    _same(pair, "GET", "/runs", token=False)
    _same(pair, "GET", "/me", headers={"Authorization": "Bearer nope"}, token=False)
    _same(pair, "GET", "/runs/nope")
    _same(pair, "POST", "/runs/nope/cancel")
    _same(pair, "DELETE", "/runs/nope")
    _same(pair, "GET", "/runs?state=nope")
    _same(pair, "GET", "/nope")
    _same(pair, "PUT", "/runs")
    _same(pair, "POST", "/compare", json={"runs": ["nope"]})
    _same(pair, "GET", "/runs", compare=_runs)
    _same(pair, "GET", "/usage")
    _same(pair, "GET", "/edits")
    _same(pair, "GET", "/edits/nope")
    _same(pair, "POST", "/snapshots/.x/missing", json=[])
    _same(
        pair,
        "POST",
        "/snapshots/m/missing",
        json=[{"path": "/a", "mode": 1, "sha256": None, "link": "b"}],
    )
    assert (
        pair[1].call("GET", local.INSTANCE_PATH, token=False).text
        == pair[1].service.instance
    )
    for running in pair:
        stop = f"{running.service.url}{local.STOP_PATH}"
        assert httpx.post(stop, timeout=10).status_code == 401
        assert running.call("GET", local.STOP_PATH).status_code == 405


def _progress(value: Any) -> Any:
    return {
        task: {**p, "first": _shape(p["first"]), "last": _shape(p["last"])}
        for task, p in value.items()
    }


def _servers(value: Any) -> Any:
    return [{k: v for k, v in s.items() if k != "pods"} for s in value]


def test_runs_from_their_submission_to_their_end(
    services: tuple[Running, Running],
) -> None:
    pair = services
    _same(
        pair,
        "POST",
        "/runs",
        compare=_shape,
        json={"workflow": _squares(6), "group": "g"},
    )
    _wait(pair, "<run-0>", "succeeded")
    _same(pair, "GET", "/runs/<run-0>/wait?timeout=10")
    record = _same(pair, "GET", "/runs/<run-0>")[0]
    assert record["plans"]["squares"]["pods"] == 1
    # which unit a pool of processes completes first is open
    _same(pair, "GET", "/runs/<run-0>/progress", compare=_progress)
    _same(pair, "GET", "/runs/<run-0>/outputs/squares")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares/file?path=squares/3.json")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares/file?path=../settings.json")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares/file")
    _same(pair, "GET", "/runs/<run-0>/outputs/nope")
    _same(pair, "GET", "/runs/<run-0>/tasks/squares/workers", compare=_shape)
    _same(pair, "GET", "/runs/<run-0>/wait?timeout=301")
    logs = _same(
        pair, "GET", "/runs/<run-0>/logs/squares", compare=lambda t: t.splitlines()[0]
    )
    assert logs[0].startswith("==> squares-w0")
    _same(pair, "POST", "/compare", json={"runs": ["<run-0>"]})
    _same(pair, "GET", "/runs?group=g")
    _same(pair, "GET", "/runs?state=succeeded")
    _same(pair, "GET", "/servers", compare=_servers)
    _same(pair, "POST", "/runs/<run-0>/cancel")
    # a command which fails, and one which is cancelled while it runs
    _same(
        pair,
        "POST",
        "/runs",
        compare=_shape,
        json={"workflow": _command("raise SystemExit(3)")},
    )
    _wait(pair, "<run-1>", "failed")
    _same(pair, "GET", "/runs/<run-1>")
    _same(
        pair,
        "POST",
        "/runs",
        compare=_shape,
        json={"workflow": _command("import time; time.sleep(600)")},
    )
    _wait(pair, "<run-2>", "running")
    _same(pair, "DELETE", "/runs/<run-2>")
    _same(
        pair, "POST", "/runs/<run-2>/cancel", compare=lambda r: {**r, "finished": None}
    )
    _wait(pair, "<run-2>", "cancelled")
    _same(pair, "GET", "/runs/<run-2>/wait?timeout=10")
    _same(
        pair,
        "POST",
        "/cleanup",
        compare=lambda r: {**r, "bytes_freed": None},
        json={"older_than_days": 0, "failed_only": True, "dry_run": True},
    )
    _same(pair, "DELETE", "/runs/<run-1>", compare=lambda r: {**r, "bytes_freed": None})
    _same(pair, "GET", "/runs", compare=_runs)
    _same(pair, "GET", "/usage", compare=lambda u: sorted(u["runs"]))


def test_an_edit_session(services: tuple[Running, Running]) -> None:
    pair = services
    body = {
        "host": "h",
        "path": "/w.yaml",
        "workflow": _squares(2),
        "file_sha256": "s0",
        "sources": [],
        "tree": [{"name": "m", "branch": "main", "commit": "c", "changed_files": []}],
    }
    _same(pair, "POST", "/edits", json=body)
    _same(pair, "POST", "/edits", json={"host": "h"})
    _same(pair, "GET", "/edits")
    _same(pair, "GET", "/edits/<edit-0>")
    _same(pair, "GET", "/edits/<edit-0>/requests?timeout=0")
    _same(pair, "GET", "/edits/<edit-0>/requests?timeout=31")
    state = {"workflow": _squares(3), "file_sha256": "s1", "tree": []}
    _same(pair, "PUT", "/edits/<edit-0>/state", json=state)
    _same(pair, "POST", "/edits/<edit-0>/requests/x/result", json={"ok": True})
    _same(pair, "POST", "/edits/<edit-0>/requests/x/result", json={"ok": False})
    _same(pair, "POST", "/edits/<edit-0>/close")
    save = {"workflow": _squares(3), "base": "s1"}
    _same(pair, "POST", "/edits/<edit-0>/save", json=save)
    _same(pair, "POST", "/edits/<edit-0>/run", json={"workflow": _squares(3)})


def _detail_prefix(value: Any) -> Any:
    return value["detail"].partition(":")[0]


def test_the_browser_backend(services: tuple[Running, Running]) -> None:
    pair = services
    run_id = "20261129-100000-abc123"
    files = browser_run_files(run_id)
    tar = {"Content-Type": "application/x-tar"}
    _same(pair, "GET", "/backends")
    _same(pair, "GET", "/backends", token=False)
    _same(pair, "GET", "/task-types/demo.squares/modules/m.wasm")
    _same(pair, "GET", "/task-types/nope/modules/dir/m.wasm")
    _same(pair, "GET", "/task-types/nope/modules/m.wasm", token=False)
    # the refusals of an import leave nothing in the store
    refused = [
        (run_archive(files), {"Content-Type": "application/json"}),
        (b"", tar),
        (b"no tar" * 200, tar),
        (run_archive(files)[:1500], tar),
        (run_archive({k: v for k, v in files.items() if k != "run.json"}), tar),
        (run_archive(files, links={"tasks/squares/out/x": "/etc/passwd"}), tar),
        (run_archive({**files, "tasks/../x": b""}), tar),
        (run_archive({**files, "tasks/squares/out/summary.json/x": b""}), tar),
        (run_archive({"run.json": files["run.json"], "x.txt": b""}, dirs=()), tar),
        (run_archive({**files, "tasks/squares/logs/w.pid": b"{}"}), tar),
        (run_archive({**files, "run.json": b"{"}), tar),
    ]
    record = json.loads(files["run.json"])
    for change in ({"id": "r1"}, {"state": "running"}, {"tasks": {}}):
        changed = {**files, "run.json": json.dumps({**record, **change}).encode()}
        refused.append((run_archive(changed), tar))
    for archive, headers in refused:
        _same(pair, "POST", "/runs/import", content=archive, headers=headers)
    invalid = {**files, "run.json": json.dumps({**record, "state": "x"}).encode()}
    _same(
        pair,
        "POST",
        "/runs/import",
        compare=_detail_prefix,
        content=run_archive(invalid),
        headers=tar,
    )
    _same(pair, "POST", "/runs/import", content=run_archive(files), token=False)
    _same(pair, "GET", "/runs", compare=_runs)
    # the import, and the routes which serve the run
    _same(pair, "POST", "/runs/import", content=run_archive(files), headers=tar)
    _same(pair, "POST", "/runs/import", content=run_archive(files), headers=tar)
    record = _same(pair, "GET", "/runs/<run-0>")[0]
    assert record["backend_name"] is None
    assert record["submitted_by"] == _same(pair, "GET", "/me")[0]["name"]
    _same(pair, "GET", "/runs", compare=_runs)
    _same(pair, "GET", "/runs?state=succeeded&group=browser")
    _same(pair, "GET", "/runs/<run-0>/wait?timeout=0")
    _same(pair, "GET", "/runs/<run-0>/progress")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares/file?path=summary.json")
    _same(pair, "GET", "/runs/<run-0>/outputs/squares/file?path=squares/2.json")
    _same(pair, "GET", "/runs/<run-0>/logs/squares")
    _same(pair, "GET", "/runs/<run-0>/tasks/squares/workers")
    _same(pair, "POST", "/compare", json={"runs": ["<run-0>"]})
    _same(pair, "GET", "/runs/import")
    _same(pair, "DELETE", "/runs/import")
    _same(pair, "POST", "/runs/<run-0>/cancel")
    for running in pair:
        runs = running.root / local.LOCAL_DIR / "store" / "runs"
        assert sorted(p.name for p in runs.iterdir()) == [run_id]
    # the controllers leave an ended run as it is
    time.sleep(1.5)
    assert _same(pair, "GET", "/runs/<run-0>")[0] == record
    _same(pair, "DELETE", "/runs/<run-0>", compare=lambda r: {**r, "bytes_freed": None})
    _same(pair, "GET", "/runs", compare=_runs)
