"""`simrun edit` end to end, the python and the Rust command line as a process.

The command serves an edit session of a served service; the tests are the browser:
they save and run the workflow through the routes of the session and watch the
session follow the file on disk, then stop the command with Ctrl-C.
"""

import hashlib
import os
import signal
import subprocess
import sys
import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
import yaml

from simrun import worker
from simrun.workflow import load_workflow, workflow_yaml

SQUARES = {"id": "squares", "type": "demo.squares", "settings": {"n": 4}}


@pytest.fixture(params=["python", "rust"])
def command(request: pytest.FixtureRequest) -> list[str]:
    """The command line of the implementation."""
    if request.param == "python":
        return [sys.executable, "-m", "simrun"]
    bin_dir = worker.harness_bin()
    binary = None if bin_dir is None else bin_dir / "simrun-cli"
    if binary is None or not binary.is_file():
        pytest.skip("the Rust command line is not built: SIMRUN_HARNESS_BIN")
    return [str(binary)]


class Editing:
    """A running `simrun edit` and its session."""

    def __init__(self, process: subprocess.Popen[str], session: str, service: Any):
        self.process = process
        self.session = session
        self.service = service

    def get(self) -> dict[str, Any]:
        return self.service.get(f"/edits/{self.session}").json()

    def post(self, route: str, body: dict[str, Any]) -> Any:
        return self.service.client.post(
            f"/edits/{self.session}/{route}",
            json=body,
            headers=self.service.auth(),
            timeout=60,
        )

    def until(self, check, timeout: float = 20) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        while True:
            session = self.get()
            if check(session):
                return session
            assert time.monotonic() < deadline, session
            time.sleep(0.1)


@pytest.fixture
def editing(command, service_factory, repo: Path, tmp_path: Path) -> Iterator[Any]:
    def start(path: Path) -> Editing:
        env = {
            **os.environ,
            "SIMRUN_URL": service.base,
            "SIMRUN_TOKEN": "t-mk",
            "SIMRUN_STORE": str(service.settings.store),
            "SIMRUN_PYTHON": sys.executable,
        }
        argv = [*command, "edit", str(path), "--source", f"model={repo}"]
        process = subprocess.Popen(
            argv,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        assert process.stdout is not None
        editing_line = process.stdout.readline()
        assert editing_line.startswith(f"Editing {path} on "), editing_line
        link = process.stdout.readline()
        prefix = f"Open {service.base}/ui/#/edit/"
        assert link.startswith(prefix), link
        started.append(process)
        return Editing(process, link.removeprefix(prefix).strip(), service)

    started: list[subprocess.Popen[str]] = []
    with service_factory(served=True) as service:
        yield start
        for process in started:
            if process.poll() is None:
                process.kill()
                process.wait(10)


def test_edit_saves_runs_watches_and_closes(editing, tmp_path: Path) -> None:
    path = tmp_path / "wf.yaml"
    edit = editing(path)
    session = edit.get()
    # a missing file is a new workflow named by the stem
    assert session["workflow"] == {
        "name": "wf",
        "tasks": [],
        "split": "fastest",
        "reserve": None,
    }
    assert session["sources"][0]["name"] == "model"
    workflow = {"name": "wf", "tasks": [SQUARES]}
    saved = edit.post("save", {"workflow": workflow, "base": ""})
    assert saved.status_code == 200, saved.text
    assert path.read_text() == workflow_yaml(load_workflow(path))
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    assert saved.json()["file_sha256"] == digest
    # a save of a file which changed on disk since the draft read it is a conflict
    path.write_text(yaml.safe_dump({"name": "other", "tasks": [SQUARES]}))
    conflict = edit.post("save", {"workflow": workflow, "base": digest})
    assert conflict.status_code == 409, conflict.text
    assert "the file changed on disk" in conflict.text
    # the command sends the file when it changed
    edit.until(lambda s: s["workflow"]["name"] == "other")
    # a run submits the draft with fresh snapshots of the trees
    run = edit.post("run", {"workflow": workflow, "group": "g"})
    assert run.status_code == 200, run.text
    record = edit.service.get(f"/runs/{run.json()['id']}").json()
    assert record["group"] == "g"
    assert record["sources"][0]["snapshot"].startswith("snapshots/model/")
    edit.until(
        lambda s: s["sources"][0]["snapshot"] == record["sources"][0]["snapshot"]
    )
    # Ctrl-C closes the session and ends the command
    edit.process.send_signal(signal.SIGINT)
    assert edit.process.wait(30) == 0
    assert edit.get()["closed"] is not None
