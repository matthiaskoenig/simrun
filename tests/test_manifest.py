"""The manifests of the python task types, the bridge to the binaries of simrun.

The binaries find the python plugins through `python -m simrun.manifest`; the
built-in types `command` and `demo.squares` are also embedded in the binaries
(`crates/simrun-core/manifests/`), which must be the manifests this package writes.
"""

import json
import subprocess
import sys
from pathlib import Path

import pytest

import simrun
from simrun.demo import SQUARES
from simrun.manifest import FORMAT, environment, main, manifest_of
from simrun.plugins import TaskType
from simrun.plugins_builtin import COMMAND

ROOT = Path(__file__).resolve().parent.parent
EMBEDDED = ROOT / "crates" / "simrun-core" / "manifests"


def test_the_manifest_of_a_split_type() -> None:
    manifest = manifest_of(SQUARES)
    assert manifest["format"] == FORMAT
    assert manifest["splittable"] is True
    assert manifest["pod"] == "harness"
    assert manifest["settings"]["required"] == ["n"]
    assert manifest["implementations"] == [
        # the same units in Rust first, the harness prefers them
        {
            "kind": "native",
            "entry": "demo.squares",
            "ops": ["count_units", "setup", "unit", "merge"],
        },
        {
            "kind": "python",
            "count_units": {"setting": "n"},
            "setup": "simrun.demo:setup",
            "unit": "simrun.demo:compute_unit",
            "merge": "simrun.demo:merge",
        },
    ]


def test_the_manifest_of_a_command_and_of_a_command_type() -> None:
    assert manifest_of(COMMAND)["pod"] == "settings"
    assert manifest_of(COMMAND)["implementations"] == []
    report = TaskType(
        name="x.report",
        settings=COMMAND.settings,
        command="report {settings} --out {out}",
    )
    assert manifest_of(report)["implementations"] == [
        {"kind": "command", "run": ["report", "{settings}", "--out", "{out}"]}
    ]


@pytest.mark.parametrize("task_type", [COMMAND, SQUARES], ids=lambda t: t.name)
def test_the_binaries_embed_the_manifests_of_the_built_in_types(
    task_type: TaskType,
) -> None:
    embedded = json.loads((EMBEDDED / f"{task_type.name}.json").read_text())
    assert embedded == manifest_of(task_type)


def test_the_command_writes_the_manifests(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    main(["--out", str(tmp_path)])
    names = {p.name for p in tmp_path.iterdir()}
    assert {"command.json", "demo.squares.json"} <= names
    assert json.loads((tmp_path / "command.json").read_text())["name"] == "command"
    capsys.readouterr()
    main([])
    listed = json.loads(capsys.readouterr().out)
    assert "demo.squares" in [m["name"] for m in listed]


def test_the_environment_of_the_plugins() -> None:
    found = environment()
    assert found["python"] == sys.executable
    assert found["version"] == simrun.__version__
    assert len(found["types"]) == 16
    printed = subprocess.run(
        [sys.executable, "-m", "simrun.manifest", "--environment"],
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(printed.stdout) == found
