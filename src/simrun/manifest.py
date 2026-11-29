"""The manifests of the task types: a task type as data, `simrun.task-type/1`.

A manifest declares what a `TaskType` declares, as JSON: the JSON Schema of its
settings, its ports, its resource hint, its flags and its implementations. The
Rust implementation of simrun (`crates/simrun-core`) reads task types as
manifests; this module writes the manifest of a python task type, so that the
task types of the python plugins are manifests as well (`python -m
simrun.manifest`), and answers the environment of the plugins (`python -m
simrun.manifest --environment`), which a local service records. A python task type has the implementation
`python`, its functions as `module:function` references (the count of its units
by a setting `{"setting": <name>}` for a type with `units_setting`), a type with a
`command` the implementation `command` with that argv as its `run`, and a type
with a `native` entry the implementation `native` of the Rust harness first.

See `docs/superpowers/specs/2026-11-29-rust-wasm-design.md` for the format.
"""

import argparse
import dataclasses
import hashlib
import json
import shlex
import sys
from importlib.metadata import entry_points
from pathlib import Path
from typing import Any

import simrun
from simrun.plugins import ENTRY_POINT_GROUP, TaskType, load_task_types
from simrun.plugins_builtin import COMMAND

FORMAT = "simrun.task-type/1"


def manifest_of(task_type: TaskType) -> dict[str, Any]:
    """The manifest of a task type.

    Args:
        task_type: The task type.

    Returns:
        The manifest as JSON data.
    """
    implementations: list[dict[str, Any]] = []
    count_units: str | dict[str, str] | None = task_type.count_units
    if task_type.units_setting is not None:
        count_units = {"setting": task_type.units_setting}
    refs = {
        "plan": task_type.plan,
        "count_units": count_units,
        "setup": task_type.setup,
        "unit": task_type.compute_unit,
        "merge": task_type.merge,
    }
    if task_type.native is not None:
        # the Rust implementation of the units; the plan of a python type stays its
        # python function, which the client runs
        implementations.append(
            {
                "kind": "native",
                "entry": task_type.native,
                "ops": [
                    op for op, ref in refs.items() if ref is not None and op != "plan"
                ],
            }
        )
    if task_type.command is not None:
        implementations.append(
            {"kind": "command", "run": shlex.split(task_type.command)}
        )
    if any(refs.values()):
        implementations.append(
            {"kind": "python"}
            | {op: ref for op, ref in refs.items() if ref is not None}
        )
    return {
        "format": FORMAT,
        "name": task_type.name,
        "description": task_type.description,
        "settings": task_type.settings.model_json_schema(),
        "inputs": list(task_type.inputs),
        "outputs": list(task_type.outputs),
        "hint": {
            key: float(value) if key != "gpus" else int(value)
            for key, value in dataclasses.asdict(task_type.hint).items()
        },
        "checkpoints": task_type.checkpoints,
        "uses_cores": task_type.uses_cores,
        "cost_setting": task_type.cost_setting,
        "image": task_type.image,
        # the type `command` names its image, its argv and its resources in its
        # settings and runs without the harness
        "pod": "settings" if task_type.name == COMMAND.name else "harness",
        "splittable": task_type.splittable,
        "implementations": implementations,
    }


def environment() -> dict[str, str]:
    """The environment of the python plugins, as a local service records it.

    Returns:
        `python` (the interpreter), `version` (of simrun) and `types`, a hash of the
        entry points of the task types with the names and versions of their
        distributions, so a new, removed or upgraded plugin changes it. The plugins
        are not imported.
    """
    found = sorted(
        f"{ep.name}={ep.value} {ep.dist.name if ep.dist else ''} "
        f"{ep.dist.version if ep.dist else ''}"
        for ep in entry_points(group=ENTRY_POINT_GROUP)
    )
    digest = hashlib.sha256("\n".join(found).encode()).hexdigest()[:16]
    return {"python": sys.executable, "version": simrun.__version__, "types": digest}


def write_manifests(out: Path, types: dict[str, TaskType]) -> list[Path]:
    """Write the manifest of every task type, `<out>/<name>.json`.

    Args:
        out: The directory.
        types: The task types by name.

    Returns:
        The files written.
    """
    out.mkdir(parents=True, exist_ok=True)
    files = []
    for name in sorted(types):
        path = out / f"{name}.json"
        path.write_text(json.dumps(manifest_of(types[name]), indent=2) + "\n")
        files.append(path)
    return files


def main(argv: list[str] | None = None) -> None:
    """Write the manifests of the installed task types, or print them as JSON.

    With `--environment` it prints `environment()` instead.

    Args:
        argv: The arguments, those of the command line without.
    """
    parser = argparse.ArgumentParser(
        prog="python -m simrun.manifest",
        description="The manifests of the installed task types (simrun.task-type/1)",
    )
    parser.add_argument(
        "--out", type=Path, help="write <name>.json into this directory"
    )
    parser.add_argument(
        "--environment",
        action="store_true",
        help="print the environment of the plugins (python, simrun, types) as JSON",
    )
    args = parser.parse_args(argv)
    if args.environment:
        sys.stdout.write(json.dumps(environment()) + "\n")
        return
    types = load_task_types()
    if args.out is None:
        manifests = [manifest_of(types[name]) for name in sorted(types)]
        sys.stdout.write(json.dumps(manifests, indent=2) + "\n")
    else:
        for path in write_manifests(args.out, types):
            sys.stdout.write(f"{path}\n")


if __name__ == "__main__":
    main()
