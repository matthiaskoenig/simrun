"""A python task type as a process of the unit ABI, `python -m simrun.unit_serve`."""

import io
import json
import subprocess
import sys
from pathlib import Path

from simrun import unit_serve
from simrun.demo import SQUARES


def _task(tmp_path: Path) -> Path:
    """The directory of a task as the store lays it out, `runs/<id>/tasks/<task>`."""
    task_dir = tmp_path / "store" / "runs" / "r1" / "tasks" / "squares"
    (task_dir / "out").mkdir(parents=True)
    (tmp_path / "scratch").mkdir()
    return task_dir


def test_unit_serve_answers_the_protocol(tmp_path: Path) -> None:
    task_dir = _task(tmp_path)
    paths = {
        "out": str(task_dir / "out"),
        "inputs": {},
        "scratch": str(tmp_path / "scratch"),
        "task": str(task_dir),
    }
    settings = {"n": 3}
    requests = [
        {"op": "describe"},
        {"op": "count_units", "settings": settings},
        {"op": "setup", "settings": settings, "paths": paths},
        *(
            {"op": "unit", "settings": settings, "index": i, "paths": paths}
            for i in range(3)
        ),
        {"op": "merge", "settings": settings, "paths": paths},
        {"op": "run", "settings": settings, "paths": paths},
        {"op": "count_units", "settings": {"n": "x"}},
        {"op": "unit", "settings": {"n": 3, "fail_at": 1}, "index": 1, "paths": paths},
    ]
    stdin = io.StringIO("".join(json.dumps(r) + "\n" for r in requests) + "not json\n")
    stdout = io.StringIO()
    unit_serve.serve(SQUARES, stdin, stdout)
    answers = [json.loads(line) for line in stdout.getvalue().splitlines()]
    assert answers[0] == {
        "ok": {
            "abi": "simrun.unit/1",
            "name": "demo.squares",
            "ops": ["count_units", "setup", "unit", "merge"],
        }
    }
    assert answers[1] == {"ok": 3}
    assert answers[2:7] == [{"ok": None}] * 5
    assert json.loads((task_dir / "out" / "summary.json").read_text()) == {
        "sum": 5,
        "n": 3,
    }
    assert answers[7]["error"]["kind"] == "unsupported"
    assert answers[8]["error"]["kind"] == "settings"
    assert answers[9]["error"] == {
        "kind": "failed",
        "message": "RuntimeError: unit 1 failed on request",
    }
    assert answers[10]["error"]["kind"] == "failed"


def test_the_process_answers_on_its_standard_output(tmp_path: Path) -> None:
    requests = [{"op": "describe"}, {"op": "count_units", "settings": {"n": 4}}]
    done = subprocess.run(
        [sys.executable, "-m", "simrun.unit_serve", "demo.squares"],
        input="".join(json.dumps(r) + "\n" for r in requests),
        capture_output=True,
        text=True,
        check=True,
    )
    answers = [json.loads(line) for line in done.stdout.splitlines()]
    assert answers[0]["ok"]["name"] == "demo.squares"
    assert answers[1] == {"ok": 4}


def test_what_a_plugin_prints_goes_to_the_log() -> None:
    """A print, a write to the descriptor 1 and a child process write to stderr."""
    code = (
        "import os, subprocess\n"
        "from simrun.unit_serve import protocol_stdout\n"
        "protocol = protocol_stdout()\n"
        "print('printed')\n"
        "os.write(1, b'written\\n')\n"
        "subprocess.run(['echo', 'child'], check=True)\n"
        "protocol.write('message\\n')\n"
        "protocol.flush()\n"
    )
    done = subprocess.run(
        [sys.executable, "-c", code], capture_output=True, text=True, check=True
    )
    assert done.stdout == "message\n"
    assert done.stderr.split() == ["printed", "written", "child"]
