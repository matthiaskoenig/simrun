"""Record the exchanges of the python service which the Rust service replays.

The HTTP API of the Rust service (`crates/simrun-service`) is the one of
`frontend/src/api/openapi.json`, which the python service answers. This script runs
scripted scenarios against the python service on its `FakeBackend` in process (the
app of `create_app` in a `TestClient`, with the settings of a cluster: the tokens of
the owner, the owner's agent, another person and their agent, nodes of which one is
reserved, the default image) and writes every request, the status, the headers
which matter and the normalized body into `crates/simrun-service/tests/data/
exchanges/<scenario>.json`, together with the changes of the backend between the
requests (a workflow started, finished or failed, a pod placed, a log, the files a
worker writes into the store). `crates/simrun-service/tests/contract.rs` builds the
Rust service with the same settings over its own `FakeBackend`, replays every
exchange and compares, and checks every answer against the response schema of
`openapi.json`. `tests/test_exchanges.py` fails when a recording is out of date.

The normalization replaces what differs between two runs of the same scenario: the
ids of runs (`<run-0>`, in the order they appear), of edit sessions (`<edit-0>`) and
of their requests (`<request-0>`), the times (`<time>`) and the directory of the
service (`<root>`). A request names a run by its placeholder, which the replay
replaces with the id its own service gave.

```bash
uv run python scripts/exchanges.py            # write
uv run python scripts/exchanges.py --check    # compare, exit 1 on a difference
```
"""

import argparse
import base64
import dataclasses
import io
import json
import os
import re
import socket
import sys
import tarfile
import tempfile
import threading
import time
from collections.abc import Callable, Generator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import httpx
import uvicorn
import yaml
from pydantic import BaseModel

from simrun.config import ClusterConfig
from simrun.demo import SQUARES, SquaresSettings
from simrun.ledger import Ledger
from simrun.manifest import manifest_of
from simrun.planner import Node
from simrun.plugins import ResourceHint, TaskType
from simrun.plugins_builtin import COMMAND
from simrun.service.app import ServiceSettings, create_app
from simrun.service.backend import Placement
from simrun.service.controller import Controller
from simrun.snapshot import FileEntry, Scan
from simrun.testing import TOKENS, FakeBackend, browser_run_files, run_archive
from simrun.worker import WorkerReport

ROOT = Path(__file__).resolve().parent.parent
EXCHANGES = ROOT / "crates" / "simrun-service" / "tests" / "data" / "exchanges"
OPENAPI = ROOT / "frontend" / "src" / "api" / "openapi.json"

RUN_ID = re.compile(r"\b\d{8}-\d{6}-[0-9a-f]{6}\b")
REQUEST_ID = re.compile(r"\b[0-9a-f]{32}\b")
EDIT_ID = re.compile(r"\b[0-9a-f]{12}\b")
TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)?")
# the response headers of the contract, besides the status and the body
HEADERS = ("content-type", "content-disposition", "www-authenticate")
GB = 1024**3


class ReportSettings(BaseModel):
    """The settings of `demo.report`."""

    title: str = "report"


class SubsetSettings(SquaresSettings):
    """The settings of `demo.subset`."""

    subset: str = "all"


# the task types of the tests of the service (`tests/conftest.py`), which the Rust
# service of the replay has as `simrun_service::testing::test_types`
TYPES: dict[str, TaskType] = {
    SQUARES.name: SQUARES,
    COMMAND.name: COMMAND,
    "demo.report": TaskType(
        name="demo.report",
        settings=ReportSettings,
        command="report --settings {settings} --out {out}",
        hint=ResourceHint(memory_base_gb=0.5, memory_per_worker_gb=1.0),
    ),
    "demo.subset": dataclasses.replace(
        SQUARES, name="demo.subset", settings=SubsetSettings, cost_setting="subset"
    ),
}

# a cluster of four nodes: a large one, two small ones, and one which is reserved
NODES = [
    Node("srv-01", 104, 1000),
    Node("srv-02", 40, 188),
    Node("srv-03", 40, 188, allocatable_cores=39.5, allocatable_memory_gb=187.6),
    Node("srv-04", 40, 188, reserved_by="maintenance"),
]


@dataclasses.dataclass
class Config:
    """The settings of the service and of its backend of a scenario.

    Attributes:
        default_image: The image of a run whose model has no `pyproject.toml`.
        kind: Where the backend runs the runs, `cluster` or `local`.
        extra_workers: Whether a split task may run as several pods.
    """

    default_image: str | None = "localhost:5000/base:1"
    kind: str = "cluster"
    extra_workers: bool = True

    def header(self) -> dict[str, Any]:
        """The service of the scenario as the replay builds it."""
        return {
            "owner": "mk",
            "tokens": TOKENS,
            "registry": "localhost:5000",
            "default_image": self.default_image,
            "events_poll_s": 0.05,
            "events_max_s": 0.3,
            "backend": {
                "kind": self.kind,
                "extra_workers": self.extra_workers,
                "runs_images": True,
                "nodes": [dataclasses.asdict(n) for n in NODES],
            },
            "task_types": [manifest_of(t) for t in TYPES.values()],
        }


class Recorder:
    """The python service of a scenario and the steps recorded against it."""

    def __init__(self, root: Path, config: Config) -> None:
        """Start the service in `root`.

        Args:
            root: An empty directory of the service.
            config: The settings of the scenario.
        """
        self.root = root
        self.config = config
        self.ids: dict[str, str] = {}
        self.steps: list[dict[str, Any]] = []
        self._last_second = 0
        self._background: dict[str, tuple[threading.Thread, dict[str, Any]]] = {}

    @contextmanager
    def running(self) -> Generator[Recorder]:
        """The app on a socket of this machine for the time of the scenario."""
        tokens = self.root / "tokens.yaml"
        tokens.write_text(yaml.safe_dump(TOKENS))
        settings = ServiceSettings(
            store=self.root / "store",
            db=self.root / "db" / "resources.sqlite",
            tokens=tokens,
            owner="mk",
            cluster=ClusterConfig(registry="localhost:5000"),
            poll_s=3600.0,
            events_poll_s=0.05,
            events_max_s=0.3,
            default_image=self.config.default_image,
            web=None,
        )
        self.settings = settings
        self.backend = FakeBackend(nodes=[dataclasses.replace(n) for n in NODES])
        self.backend.kind = self.config.kind  # ty: ignore[invalid-assignment]
        self.backend.extra_workers = self.config.extra_workers
        self.backend.store = settings.store
        self.app = create_app(settings, self.backend, TYPES)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        server = uvicorn.Server(
            uvicorn.Config(self.app, host="127.0.0.1", port=port, log_level="warning")
        )
        thread = threading.Thread(target=server.run, daemon=True)
        thread.start()
        deadline = time.monotonic() + 30
        while not server.started:
            assert time.monotonic() < deadline, "the service did not start"
            time.sleep(0.01)
        try:
            with httpx.Client(
                base_url=f"http://127.0.0.1:{port}", timeout=120
            ) as client:
                self.client = client
                yield self
        finally:
            server.should_exit = True
            thread.join(30)

    @property
    def controller(self) -> Controller:
        """The controller of the app."""
        return self.app.state.controller

    # normalization

    def _name(self, found: str, prefix: str) -> str:
        if found not in self.ids:
            count = sum(n.startswith(f"<{prefix}-") for n in self.ids.values())
            self.ids[found] = f"<{prefix}-{count}>"
        return self.ids[found]

    def normalize(self, value: Any) -> Any:
        """The ids by their order, the times and the root replaced."""
        if isinstance(value, dict):
            return {self.normalize(k): self.normalize(v) for k, v in value.items()}
        if isinstance(value, list):
            return [self.normalize(v) for v in value]
        if isinstance(value, str):
            text = value.replace(str(self.root), "<root>")
            text = TIME.sub("<time>", text)
            text = RUN_ID.sub(lambda m: self._name(m.group(), "run"), text)
            text = REQUEST_ID.sub(lambda m: self._name(m.group(), "request"), text)
            return EDIT_ID.sub(lambda m: self._name(m.group(), "edit"), text)
        return value

    def named(self, text: str) -> str:
        """A text with the known ids replaced by their placeholders."""
        for found, name in self.ids.items():
            text = text.replace(found, name)
        return text

    def real(self, text: str) -> str:
        """A text with the placeholders replaced by the ids of this service."""
        for found, name in self.ids.items():
            text = text.replace(name, found)
        return text

    def run_id(self, name: str) -> str:
        """The id of a run by its placeholder."""
        return self.real(name)

    # requests

    def call(
        self,
        method: str,
        path: str,
        token: str | None = "t-mk",
        json_body: Any = None,
        content: bytes | None = None,
        headers: dict[str, str] | None = None,
        background: str | None = None,
        note: str | None = None,
    ) -> Any:
        """Send a request and record it with its answer.

        Args:
            method: The method.
            path: The path with the query; placeholders name runs and sessions.
            token: The bearer token, None for none.
            json_body: A JSON body, with placeholders.
            content: A raw body, sent as it is (base64 in the recording).
            headers: Further request headers.
            background: Send it in a thread, answered at `join` of this name.
            note: What the exchange shows, kept in the recording.

        Returns:
            The normalized answer, None for one in the background.
        """
        request: dict[str, Any] = {"method": method, "path": path}
        if token is not None:
            request["token"] = token
        sent = dict(headers or {})
        if sent:
            request["headers"] = sent
        if token is not None:
            sent["Authorization"] = f"Bearer {token}"
        kwargs: dict[str, Any] = {"headers": sent}
        if json_body is not None:
            request["json"] = json_body
            kwargs["content"] = self.real(json.dumps(json_body)).encode()
            sent.setdefault("Content-Type", "application/json")
        elif content is not None:
            request["body_base64"] = base64.b64encode(content).decode()
            kwargs["content"] = content
        step: dict[str, Any] = {}
        if note is not None:
            step["note"] = note
        step["request"] = request
        if background is not None:
            step["background"] = background
        real_path = self.real(path)

        if (method, path) == ("POST", "/runs"):
            self._new_second()

        def send() -> None:
            started = time.monotonic()
            response = self.client.request(method, real_path, **kwargs)
            if os.environ.get("SIMRUN_EXCHANGES_TRACE"):
                took = time.monotonic() - started
                print(
                    f"{took:6.2f} s {method} {path} {response.status_code}",
                    file=sys.stderr,
                )
            step.update(self._answer(response))

        self.steps.append(step)
        if background is not None:
            thread = threading.Thread(target=send)
            thread.start()
            self._background[background] = (thread, step)
            return None
        send()
        self._settle()
        return step.get("json", step.get("text"))

    def _new_second(self) -> None:
        """Wait for a second without a submission.

        A run id begins with the second of its submission and a random part, and
        the runs are listed by their ids, so two runs of one second would be listed
        in a random order.
        """
        while int(time.time()) == self._last_second:
            time.sleep(0.01)
        self._last_second = int(time.time())

    def join(self, name: str) -> Any:
        """Wait for the answer of a request in the background."""
        thread, step = self._background.pop(name)
        thread.join(120)
        assert not thread.is_alive(), f"{name} did not answer"
        self.steps.append({"join": name})
        self._settle()
        return step.get("json")

    def _answer(self, response: Any) -> dict[str, Any]:
        answer: dict[str, Any] = {"status": response.status_code}
        headers = {
            k: self.normalize(response.headers[k])
            for k in HEADERS
            if k in response.headers
        }
        if headers:
            answer["headers"] = headers
        kind = response.headers.get("content-type", "")
        if not response.content:
            pass
        elif kind.startswith("application/json"):
            answer["json"] = self.normalize(response.json())
        elif kind.startswith("text/event-stream"):
            answer["events"] = self._events(response.text)
        elif kind.startswith("application/x-tar"):
            answer["archive"] = _members(response.content)
        elif response.content:
            answer["text"] = self.normalize(response.content.decode())
        return answer

    def _events(self, text: str) -> list[dict[str, Any]]:
        events = []
        for block in text.split("\n\n"):
            fields = dict(
                line.split(": ", 1) for line in block.splitlines() if ": " in line
            )
            if "event" in fields:
                data = self.normalize(json.loads(fields["data"]))
                events.append({"event": fields["event"], "data": data})
        return events

    def _settle(self) -> None:
        """Wait until no submission of a run is in flight."""
        deadline = time.monotonic() + 60
        runs = [i for i, n in self.ids.items() if n.startswith("<run-")]
        while any(self.controller.in_flight(r) for r in runs):
            assert time.monotonic() < deadline, "a submission did not end"
            time.sleep(0.01)

    # changes of the backend and of the store

    def act(self, action: str, **fields: Any) -> None:
        """Change the backend or the store, as the replay does."""
        self.steps.append({"action": action, **fields})
        backend = self.backend
        workflow = f"simrun-{self.run_id(fields['run'])}" if "run" in fields else ""
        match action:
            case "start":
                backend.start(workflow)
            case "finish":
                backend.finish(workflow)
            case "fail":
                backend.fail(workflow, fields["node"])
            case "set_node":
                backend.set_node(workflow, fields["node"], fields["phase"])
            case "fail_attempt":
                backend.fail_attempt(
                    workflow,
                    fields["worker"],
                    exit_code=fields.get("exit_code"),
                    oom_killed=fields.get("oom_killed", False),
                )
            case "add_log":
                backend.add_log(
                    workflow,
                    fields["task"],
                    fields["node"],
                    fields["text"],
                    done=fields.get("done", True),
                )
            case "place":
                backend.place(Placement(workflow=workflow, **fields["placement"]))
            case "write":
                base = self.settings.store / self.real(fields["dir"])
                for rel, text in fields["files"].items():
                    path = base / rel
                    if rel.endswith("/"):
                        path.mkdir(parents=True, exist_ok=True)
                        continue
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text)
            case "reconcile":
                self.controller.reconcile()
            case _:
                raise ValueError(f"unknown action {action}")


def _literal_times(value: Any) -> Any:
    """A normalized answer sent back: its times a time of the past."""
    return json.loads(json.dumps(value).replace("<time>", "2026-11-29T10:00:00Z"))


def _members(data: bytes) -> list[dict[str, Any]]:
    """The members of a tar: name, type and the text of a file."""
    members = []
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        for member in tar.getmembers():
            entry: dict[str, Any] = {
                "name": member.name,
                "type": "dir" if member.isdir() else "file",
            }
            if member.isfile():
                handle = tar.extractfile(member)
                assert handle is not None
                entry["text"] = handle.read().decode()
            members.append(entry)
    return members


def _files_of(directory: Path) -> dict[str, str]:
    """The files and directories below a directory, as `write` creates them."""
    files: dict[str, str] = {}
    for path in sorted(directory.rglob("*")):
        rel = path.relative_to(directory).as_posix()
        files[f"{rel}/" if path.is_dir() else rel] = (
            "" if path.is_dir() else path.read_text()
        )
    return files


def squares(n: int = 4, **task: Any) -> dict[str, Any]:
    """The workflow of the squares."""
    return {
        "name": "demo",
        "tasks": [
            {"id": "squares", "type": "demo.squares", "settings": {"n": n}, **task}
        ],
    }


def two_tasks() -> dict[str, Any]:
    """The squares and a command which reads them."""
    workflow = squares(6)
    workflow["tasks"].append(
        {
            "id": "sum",
            "type": "command",
            "settings": {
                "image": "localhost:5000/tools:1",
                "args": ["sum"],
                "cores": 1,
                "memory_gb": 1,
            },
            "inputs": {"a": "squares.squares"},
        }
    )
    return workflow


def provenance(name: str, snapshot: str) -> dict[str, Any]:
    """The provenance of a source."""
    return {
        "name": name,
        "branch": "develop",
        "commit": "0" * 40,
        "dirty": True,
        "changed_files": ["M a.py"],
        "diff_sha256": "ab" * 32,
        "snapshot": snapshot,
        "patch": None,
    }


def placement(**kw: Any) -> dict[str, Any]:
    """A pod of the squares, without its workflow."""
    values = {
        "dag_task": "squares-w0",
        "pod": "pod-w0",
        "node": "srv-02",
        "phase": "Running",
        "cores": 4.0,
        "memory_gb": 6.0,
        "worker": "squares-w0",
    }
    return {**values, **kw}


def _progress(*units: tuple[str, int]) -> str:
    return "".join(
        json.dumps(
            {
                "time": "2026-11-07T00:00:00+00:00",
                "worker": w,
                "event": "unit_done",
                "unit": u,
            }
        )
        + "\n"
        for w, u in units
    )


def _report(**kw: Any) -> str:
    return json.dumps(dataclasses.asdict(WorkerReport(**kw)), indent=2)


def _ledger(n: int, claims: dict[int, str]) -> dict[str, str]:
    with tempfile.TemporaryDirectory() as tmp:
        ledger = Ledger.create(Path(tmp) / "units", n)
        for index, worker in claims.items():
            while (claimed := ledger.claim(worker)) is not None and claimed != index:
                pass
        return {f"units/{k}": v for k, v in _files_of(Path(tmp) / "units").items()}


# the scenarios


def routes(r: Recorder) -> None:
    """Every path and method of the document.

    A method of a route needs a token (401), one of no route of its path is
    refused (405); an unknown path is 404.
    """
    document = json.loads(OPENAPI.read_text())
    for path, operations in document["paths"].items():
        concrete = re.sub(r"\{[^}]+\}", "x", path)
        for method in ("get", "post", "put", "delete", "patch"):
            if method in operations:
                r.call(method.upper(), concrete, token=None)
            else:
                r.call(method.upper(), concrete)
    r.call("GET", "/runs", token="wrong", note="a token which is not one")
    r.call("GET", "/nope")
    r.call("GET", "/nope", token=None)
    for path in ("/docs", "/redoc", "/openapi.json", "/ui/"):
        r.call("GET", path, note="no documentation and no web app")


def read_models(r: Recorder) -> None:
    """The read models, the validation and the estimates.

    The identities, the task types, the backends, the servers, the validation, the
    YAML of a workflow, the estimates and their context, by every identity.
    """
    for token in TOKENS:
        r.call("GET", "/me", token=token)
        r.call("POST", "/estimate/context", token=token, json_body={})
    r.call("GET", "/task-types")
    r.call("GET", "/task-types/manifests")
    r.call("GET", "/task-types/demo.squares/modules/m.wasm")
    r.call("GET", "/task-types/nope/modules/dir/m.wasm")
    r.call("GET", "/backends")
    for token in TOKENS:
        r.call("GET", "/servers", token=token)
    r.call("GET", "/usage")
    r.call("GET", "/runs")
    r.call("GET", "/edits")
    # validation
    r.call("POST", "/validate", json_body=squares())
    bad = squares()
    bad["tasks"][0]["type"] = "nope"
    r.call("POST", "/validate", json_body=bad)
    r.call("POST", "/validate", json_body=squares(settings={}))
    r.call("POST", "/validate", json_body=squares(settings={"n": 4, "sleep": 2}))
    cycle = {
        "name": "c",
        "tasks": [{"id": "a", "type": "command", "inputs": {"x": "a.out"}}],
    }
    r.call("POST", "/validate", json_body=cycle)
    staged = two_tasks()
    staged["tasks"][1]["stage"] = ["a"]
    r.call("POST", "/validate", json_body=staged)
    r.call("POST", "/validate", json_body={"tasks": [{"id": "a"}, {"id": "a"}]})
    r.call("POST", "/validate", json_body=[1])
    r.call(
        "POST", "/validate", content=b"{", headers={"Content-Type": "application/json"}
    )
    r.call("POST", "/validate")
    # the YAML of a workflow
    r.call("POST", "/workflows/yaml", json_body=two_tasks())
    multiline = squares()
    multiline["description"] = "two\nlines"
    r.call("POST", "/workflows/yaml", json_body=multiline)
    r.call("POST", "/workflows/yaml", json_body={"name": 1})
    # estimates, by identity: the priority is the one of the caller
    for token in TOKENS:
        r.call("POST", "/estimate", token=token, json_body={"workflow": squares(12)})
    r.call(
        "POST",
        "/estimate",
        json_body={"workflow": two_tasks(), "split": "single-server"},
    )
    for scratch in (2, 2.5, 0):
        scratched = two_tasks()
        scratched["tasks"][1]["settings"]["scratch_gb"] = scratch
        r.call(
            "POST",
            "/estimate",
            json_body={"workflow": scratched},
            note="the scratch of a command",
        )
    r.call(
        "POST",
        "/estimate",
        json_body={"workflow": squares(40, resources={"memory_per_worker_gb": 8})},
    )
    r.call(
        "POST",
        "/estimate",
        json_body={
            "workflow": {**squares(400), "split": "fastest"},
            "reserve": "srv-02",
        },
    )
    r.call("POST", "/estimate", json_body={"workflow": squares(1), "reserve": "x"})
    r.call("POST", "/estimate", json_body={"workflow": squares(1), "reserve": "srv-04"})
    r.call(
        "POST", "/estimate", json_body={"workflow": {**squares(1), "reserve": "srv-04"}}
    )
    r.call(
        "POST",
        "/estimate",
        json_body={"workflow": squares(4, resources={"memory_per_worker_gb": 5000})},
    )
    r.call("POST", "/estimate", json_body={"workflow": squares(-1)})
    r.call("POST", "/estimate", json_body={"workflow": bad})
    r.call("POST", "/estimate", json_body={"workflow": squares(), "split": "x"})
    r.call("POST", "/estimate", json_body={})
    # the context of an estimate refuses sources as a submission does
    r.call(
        "POST",
        "/estimate/context",
        json_body={"sources": [provenance("model", "")]},
        note="a source without a snapshot: the pods of a cluster need the code",
    )
    r.call(
        "POST",
        "/estimate/context",
        json_body={"sources": [provenance("model", "snapshots/model/gone")]},
    )
    r.call(
        "POST",
        "/estimate/context",
        json_body={"sources": [provenance("model", "../x")]},
    )
    r.call("POST", "/estimate/context", json_body={"sources": 1})


def runs(r: Recorder) -> None:
    """Runs from their submission to their end, by every identity.

    The priorities, the reservations, the states the backend drives the runs to,
    the read models of a run, cancel, delete, cleanup, usage and compare.
    """
    # a submission by every identity: the owner and the owner's agent have the
    # priority of the owner, another person the standard one, their agent the one
    # of an agent
    r.call(
        "POST",
        "/runs",
        json_body={"workflow": squares(40), "sources": [], "group": "g1"},
    )
    r.call("GET", "/runs/<run-0>")
    r.call(
        "POST",
        "/runs",
        token="t-mk-bot",
        json_body={"workflow": squares(4), "group": "g1"},
    )
    r.call("POST", "/runs", token="t-alice", json_body={"workflow": two_tasks()})
    r.call(
        "POST",
        "/runs",
        token="t-alice-bot",
        json_body={"workflow": squares(2), "group": "g2"},
    )
    for run in ("<run-1>", "<run-2>", "<run-3>"):
        r.call("GET", f"/runs/{run}")
    r.call("GET", "/runs")
    r.call("GET", "/runs?group=g1")
    r.call("GET", "/runs?owner=alice")
    r.call("GET", "/runs?agent=alice-bot")
    r.call("GET", "/runs?owner=mk&agent=mk-bot")
    r.call("GET", "/runs?state=queued")
    r.call("GET", "/runs?state=nope")
    # the refusals of a submission
    r.call(
        "POST", "/runs", json_body={"workflow": squares(settings={"n": 4, "sleep": 2})}
    )
    r.call("POST", "/runs", json_body={"workflow": squares(-1)})
    r.call("POST", "/runs", json_body={"sources": 1, "split": "x"})
    r.call("POST", "/runs", json_body={"workflow": squares(), "local_commands": "ssh"})
    r.call(
        "POST",
        "/runs",
        json_body={"workflow": squares(), "sources": [provenance("model", "")]},
    )
    r.call(
        "POST",
        "/runs",
        json_body={
            "workflow": squares(),
            "sources": [provenance("model", "snapshots/model/gone")],
        },
    )
    r.call(
        "POST",
        "/runs",
        json_body={"workflow": squares(), "sources": [provenance("model", "/abs")]},
    )
    r.call(
        "POST",
        "/runs",
        json_body={"workflow": squares(4, resources={"memory_per_worker_gb": 5000})},
    )
    # reservations: a node reserved on submit, refused to the next run while it
    # holds it, and released at the end of the run
    r.call("POST", "/runs", json_body={"workflow": squares(4), "reserve": "srv-02"})
    r.call("GET", "/runs/<run-4>")
    r.call("GET", "/servers")
    r.call("POST", "/runs", json_body={"workflow": squares(4), "reserve": "srv-02"})
    r.call("POST", "/runs", json_body={"workflow": {**squares(4), "reserve": "srv-02"}})
    r.call("POST", "/runs", json_body={"workflow": squares(4), "reserve": "srv-04"})
    r.call("POST", "/runs", json_body={"workflow": squares(4), "reserve": "srv-99"})
    r.call("POST", "/estimate", json_body={"workflow": squares(4), "reserve": "srv-02"})
    r.act("finish", run="<run-4>")
    r.act("reconcile")
    r.call("GET", "/runs/<run-4>")
    r.call("GET", "/servers", note="the node of a run which ended is free again")
    # a run which runs: its pods on the servers, its workers and progress
    task_dir = "runs/<run-0>/tasks/squares"
    r.act(
        "write",
        dir=task_dir,
        files={
            "workers/squares-w0-0.json": _report(
                worker="squares-w0",
                node="srv-01",
                processes=8,
                units_done=[0, 1, 2],
                peak_memory_bytes=2 * GB,
                memory_limit_bytes=4 * GB,
            ),
            "progress.jsonl": _progress(
                ("squares-w0", 0), ("squares-w0", 1), ("squares-w0", 2)
            )
            + '{"time": "t", "loss": 0.5}\n',
            **_ledger(40, {0: "squares-w1"}),
        },
    )
    r.act("place", run="<run-0>", placement=placement(node="srv-01"))
    r.act(
        "place",
        run="<run-0>",
        placement=placement(
            dag_task="squares-extra", pod="pod-w1", node="srv-03", worker="squares-w1"
        ),
    )
    r.act(
        "place",
        run="<run-0>",
        placement=placement(
            dag_task="squares-extra",
            pod="pod-w2",
            node=None,
            phase="Pending",
            worker="squares-w2",
        ),
    )
    r.act(
        "add_log",
        run="<run-0>",
        task="squares",
        node="squares-w0(0)",
        text="".join(f"a {i}\n" for i in range(5)),
    )
    r.act(
        "add_log",
        run="<run-0>",
        task="squares",
        node="squares-extra(0:1)",
        text="b 0\nb 1\n",
        done=False,
    )
    r.act("start", run="<run-0>")
    r.act("reconcile")
    r.call("GET", "/runs/<run-0>")
    r.call("GET", "/runs/<run-0>/progress")
    r.call("GET", "/runs/<run-0>/tasks/squares/workers")
    r.call("GET", "/runs/<run-0>/tasks/nope/workers")
    r.call("GET", "/runs/nope/tasks/squares/workers")
    r.call("GET", "/servers")
    r.call("GET", "/runs/<run-0>/logs/squares")
    r.call("GET", "/runs/<run-0>/logs/squares?tail_lines=1")
    r.call("GET", "/runs/<run-0>/logs/squares?tail_lines=-1")
    r.call("GET", "/runs/<run-0>/logs/nope")
    r.call("GET", "/runs/<run-0>/wait?timeout=0")
    r.call("GET", "/runs/<run-0>/wait?timeout=301")
    r.call("GET", "/runs/<run-0>/wait?timeout=x")
    r.call("GET", "/runs?state=running")
    r.call("DELETE", "/runs/<run-0>", note="a run which has not ended is not deleted")
    # the run succeeds: its outputs, kept logs, comparison
    r.act(
        "write",
        dir=f"{task_dir}/out",
        files={
            "summary.json": json.dumps({"n": 40, "sum": 20540}),
            "squares/0.json": json.dumps({"i": 0, "square": 0}),
            "squares/3.json": json.dumps({"i": 3, "square": 9}),
            "empty/": "",
        },
    )
    r.act("finish", run="<run-0>")
    r.act("reconcile")
    r.call("GET", "/runs/<run-0>")
    r.call("GET", "/runs/<run-0>/wait?timeout=10")
    r.call("GET", "/runs/<run-0>/progress")
    r.call("GET", "/runs/<run-0>/outputs/squares")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=squares/3.json")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=summary.json")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=../settings.json")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=squares")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=nope.json")
    r.call("GET", "/runs/<run-0>/outputs/squares/file")
    r.call("GET", "/runs/<run-0>/outputs/squares/archive")
    r.call("GET", "/runs/<run-0>/outputs/nope")
    r.call("GET", "/runs/<run-0>/outputs/nope/archive")
    r.call("GET", "/runs/nope/outputs/squares")
    r.call(
        "GET", "/runs/<run-0>/logs/squares", note="the logs kept at the end of the task"
    )
    r.call("GET", "/runs/<run-0>/logs/squares?tail_lines=2")
    r.call("GET", "/runs/<run-0>/tasks/squares/workers")
    # a run which fails, one which is cancelled
    r.act("start", run="<run-1>")
    r.act("fail", run="<run-1>", node="squares")
    r.act("set_node", run="<run-1>", node="squares-w0", phase="Failed")
    r.act("reconcile")
    r.call("GET", "/runs/<run-1>")
    r.call("GET", "/runs/<run-1>/wait")
    r.call("POST", "/runs/<run-1>/cancel", note="a run which ended is not cancelled")
    r.call("POST", "/runs/<run-2>/cancel", token="t-alice")
    r.act("reconcile")
    r.call("GET", "/runs/<run-2>")
    r.call("POST", "/runs/nope/cancel")
    # a run whose pod was killed by the out of memory killer is retried
    r.act("start", run="<run-3>")
    r.act(
        "fail_attempt",
        run="<run-3>",
        worker="squares-w0",
        exit_code=137,
        oom_killed=True,
    )
    r.act("reconcile")
    r.call("GET", "/runs/<run-3>")
    r.call("GET", "/runs/<run-3>/tasks/squares/workers")
    r.call("GET", "/runs?state=succeeded")
    r.call("GET", "/runs?state=failed")
    r.call("GET", "/runs?state=cancelled")
    # comparison, usage, cleanup and delete
    r.call("POST", "/compare", json_body={"runs": ["<run-0>", "<run-1>"]})
    r.call("POST", "/compare", json_body={"runs": ["<run-0>", "nope"]})
    r.call("POST", "/compare", json_body={"runs": "x"})
    r.call("GET", "/usage")
    r.call("POST", "/cleanup", json_body={"older_than_days": 0, "dry_run": True})
    r.call(
        "POST",
        "/cleanup",
        json_body={"older_than_days": 0, "failed_only": True, "dry_run": True},
    )
    r.call("POST", "/cleanup", json_body={"older_than_days": 30})
    r.call("POST", "/cleanup", json_body={"older_than_days": -1})
    r.call(
        "POST",
        "/cleanup",
        json_body={"older_than_days": 0, "group": "g1", "failed_only": True},
    )
    r.call("GET", "/runs")
    r.call("DELETE", "/runs/<run-2>")
    r.call("DELETE", "/runs/<run-2>")
    r.call("DELETE", "/runs/nope")
    r.call("GET", "/runs/<run-2>")
    r.call("GET", "/usage")
    # the priority is the one of the identity: an agent cannot ask for another
    body = {"workflow": squares(2), "priority": "owner", "group": "g2"}
    r.call("POST", "/estimate", token="t-alice-bot", json_body=body)
    r.call("POST", "/runs", token="t-alice-bot", json_body=body)
    r.call("GET", "/runs/<run-5>", token="t-alice-bot")
    r.call("GET", "/runs?agent=alice-bot&group=g2")


def snapshots(r: Recorder) -> None:
    """The upload of a snapshot, and a run of it."""
    content = b"model\n"
    import hashlib

    digest = hashlib.sha256(content).hexdigest()
    files = [{"path": "model.txt", "mode": 0o444, "sha256": digest, "link": None}]
    r.call("POST", "/snapshots/model/missing", json_body=files)
    r.call("POST", "/snapshots/model/missing", json_body=[])
    r.call("POST", "/snapshots/.x/missing", json_body=[])
    r.call(
        "POST",
        "/snapshots/m/missing",
        json_body=[{"path": "/a", "mode": 1, "sha256": None, "link": "b"}],
    )
    r.call("POST", "/snapshots/m/missing", json_body={"path": "a"})
    scan = Scan(
        branch="main",
        commit="1" * 40,
        dirty=False,
        changed_files=[],
        patch=b"",
        files=[FileEntry.model_validate(f) for f in files],
        dirs={},
    )
    tar = io.BytesIO()
    with tarfile.open(fileobj=tar, mode="w") as archive:
        info = tarfile.TarInfo("model.txt")
        info.size = len(content)
        info.mtime = 0
        archive.addfile(info, io.BytesIO(content))

    def multipart(parts: list[tuple[str, bytes, str | None]]) -> bytes:
        body = b""
        for name, data, filename in parts:
            disposition = f'form-data; name="{name}"'
            if filename is not None:
                disposition += f'; filename="{filename}"'
            body += (
                f"--contract\r\nContent-Disposition: {disposition}\r\n\r\n".encode()
                + data
                + b"\r\n"
            )
        return body + b"--contract--\r\n"

    form = {"Content-Type": "multipart/form-data; boundary=contract"}
    scan_json = scan.model_dump_json().encode()
    r.call(
        "POST",
        "/snapshots/model",
        content=multipart(
            [("scan", scan_json, None), ("files", tar.getvalue(), "files.tar")]
        ),
        headers=form,
    )
    r.call(
        "POST", "/snapshots/model/missing", json_body=files, note="the store has it now"
    )
    r.call(
        "POST",
        "/snapshots/model",
        content=multipart([("scan", scan_json, None)]),
        headers=form,
    )
    empty = io.BytesIO()
    tarfile.open(fileobj=empty, mode="w").close()
    other = scan.model_copy(
        update={
            "files": [
                FileEntry(path="other.txt", mode=0o444, sha256="0" * 64, link=None)
            ]
        }
    )
    r.call(
        "POST",
        "/snapshots/other",
        content=multipart(
            [
                ("scan", other.model_dump_json().encode(), None),
                ("files", empty.getvalue(), "files.tar"),
            ]
        ),
        headers=form,
        note="a file whose content neither the tar nor the store has",
    )
    r.call(
        "POST",
        "/snapshots/model",
        content=multipart(
            [("scan", b"{", None), ("files", empty.getvalue(), "files.tar")]
        ),
        headers=form,
    )
    r.call("POST", "/snapshots/model", json_body={})
    r.call("POST", "/snapshots/.x", content=b"", headers=form)
    # a run of the snapshot; its model has no pyproject.toml: the default image
    found = sorted((r.settings.store / "snapshots" / "model").iterdir())
    snapshot = (
        next(p for p in found if p.is_dir()).relative_to(r.settings.store).as_posix()
    )
    source = provenance("model", snapshot)
    r.call("POST", "/estimate/context", json_body={"sources": [source]})
    r.call("POST", "/runs", json_body={"workflow": squares(4), "sources": [source]})
    r.call("GET", "/runs/<run-0>")


def no_default_image(r: Recorder) -> None:
    """A service without a default image: a run which needs one is refused."""
    r.call("POST", "/runs", json_body={"workflow": squares(4)})
    command = two_tasks()
    command["tasks"] = command["tasks"][1:]
    command["tasks"][0].pop("inputs")
    r.call(
        "POST", "/runs", json_body={"workflow": command}, note="a command has its image"
    )
    r.call("GET", "/runs/<run-0>")


def single_server(r: Recorder) -> None:
    """A backend of one machine without extra workers: one pod per split task."""
    r.call("GET", "/backends")
    r.call("POST", "/estimate/context", json_body={})
    r.call("POST", "/estimate", json_body={"workflow": squares(400)})
    r.call("POST", "/runs", json_body={"workflow": squares(400)})
    r.call("GET", "/runs/<run-0>")


def imports(r: Recorder) -> None:
    """A run of the browser taken into the store, and its refusals."""
    run_id = "20261129-100000-abc123"
    files = browser_run_files(run_id)
    tar = {"Content-Type": "application/x-tar"}
    record = json.loads(files["run.json"])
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
    for change in ({"id": "r1"}, {"state": "running"}, {"tasks": {}}):
        changed = {**files, "run.json": json.dumps({**record, **change}).encode()}
        refused.append((run_archive(changed), tar))
    for archive, headers in refused:
        r.call("POST", "/runs/import", content=archive, headers=headers)
    r.call("GET", "/runs")
    r.call(
        "POST",
        "/runs/import",
        token="t-alice-bot",
        content=run_archive(files),
        headers=tar,
    )
    r.call("POST", "/runs/import", content=run_archive(files), headers=tar)
    r.call("GET", "/runs/<run-0>")
    r.call("GET", "/runs?owner=alice")
    r.call("GET", "/runs/<run-0>/wait?timeout=0")
    r.call("GET", "/runs/<run-0>/progress")
    r.call("GET", "/runs/<run-0>/outputs/squares")
    r.call("GET", "/runs/<run-0>/outputs/squares/file?path=summary.json")
    r.call("GET", "/runs/<run-0>/outputs/squares/archive")
    r.call("GET", "/runs/<run-0>/logs/squares")
    r.call("GET", "/runs/<run-0>/tasks/squares/workers")
    r.call("GET", "/runs/<run-0>/events")
    r.call("POST", "/compare", json_body={"runs": ["<run-0>"]})
    r.call("GET", "/runs/import")
    r.call("DELETE", "/runs/import")
    r.call("POST", "/runs/<run-0>/cancel")
    r.call("DELETE", "/runs/<run-0>")
    r.call("GET", "/runs")


def edits(r: Recorder) -> None:
    """An edit session of a person.

    The command which answers its requests, and the refusals of another identity.
    """
    body = {
        "host": "h",
        "path": "/w.yaml",
        "workflow": squares(2),
        "file_sha256": "s0",
        "sources": [],
        "tree": [{"name": "m", "branch": "main", "commit": "c", "changed_files": []}],
    }
    r.call("POST", "/edits", json_body=body)
    r.call("POST", "/edits", json_body={"host": "h"})
    r.call("GET", "/edits")
    r.call(
        "GET", "/edits", token="t-alice", note="the sessions of the owner of the caller"
    )
    r.call("GET", "/edits/<edit-0>")
    r.call("GET", "/edits/<edit-0>", token="t-alice", note="any identity may look")
    r.call("GET", "/edits/nope")
    r.call("GET", "/edits/<edit-0>/requests?timeout=0")
    r.call("GET", "/edits/<edit-0>/requests?timeout=31")
    r.call("GET", "/edits/<edit-0>/requests?timeout=0", token="t-alice")
    r.call("GET", "/edits/<edit-0>", note="connected")
    state = {"workflow": squares(3), "file_sha256": "s1", "tree": []}
    r.call("PUT", "/edits/<edit-0>/state", json_body=state)
    r.call("PUT", "/edits/<edit-0>/state", token="t-alice", json_body=state)
    r.call("PUT", "/edits/<edit-0>/state", json_body={"workflow": 1})
    r.call("POST", "/edits/<edit-0>/requests/x/result", json_body={"ok": True})
    r.call("POST", "/edits/<edit-0>/requests/x/result", json_body={"ok": "x"})
    # a save of the browser, answered by the command
    r.call(
        "POST",
        "/edits/<edit-0>/save",
        json_body={"workflow": squares(3), "base": "s1"},
        background="save",
    )
    r.call("GET", "/edits/<edit-0>/requests?timeout=10")
    r.call(
        "POST",
        "/edits/<edit-0>/requests/<request-0>/result",
        token="t-alice",
        json_body={"ok": True},
    )
    r.call(
        "POST",
        "/edits/<edit-0>/requests/<request-0>/result",
        json_body={"ok": True, "file_sha256": "s2"},
    )
    r.join("save")
    # a save the command refuses as a conflict, a run it refuses, a run it submits
    r.call(
        "POST",
        "/edits/<edit-0>/save",
        json_body={"workflow": squares(4), "base": "s1"},
        background="conflict",
    )
    r.call("GET", "/edits/<edit-0>/requests?timeout=10")
    r.call(
        "POST",
        "/edits/<edit-0>/requests/<request-1>/result",
        json_body={"ok": False, "status": 409, "detail": "the file changed"},
    )
    r.join("conflict")
    r.call(
        "POST",
        "/edits/<edit-0>/run",
        json_body={"workflow": squares(3), "group": "g"},
        background="refused",
    )
    r.call("GET", "/edits/<edit-0>/requests?timeout=10")
    r.call(
        "POST",
        "/edits/<edit-0>/requests/<request-2>/result",
        json_body={"ok": False, "status": 500, "detail": "the service is down"},
    )
    r.join("refused")
    r.call(
        "POST",
        "/edits/<edit-0>/run",
        json_body={"workflow": squares(3)},
        background="run",
    )
    r.call("GET", "/edits/<edit-0>/requests?timeout=10")
    submitted = r.call("POST", "/runs", json_body={"workflow": squares(3)})
    r.call(
        "POST",
        "/edits/<edit-0>/requests/<request-3>/result",
        json_body={"ok": True, "run": _literal_times(submitted)},
    )
    r.join("run")
    r.call(
        "POST",
        "/edits/<edit-0>/run",
        json_body={"workflow": squares(3)},
        background="norun",
    )
    r.call("GET", "/edits/<edit-0>/requests?timeout=10")
    r.call(
        "POST", "/edits/<edit-0>/requests/<request-4>/result", json_body={"ok": True}
    )
    r.join("norun")
    r.call("GET", "/edits/<edit-0>/events")
    r.call("GET", "/edits/nope/events")
    r.call("POST", "/edits/<edit-0>/close", token="t-alice")
    r.call("POST", "/edits/<edit-0>/close")
    r.call(
        "POST", "/edits/<edit-0>/save", json_body={"workflow": squares(3), "base": "s2"}
    )
    r.call("POST", "/edits/<edit-0>/run", json_body={"workflow": squares(3)})
    r.call("POST", "/edits/<edit-0>/save", json_body={"base": "s2"})
    r.call("GET", "/edits/<edit-0>")
    r.call("POST", "/edits/nope/close")


def events(r: Recorder) -> None:
    """The event streams of the runs, of a run and their refusals."""
    r.call("POST", "/runs", json_body={"workflow": squares(4), "group": "g"})
    r.call("POST", "/runs", token="t-alice", json_body={"workflow": squares(2)})
    r.call("GET", "/events")
    r.call("GET", "/events?group=g")
    r.call("GET", "/events?owner=alice&state=queued")
    r.call("GET", "/events?state=nope")
    r.call(
        "GET",
        "/runs/<run-0>/events",
        note="a run which runs: the stream ends after events_max_s",
    )
    r.act("finish", run="<run-0>")
    r.act("reconcile")
    r.call(
        "GET", "/runs/<run-0>/events", note="a run which ended: the stream is complete"
    )
    r.call("GET", "/runs/nope/events")


SCENARIOS: dict[str, tuple[Callable[[Recorder], None], Config]] = {
    "routes": (routes, Config()),
    "read_models": (read_models, Config()),
    "runs": (runs, Config()),
    "snapshots": (snapshots, Config()),
    "no_default_image": (no_default_image, Config(default_image=None)),
    "single_server": (single_server, Config(kind="local", extra_workers=False)),
    "imports": (imports, Config()),
    "edits": (edits, Config()),
    "events": (events, Config()),
}


def record(name: str) -> dict[str, Any]:
    """The recording of a scenario."""
    scenario, config = SCENARIOS[name]
    with (
        tempfile.TemporaryDirectory() as tmp,
        Recorder(Path(tmp), config).running() as r,
    ):
        scenario(r)
        assert not r._background, f"{name}: requests in the background were not joined"
        return {
            "scenario": name,
            "description": " ".join((scenario.__doc__ or "").split()),
            "service": config.header(),
            "steps": r.steps,
        }


def _text(recording: dict[str, Any]) -> str:
    """A recording as JSON, a step per line: compact and a readable diff."""
    head = json.dumps(
        {k: v for k, v in recording.items() if k != "steps"}, ensure_ascii=False
    )
    steps = (json.dumps(step, ensure_ascii=False) for step in recording["steps"])
    return head[:-1] + ', "steps": [\n' + ",\n".join(steps) + "\n]}\n"


def outputs() -> dict[Path, str]:
    """Every recording by its path."""
    return {EXCHANGES / f"{name}.json": _text(record(name)) for name in SCENARIOS}


def stale(files: dict[Path, str]) -> list[Path]:
    """The files whose content differs from what is written, and the ones of no scenario."""
    found = [p for p, text in files.items() if not p.exists() or p.read_text() != text]
    extra = [p for p in EXCHANGES.glob("*.json") if p not in files]
    return found + extra


def main() -> None:
    """Write the recordings, or compare them with `--check`."""
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--check", action="store_true", help="compare, do not write")
    args = parser.parse_args()
    files = outputs()
    if args.check:
        differ = stale(files)
        for path in differ:
            print(f"out of date: {path.relative_to(ROOT)}")
        sys.exit(1 if differ else 0)
    EXCHANGES.mkdir(parents=True, exist_ok=True)
    for path in EXCHANGES.glob("*.json"):
        if path not in files:
            path.unlink()
    for path, text in files.items():
        path.write_text(text)
    steps = sum(t.count("\n") - 1 for t in files.values())
    print(f"wrote {len(files)} recordings of {steps} steps")


if __name__ == "__main__":
    main()
