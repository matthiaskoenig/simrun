"""The parity of the Rust harness (`crates/simrun-exec`) with the python one.

The same split task runs with both harnesses, and both share one ledger; the
ledgers, the outputs, the reports and the progress lines are compared. The tests
need the binaries of the Rust harness, `SIMRUN_HARNESS_BIN` (e.g. `target/debug`
after `cargo build -p simrun-bin`) or the installed wheel simrun-bin; without them
they are skipped, the job `rust harness` of the continuous integration runs them. The hand over to the Rust harness and
the python process of the unit ABI (`simrun.unit_serve`) are tested always.
"""

import io
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from simrun import unit_serve, worker
from simrun.demo import SQUARES

BIN = worker.harness_bin()
needs_rust = pytest.mark.skipif(
    BIN is None or not (BIN / "simrun-worker").exists(),
    reason="the Rust harness is not built: SIMRUN_HARNESS_BIN",
)

WORKER = [sys.executable, "-c", "from simrun.worker import main; main()"]
MERGE = [sys.executable, "-c", "from simrun.worker import merge_main; merge_main()"]
EXEC = [sys.executable, "-c", "from simrun.worker import exec_main; exec_main()"]
REPORT_FIELDS = [
    "worker",
    "node",
    "processes",
    "units_done",
    "seconds",
    "peak_memory_bytes",
    "memory_limit_bytes",
    "per_worker_gb",
    "oom_kills",
    "unit_seconds",
    "failed",
    "started",
    "prepare_seconds",
    "cpu_seconds",
    "throttled_seconds",
]
TIME = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d{6})?\+00:00$")


def task(tmp_path: Path, settings: dict[str, Any], name: str = "squares") -> Path:
    task_dir = tmp_path / "store" / "runs" / "r1" / "tasks" / name
    task_dir.mkdir(parents=True)
    (task_dir / "settings.json").write_text(json.dumps(settings))
    return task_dir


def environment(task_dir: Path, harness: str, **extra: str) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIMRUN_")}
    env |= {
        "SIMRUN_TASK_DIR": str(task_dir),
        "SIMRUN_TASK_TYPE": "demo.squares",
        "SIMRUN_SCRATCH": str(task_dir.parent.parent / "scratch"),
        "SIMRUN_MEMORY_SOURCE": "process",
        "SIMRUN_CORES": "2",
        "SIMRUN_NODE": "test-node",
        "SIMRUN_PYTHON": sys.executable,
        worker.HARNESS_ENV: harness,
    }
    if harness == "rust":
        assert BIN is not None
        env[worker.HARNESS_BIN_ENV] = str(BIN.resolve())
    return env | extra


def start(
    task_dir: Path, harness: str, worker_id: str, **extra: str
) -> subprocess.Popen[bytes]:
    return subprocess.Popen(
        WORKER, env=environment(task_dir, harness, SIMRUN_WORKER=worker_id, **extra)
    )


def split_task(task_dir: Path, base: str, extra: str) -> None:
    """A coordinator which merges and an extra worker, each of a harness."""
    other = start(task_dir, extra, "squares-extra")
    coordinator = start(
        task_dir, base, "squares-w0", SIMRUN_ROLE="base", SIMRUN_MERGE="1"
    )
    assert coordinator.wait(timeout=120) == 0
    assert other.wait(timeout=120) == 0


def tree(directory: Path) -> dict[str, bytes]:
    return {
        str(p.relative_to(directory)): p.read_bytes()
        for p in sorted(directory.rglob("*"))
        if p.is_file() and not any(part.endswith(".tmp") for part in p.parts)
    }


def names(task_dir: Path, state: str) -> list[str]:
    return sorted(os.listdir(task_dir / "units" / state))


def reports(task_dir: Path) -> dict[str, dict[str, Any]]:
    return {p.name: json.loads(p.read_text()) for p in (task_dir / "workers").iterdir()}


def progress(task_dir: Path) -> list[dict[str, Any]]:
    return [
        json.loads(line)
        for line in (task_dir / "progress.jsonl").read_text().splitlines()
    ]


def kind(value: Any) -> str:
    return (
        "number"
        if isinstance(value, int | float) and not isinstance(value, bool)
        else type(value).__name__
    )


@needs_rust
@pytest.mark.parametrize("n", [1, 24])
def test_the_same_split_task_with_both_harnesses(tmp_path: Path, n: int) -> None:
    settings = {"n": n, "sleep_s": 0.02}
    python = task(tmp_path / "python", settings)
    rust = task(tmp_path / "rust", settings)
    split_task(python, "python", "python")
    split_task(rust, "rust", "rust")
    # the ledger
    for task_dir in (python, rust):
        assert names(task_dir, "done") == sorted(str(i) for i in range(n))
        assert names(task_dir, "pending") == names(task_dir, "claimed") == []
    assert (python / "units" / "size").read_bytes() == (
        rust / "units" / "size"
    ).read_bytes()
    assert sorted(os.listdir(python / "units")) == sorted(os.listdir(rust / "units"))
    # the outputs, byte for byte
    assert tree(python / "out") == tree(rust / "out")
    assert (rust / "out" / ".simrun-merged").exists()
    # the reports: the same fields in the same order, of the same types
    python_reports, rust_reports = reports(python), reports(rust)
    assert sorted(python_reports) == sorted(rust_reports)
    for name, report in rust_reports.items():
        expected = python_reports[name]
        assert list(report) == list(expected) == REPORT_FIELDS
        for field in REPORT_FIELDS:
            if expected[field] is not None and report[field] is not None:
                assert kind(report[field]) == kind(expected[field]), field
        for field in (
            "worker",
            "node",
            "processes",
            "per_worker_gb",
            "failed",
            "memory_limit_bytes",
        ):
            assert report[field] == expected[field], field
        assert (report["throttled_seconds"] is None) == (
            expected["throttled_seconds"] is None
        )
        assert report["peak_memory_bytes"] > 0
    for reps in (python_reports, rust_reports):
        units = sorted(u for r in reps.values() for u in r["units_done"])
        assert units == list(range(n))
    # the progress lines: the same fields, events and units
    for lines in (progress(python), progress(rust)):
        assert all(list(line) == ["time", "worker", "event", "unit"] for line in lines)
        assert all(TIME.match(line["time"]) for line in lines)
        assert sorted(line["unit"] for line in lines) == list(range(n))
        assert {line["event"] for line in lines} == {"unit_done"}
    raw = (rust / "progress.jsonl").read_text().splitlines()[0]
    assert re.fullmatch(
        r'\{"time": "[^"]+", "worker": "squares-(w0|extra)", "event": "unit_done", "unit": \d+\}',
        raw,
    )


@needs_rust
@pytest.mark.parametrize(("base", "extra"), [("rust", "python"), ("python", "rust")])
def test_both_harnesses_share_one_ledger(tmp_path: Path, base: str, extra: str) -> None:
    reference = task(tmp_path / "reference", {"n": 30, "sleep_s": 0.02})
    split_task(reference, "python", "python")
    shared = task(tmp_path / "shared", {"n": 30, "sleep_s": 0.02})
    split_task(shared, base, extra)
    assert names(shared, "done") == sorted(str(i) for i in range(30))
    assert tree(shared / "out") == tree(reference / "out")
    units = sorted(u for r in reports(shared).values() for u in r["units_done"])
    assert units == list(range(30))


@needs_rust
def test_the_python_bridge(tmp_path: Path) -> None:
    """A python implementation runs in the python harness of the Rust one."""
    reference = task(tmp_path / "reference", {"n": 5})
    split_task(reference, "python", "python")
    bridged = task(tmp_path / "bridged", {"n": 5})
    process = start(
        bridged,
        "rust",
        "squares-w0",
        SIMRUN_ROLE="base",
        SIMRUN_MERGE="1",
        SIMRUN_IMPLEMENTATION="python",
    )
    assert process.wait(timeout=120) == 0
    assert tree(bridged / "out") == tree(reference / "out")
    merged = task(tmp_path / "merged", {"n": 5})
    assert (
        start(merged, "rust", "w0", SIMRUN_IMPLEMENTATION="python").wait(timeout=120)
        == 0
    )
    env = environment(merged, "rust", SIMRUN_IMPLEMENTATION="python")
    assert subprocess.run(MERGE, env=env, check=False).returncode == 0
    assert tree(merged / "out") == tree(reference / "out")


@needs_rust
def test_the_serve_carrier_runs_a_python_type(tmp_path: Path) -> None:
    from simrun.manifest import manifest_of

    manifest = manifest_of(SQUARES) | {"name": "test.squares"}
    manifest["implementations"] = [
        {
            "kind": "serve",
            "argv": [sys.executable, "-m", "simrun.unit_serve", "demo.squares"],
            "ops": ["count_units", "setup", "unit", "merge"],
        }
    ]
    types = tmp_path / "types"
    types.mkdir()
    (types / "test.squares.json").write_text(json.dumps(manifest))
    reference = task(tmp_path / "reference", {"n": 6})
    split_task(reference, "python", "python")
    served = task(tmp_path / "served", {"n": 6})
    process = start(
        served,
        "rust",
        "w0",
        SIMRUN_ROLE="base",
        SIMRUN_MERGE="1",
        SIMRUN_TASK_TYPE="test.squares",
        SIMRUN_TASK_TYPES=str(types),
    )
    assert process.wait(timeout=120) == 0
    assert tree(served / "out") == tree(reference / "out")


@needs_rust
@pytest.mark.parametrize(
    ("settings", "env", "code"),
    [
        ({"n": 4, "fail_at": 1}, {}, worker.EXIT_ANALYSIS),
        ({"n": 4}, {"SIMRUN_ROLE": "boss"}, worker.EXIT_CONFIGURATION),
        ({"n": "four"}, {}, worker.EXIT_CONFIGURATION),
        ({"n": 2}, {"SIMRUN_CORES": "-1"}, worker.EXIT_CONFIGURATION),
    ],
)
def test_the_exit_codes_agree(
    tmp_path: Path, settings: dict[str, Any], env: dict[str, str], code: int
) -> None:
    for harness in ("python", "rust"):
        task_dir = task(tmp_path / harness, settings)
        process = start(task_dir, harness, "w0", **env)
        assert process.wait(timeout=60) == code, harness
    if code == worker.EXIT_ANALYSIS:
        for harness in ("python", "rust"):
            task_dir = (
                tmp_path / harness / "store" / "runs" / "r1" / "tasks" / "squares"
            )
            assert "1" in names(task_dir, "pending")
            assert reports(task_dir)["w0-0.json"]["failed"] is True


@needs_rust
@pytest.mark.parametrize(
    ("code", "exit_code", "failed"),
    [
        ("pass", worker.EXIT_DONE, False),
        ("raise SystemExit(2)", worker.EXIT_ANALYSIS, True),
        (
            "import os, signal; os.kill(os.getpid(), signal.SIGKILL)",
            worker.EXIT_POOL_BROKEN,
            False,
        ),
    ],
)
def test_exec_with_both_harnesses(
    tmp_path: Path, code: str, exit_code: int, failed: bool
) -> None:
    for harness in ("python", "rust"):
        task_dir = task(tmp_path / harness, {}, name="report")
        env = environment(
            task_dir, harness, SIMRUN_ATTEMPT="1", SIMRUN_MEMORY_PER_WORKER_GB="1.5"
        )
        result = subprocess.run(
            [*EXEC, sys.executable, "-c", code], env=env, check=False
        )
        assert result.returncode == exit_code, harness
        report = json.loads((task_dir / "workers" / "report-1.json").read_text())
        assert list(report) == REPORT_FIELDS
        assert report["failed"] is failed
        assert report["per_worker_gb"] == 1.5
        assert report["units_done"] == []


def test_the_rust_harness_needs_its_binaries(tmp_path: Path) -> None:
    task_dir = task(tmp_path, {"n": 1})
    env = environment(task_dir, "python", SIMRUN_WORKER="w0")
    env |= {
        worker.HARNESS_ENV: "rust",
        worker.HARNESS_BIN_ENV: str(tmp_path / "nowhere"),
    }
    result = subprocess.run(
        WORKER, env=env, capture_output=True, text=True, check=False
    )
    assert result.returncode == worker.EXIT_CONFIGURATION
    assert "has no simrun-worker" in result.stderr
    env[worker.HARNESS_ENV] = "go"
    result = subprocess.run(
        WORKER, env=env, capture_output=True, text=True, check=False
    )
    assert result.returncode == worker.EXIT_CONFIGURATION


@needs_rust
def test_the_rust_binaries_hand_a_task_to_the_python_harness_on_request(
    tmp_path: Path,
) -> None:
    """`SIMRUN_HARNESS=python` given to a Rust binary, as a pod of the cluster gets
    it: the python harness runs the task, with the same outputs."""
    assert BIN is not None
    settings = {"n": 6}
    expected = task(tmp_path / "expected", settings)
    split_task(expected, "python", "python")
    task_dir = task(tmp_path / "bridged", settings)
    env = environment(
        task_dir, "python", SIMRUN_WORKER="squares-w0", SIMRUN_ROLE="base"
    ) | {"SIMRUN_MERGE": "1"}
    result = subprocess.run(
        [BIN / "simrun-worker"], env=env, capture_output=True, text=True, check=False
    )
    assert result.returncode == 0, result.stderr
    assert "the python harness" in result.stderr
    assert tree(task_dir / "out") == tree(expected / "out")
    env[worker.HARNESS_ENV] = "go"
    result = subprocess.run(
        [BIN / "simrun-worker"], env=env, capture_output=True, text=True, check=False
    )
    assert result.returncode == worker.EXIT_CONFIGURATION
    assert "neither rust nor python" in result.stderr


def _binaries(directory: Path, *names: str) -> Path:
    directory.mkdir()
    for name in names:
        binary = directory / name
        binary.write_text("#!/bin/sh\n")
        binary.chmod(0o755)
    return directory


def test_the_harness_is_the_rust_one_when_its_binaries_are_installed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    installed = _binaries(tmp_path / "bin", "simrun-worker")
    monkeypatch.delenv(worker.HARNESS_ENV, raising=False)
    monkeypatch.delenv(worker.HARNESS_BIN_ENV, raising=False)
    monkeypatch.setattr(worker, "installed_bin", lambda: installed)
    calls: list[tuple[Path, list[str]]] = []
    monkeypatch.setattr(os, "execv", lambda path, argv: calls.append((path, argv)))
    worker.hand_over("simrun-worker")
    binary = installed / "simrun-worker"
    assert calls == [(binary, [str(binary), *sys.argv[1:]])]
    # the fallback
    calls.clear()
    monkeypatch.setenv(worker.HARNESS_ENV, "python")
    worker.hand_over("simrun-worker")
    assert calls == []


def test_the_harness_is_the_python_one_without_the_binaries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv(worker.HARNESS_ENV, raising=False)
    monkeypatch.delenv(worker.HARNESS_BIN_ENV, raising=False)
    monkeypatch.setattr(worker, "installed_bin", lambda: None)
    calls: list[tuple[Path, list[str]]] = []
    monkeypatch.setattr(os, "execv", lambda path, argv: calls.append((path, argv)))
    worker.hand_over("simrun-worker")
    assert calls == []
    # asked for, the Rust harness without its binaries is a configuration error
    for name, value in [
        (worker.HARNESS_ENV, "rust"),
        (worker.HARNESS_BIN_ENV, str(tmp_path / "nowhere")),
    ]:
        with monkeypatch.context() as m:
            m.setenv(name, value)
            with pytest.raises(SystemExit) as raised:
                worker.hand_over("simrun-worker")
        assert raised.value.code == worker.EXIT_CONFIGURATION
    assert calls == []


@pytest.mark.skipif(
    worker.installed_bin() is None, reason="the wheel simrun-bin is not installed"
)
def test_the_wheel_simrun_bin_has_every_binary() -> None:
    installed = worker.installed_bin()
    assert installed is not None
    for name in (
        "simrun-worker",
        "simrun-merge",
        "simrun-exec",
        "simrun-local",
        "simrun-cli",
        "simrun-mcp-server",
        "simrun-abi",
    ):
        assert os.access(installed / name, os.X_OK), name
    result = subprocess.run(
        [installed / "simrun-abi", "--help"], capture_output=True, text=True, check=True
    )
    assert "simrun.unit/1" in result.stdout or "check" in result.stdout


def test_unit_serve_answers_the_protocol(tmp_path: Path) -> None:
    task_dir = task(tmp_path, {"n": 3})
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
