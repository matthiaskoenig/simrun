"""The goldens of the parity tests of the Rust core are those of this implementation.

`scripts/rust_parity.py` writes what the python implementation answers on the
corpus of the parity tests; `cargo test` compares the Rust implementation with
it. A change of the python implementation which changes an answer fails here
until the goldens are written again, so the two implementations cannot drift
apart unnoticed. The goldens of the task types of sbmlsim are checked when
sbmlsim is installed.
"""

import importlib.util
import json
import sys
from pathlib import Path
from types import ModuleType

from simrun.demo import SQUARES
from simrun.manifest import FORMAT, main, manifest_of
from simrun.plugins import TaskType
from simrun.plugins_builtin import COMMAND

ROOT = Path(__file__).resolve().parent.parent


def _script() -> ModuleType:
    spec = importlib.util.spec_from_file_location(
        "rust_parity", ROOT / "scripts" / "rust_parity.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["rust_parity"] = module
    spec.loader.exec_module(module)
    return module


def test_the_goldens_are_current():
    script = _script()
    files = script.outputs(script._sbmlsim_types())
    stale = [str(p.relative_to(ROOT)) for p in script.stale(files)]
    assert not stale, (
        f"out of date: {stale}; run `uv run python scripts/rust_parity.py`"
    )


def test_the_manifest_of_a_split_type():
    manifest = manifest_of(SQUARES)
    assert manifest["format"] == FORMAT
    assert manifest["splittable"] is True
    assert manifest["pod"] == "harness"
    assert manifest["settings"]["required"] == ["n"]
    assert manifest["implementations"] == [
        # the same units in Rust first, the Rust harness prefers them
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


def test_the_manifest_of_a_command_and_of_a_command_type():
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


def test_the_command_writes_the_manifests(tmp_path, capsys):
    main(["--out", str(tmp_path)])
    names = {p.name for p in tmp_path.iterdir()}
    assert {"command.json", "demo.squares.json"} <= names
    assert json.loads((tmp_path / "command.json").read_text())["name"] == "command"
    capsys.readouterr()
    main([])
    listed = json.loads(capsys.readouterr().out)
    assert "demo.squares" in [m["name"] for m in listed]
