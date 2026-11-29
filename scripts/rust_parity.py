"""Write the goldens of the parity tests of the Rust implementation.

The Rust core (`crates/simrun-core`) behaves as the python implementation: the
same refusals with the same messages and the same plans. This script runs the
python implementation on the corpus of the parity tests and writes what it
answers into `crates/simrun-core/tests/data/`, which `cargo test` reads and
compares with the answers of the Rust implementation (`tests/parity.rs`), and
the files the Rust core embeds: the JSON Schema of a workflow and the manifests
of the built-in task types. `tests/test_rust_parity.py` fails when a file is out
of date.

The corpus is the YAML of the examples, of the smoke workflows and of the
documentation, the cases of `tests/test_workflow.py` and `tests/test_planner.py`,
mutations of them (every field with a palette of values) and a seeded sweep of
random plans, a seeded sequence of the transitions of a ledger, records
of runs over many field values and the scenarios of the tests of the service,
and the Argo workflows, statuses, nodes, pods, reservations and builds of the
Argo backend (`crates/simrun-backend-argo/tests/data/`) and the CWL documents of the
same runs. The goldens
of the task types of sbmlsim, and their manifests,
need sbmlsim installed; without it they are left as they are:

```bash
uv run python scripts/rust_parity.py                  # write
uv run python scripts/rust_parity.py --check          # compare, exit 1 on a difference
PYTHONPATH=src ../sbmlsim/.venv/bin/python scripts/rust_parity.py   # with sbmlsim
```
"""

import argparse
import dataclasses
import datetime
import io
import json
import logging
import os
import random
import re
import sys
import tempfile
import time
import unittest.mock
import uuid
from collections.abc import Callable, Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pydantic_core
import yaml
from kubernetes import client
from pydantic import BaseModel, ValidationError

from simrun import argo, podspec
from simrun.admission import Candidate, admit
from simrun.config import ClusterConfig
from simrun.cwl import DEFAULT_SCRATCH, to_cwl
from simrun.demo import SQUARES
from simrun.environment import (
    BUILD_CONSTRAINTS,
    Environment,
    dockerfile,
    image_ref,
    load_constraints,
    normalise,
)
from simrun.ledger import Ledger
from simrun.manifest import manifest_of
from simrun.planner import (
    PRIORITY_VALUES,
    Node,
    PlanError,
    PodShape,
    TaskPlan,
    plan_task,
)
from simrun.plugins import ResourceHint, TaskType, load_task_types
from simrun.plugins_builtin import COMMAND
from simrun.resources import (
    Observation,
    ResolvedResources,
    ResourceStore,
    resolve_observations,
    resource_key,
)
from simrun.service import argo_backend
from simrun.service.app import TaskTypeView, _errors, validate_workflow
from simrun.service.argo_backend import ArgoBackend
from simrun.service.index import TERMINAL, _row
from simrun.service.local_backend import LocalBackend
from simrun.snapshot import SourceProvenance
from simrun.store import RunRecord, RunState, RunSummary, TaskState
from simrun.worker import WorkerReport
from simrun.workflow import (
    Priority,
    ResourceOverride,
    SplitMode,
    TaskSpec,
    Workflow,
    WorkflowError,
    workflow_yaml,
)

ROOT = Path(__file__).resolve().parent.parent
CORE = ROOT / "crates" / "simrun-core"
SERVICE = ROOT / "crates" / "simrun-service"
DATA = CORE / "tests" / "data"
PARITY = DATA / "parity"
SBMLSIM_MANIFESTS = DATA / "manifests" / "sbmlsim"

BUILTIN = {COMMAND.name: COMMAND, SQUARES.name: SQUARES}

# the values every field is tried with
PALETTE: list[Any] = [
    None,
    True,
    False,
    0,
    1,
    -1,
    2.0,
    2.5,
    1e20,
    "x",
    "3",
    " 3 ",
    "3.0",
    "2.5",
    "1_000",
    "true",
    "yes",
    "",
    [],
    [1],
    ["a"],
    [1.5, 2.5],
    [1, 2, 3],
    {},
    {"a": 1},
]


def typed(value: Any) -> Any:
    """A python value in the typed encoding of the parity tests.

    Integers, floats, timestamps and mappings are tagged, so that what JSON
    loses (an integer against a float, a key which is no string) is compared.
    """
    if value is None or isinstance(value, bool | str):
        return value
    if isinstance(value, int):
        return {"int": str(value)}
    if isinstance(value, float):
        return {"float": repr(value)}
    if isinstance(value, datetime.date):
        return {"timestamp": None}
    if isinstance(value, list):
        return [typed(item) for item in value]
    if isinstance(value, dict):
        return {"map": [[typed(k), typed(v)] for k, v in value.items()]}
    raise TypeError(f"no typed encoding of {type(value).__name__}")


def _sbmlsim_types() -> dict[str, TaskType] | None:
    """The task types of sbmlsim, None when sbmlsim is not installed."""
    try:
        types = load_task_types()
    except ImportError:
        return None
    found = {n: t for n, t in types.items() if n.startswith("sbmlsim.")}
    return found or None


def sbmlsim_manifest(task_type: TaskType) -> dict[str, Any]:
    """The manifest of a task type of sbmlsim as sbmlsim will ship it.

    The manifest of the python type with the implementation `command` of the
    command line of sbmlsim (`python -m sbmlsim.run plan|unit|merge`), whose
    plan sets the units of a splittable kind (`units`).
    """
    manifest = manifest_of(task_type)
    kind = task_type.name.removeprefix("sbmlsim.")
    run = ["python", "-m", "sbmlsim.run"]
    plan = [*run, "plan", kind, "{settings}"]
    inputs = "--input={input}"
    if task_type.splittable:
        command = {
            "kind": "command",
            "plan": plan,
            "count_units": {"setting": "units"},
            "unit": [
                *run,
                "unit",
                kind,
                "{settings}",
                "{index}",
                "--out",
                "{out}/out",
                inputs,
            ],
            "merge": [
                *run,
                "merge",
                kind,
                "{settings}",
                "--out",
                "{out}/out",
                "--summary",
                "{out}/summary.json",
                inputs,
            ],
        }
        manifest["implementations"].insert(0, command)
    else:
        command = manifest["implementations"][0]
        manifest["implementations"][0] = {"kind": "command", "plan": plan} | {
            k: v for k, v in command.items() if k != "kind"
        }
    return manifest


# YAML


YAML_SNIPPETS = [
    *(
        f"a: {scalar}"
        for scalar in (
            "1",
            "-1",
            "+1",
            "0",
            "00",
            "017",
            "09",
            "0o17",
            "0x_1F",
            "0b101",
            "1_000",
            "1:30",
            "-1:30",
            "1.5",
            "1.",
            ".5",
            "+.5",
            "1e3",
            "1.0e+3",
            "1.0e3",
            "1_0.5",
            "._5",
            "1:30.5",
            ".inf",
            "-.Inf",
            ".NaN",
            "yes",
            "No",
            "ON",
            "off",
            "y",
            "n",
            "true",
            "False",
            "~",
            "null",
            "Null",
            "",
            "2026-01-02",
            "2026-1-2 10:20:30",
            "2026-01-02T10:20:30.5Z",
            "'5'",
            '"5"',
            "!!str 5",
            "!!int '5'",
            "!!float '5'",
            "! 5",
            "x y z",
            "'it''s'",
            '"a\\tb\\n"',
            "|\n  line\n  two\n",
            ">\n  folded\n  text\n",
            "|-\n  keep\n",
            "[1, 'a', {b: c}]",
            "{x: 1, y: [2, 3]}",
            "é",
            "<<",
            "=",
            "!foo x",
        )
    ),
    "a: 1\na: 2\n",
    "1: a\n1.0: b\ntrue: c\n",
    "? [1]\n: x\n",
    "base: &b {x: 1, y: 2}\nc:\n  y: 3\n  <<: *b\n",
    "a: &a {x: 1}\nb: &b {x: 2, z: 3}\nc:\n  <<: [*a, *b]\n  w: 4\n",
    "a: &x [1, 2]\nb: *x\n",
    "- a\n- b\n",
    "",
    "# only a comment\n",
    "a: 1\n---\nb: 2\n",
    "a: [1\n",
    "a:\n\tb: 1\n",
    "a: b: c\n",
    "name: w\ntasks:\n- id: a\n  type: demo.squares\n  settings: {n: 3}\n",
]


def _yaml_blocks() -> Iterator[tuple[str, str]]:
    """The YAML of the examples, of the smoke workflows and of the documentation."""
    for path in sorted(
        [*ROOT.glob("examples/*.yaml"), *ROOT.glob("tests/smoke/*.yaml")]
    ):
        yield str(path.relative_to(ROOT)), path.read_text()
    for path in sorted((ROOT / "docs").glob("*.md")):
        blocks = re.findall(r"```ya?ml\n(.*?)```", path.read_text(), flags=re.S)
        for i, block in enumerate(blocks):
            yield f"{path.relative_to(ROOT)}#{i}", block


def yaml_cases() -> list[dict[str, Any]]:
    """Texts and what `yaml.safe_load` reads of them."""
    sources = [
        *_yaml_blocks(),
        *((f"snippet {i}", s) for i, s in enumerate(YAML_SNIPPETS)),
    ]
    cases = []
    for name, text in sources:
        try:
            data = yaml.safe_load(text)
        except yaml.YAMLError:
            cases.append({"name": name, "text": text, "error": True})
            continue
        try:
            cases.append(
                {"name": name, "text": text, "error": False, "data": typed(data)}
            )
        except TypeError:
            continue
    return cases


# workflows


def _validate(data: Any, types: dict[str, TaskType]) -> dict[str, Any]:
    """The answer of `/validate` of the service to a body."""
    try:
        workflow = Workflow.model_validate(data)
    except ValidationError as error:
        return {"ok": False, "errors": _errors(error)}
    except TypeError:
        # a key which is no string, which a JSON body cannot have
        return {"crash": True}
    errors = validate_workflow(workflow, types)
    return {"ok": not errors, "errors": errors}


def _load(data: Any) -> dict[str, Any]:
    """What `load_workflow` makes of a document: the order of its tasks or its refusal."""
    if not isinstance(data, dict):
        return {"refusal": "not a mapping"}
    try:
        workflow = Workflow(**data)
    except WorkflowError as error:
        return {"refusal": "structure", "message": str(error)}
    except ValidationError as error:
        return {"refusal": "fields", "errors": _errors(error)}
    except TypeError:
        return {"refusal": "keywords"}
    return {"order": [t.id for t in workflow.order()]}


def _workflow_case(
    name: str, data: Any, types: dict[str, TaskType], registry: str
) -> dict[str, Any]:
    return {
        "name": name,
        "types": registry,
        "data": typed(data),
        "validate": _validate(data, types),
        "load": _load(data),
    }


SMALL = {
    "name": "w",
    "split": "single-server",
    "tasks": [
        {
            "id": "squares",
            "type": "demo.squares",
            "settings": {"n": 10, "sleep_s": 0.5},
        },
        {
            "id": "cmd",
            "type": "command",
            "settings": {
                "image": "i",
                "args": ["sum", "{input}"],
                "cores": 2,
                "memory_gb": 4,
            },
            "inputs": {"squares": "squares.squares"},
            "resources": {"memory_per_worker_gb": 1.5},
        },
    ],
}


def _mutations(base: dict[str, Any]) -> Iterator[tuple[str, dict[str, Any]]]:
    """A workflow with one field changed or removed, for every field and value."""

    def changed(path: str, change: Callable[[dict[str, Any]], None]) -> dict[str, Any]:
        data = json.loads(json.dumps(base))
        change(data)
        return data

    for key in ("name", "tasks", "split", "reserve"):
        yield f"del {key}", changed(key, lambda d, k=key: d.pop(k, None))
        for i, value in enumerate([*PALETTE, "fastest", "single-server", "slow"]):
            yield (
                f"{key}={i}",
                changed(key, lambda d, k=key, v=value: d.__setitem__(k, v)),
            )
    yield "extra key", changed("x", lambda d: d.__setitem__("zz", 1))
    task_values: dict[str, list[Any]] = {
        "id": ["Fit", "a b", "fit-1", "-a", "a_b", "a"],
        "type": ["nope"],
        "settings": [{"n": "x"}, {"zz": 1}, {1: 2}],
        "inputs": [
            {"x": "bx"},
            {"x": "squares."},
            {"x": "nope.out"},
            {"x": "squares.out"},
            {"x": "cmd.out"},
            {"x": 1},
        ],
        "split": ["fastest", "single-server", "slow"],
        "resources": [{"gpus": "x"}, {"workers": 1.5}, {"memory_per_worker_gb": "2"}],
        "stage": [["x"], ["squares"], "squares"],
    }
    for t in range(2):
        for key, extra in task_values.items():
            yield (
                f"del tasks.{t}.{key}",
                changed(key, lambda d, t=t, k=key: d["tasks"][t].pop(k, None)),
            )
            for i, value in enumerate([*PALETTE, *extra]):
                yield (
                    f"tasks.{t}.{key}={i}",
                    changed(
                        key,
                        lambda d, t=t, k=key, v=value: d["tasks"][t].__setitem__(k, v),
                    ),
                )
    yield "duplicate", changed("t", lambda d: d["tasks"].append(dict(d["tasks"][0])))
    yield (
        "cycle",
        changed(
            "t",
            lambda d: d["tasks"][0].__setitem__("inputs", {"x": "cmd.out"}),
        ),
    )


TEST_WORKFLOWS: list[Any] = [
    {
        "name": "w",
        "tasks": [
            {"id": "report", "type": "r", "inputs": {"in": "fit.result"}},
            {"id": "fit", "type": "f", "inputs": {"in": "model.package"}},
            {"id": "model", "type": "m"},
        ],
    },
    {
        "name": "w",
        "tasks": [
            {"id": "a", "type": "x", "inputs": {"i": "b.x"}},
            {"id": "b", "type": "x", "inputs": {"i": "a.y"}},
        ],
    },
    {"name": "w", "tasks": [{"id": "a", "type": "x", "inputs": {"i": "missing.out"}}]},
    {
        "name": "w",
        "split": "single-server",
        "reserve": "node1",
        "tasks": [
            {"id": "a", "type": "x", "settings": {"n": 1}, "stage": ["in"]},
            {"id": "b", "type": "y", "inputs": {"i": "a.out"}, "split": "fastest"},
        ],
    },
    {"name": "w", "tasks": [{"id": "Fit", "type": "x"}]},
    {"name": "x", "tasks": []},
    {"tasks": 5},
    {"name": 5, "tasks": [5]},
    [],
    "w",
    None,
    {1: 2, "name": "w", "tasks": []},
]


def workflow_cases(
    builtin: dict[str, TaskType], sbmlsim: dict[str, TaskType] | None
) -> dict[str, list[dict[str, Any]]]:
    """The workflow goldens, by the registry they need."""
    cases: dict[str, list[dict[str, Any]]] = {"builtin": []}
    for i, data in enumerate(TEST_WORKFLOWS):
        cases["builtin"].append(_workflow_case(f"test {i}", data, builtin, "builtin"))
    for name, data in _mutations(SMALL):
        cases["builtin"].append(_workflow_case(name, data, builtin, "builtin"))
    all_types = builtin | (sbmlsim or {})
    documents = [*_yaml_blocks()]
    if sbmlsim is not None:
        cases["sbmlsim"] = []
    for name, text in documents:
        try:
            data = yaml.safe_load(text)
        except yaml.YAMLError:
            continue
        if not isinstance(data, dict) or "tasks" not in data:
            continue
        needs = any(
            isinstance(t, dict) and str(t.get("type", "")).startswith("sbmlsim.")
            for t in data.get("tasks") or []
        )
        if needs and sbmlsim is None:
            continue
        registry = "sbmlsim" if needs else "builtin"
        cases[registry].append(
            _workflow_case(name, data, all_types if needs else builtin, registry)
        )
    return cases


# settings


def _representative(schema: dict[str, Any], defs: dict[str, Any]) -> Any:
    """A valid value of a schema, for a required field."""
    if "$ref" in schema:
        return _representative(defs[schema["$ref"].split("/")[-1]], defs)
    if "enum" in schema:
        return schema["enum"][0]
    if "anyOf" in schema:
        return _representative(schema["anyOf"][0], defs)
    return {
        "string": "m:P",
        "integer": 1,
        "number": 1.5,
        "boolean": True,
        "array": [],
        "object": {},
    }.get(schema.get("type", "string"), "x")


def _has_validators(model: type[BaseModel]) -> bool:
    """Whether a validator of the model or of a nested model checks more than its schema."""
    return (
        re.search(
            r"'function-(before|after|wrap|plain)'",
            repr(model.__pydantic_core_schema__),
        )
        is not None
    )


def settings_cases(task_type: TaskType) -> dict[str, Any]:
    """Settings of a type and the errors `validate_workflow` reports for them.

    A case changes one setting of the minimal valid settings to every value of
    the palette, removes a required one or adds an unknown one, also within a
    nested model. Its `dump` is what the settings model dumps when the settings
    are valid, as the changes to the dump of the minimal settings, unless a
    validator of the model checks more than its schema; an error of such a
    validator (`Value error, ...`) is no error of the schema and is left out.
    """
    schema = task_type.settings.model_json_schema()
    defs = schema.get("$defs", {})
    required = schema.get("required", [])
    base = {
        name: _representative(schema["properties"][name], defs) for name in required
    }
    dumps = not _has_validators(task_type.settings)
    try:
        base_dump = task_type.settings.model_validate(base).model_dump(mode="json")
    except ValidationError:
        # a validator refuses the minimal settings, e.g. the version of a release
        dumps, base_dump = False, {}
    variants: list[tuple[str, dict[str, Any]]] = [("base", base)]
    for name, prop in schema["properties"].items():
        if name in required:
            variants.append(
                (f"del {name}", {k: v for k, v in base.items() if k != name})
            )
        for i, value in enumerate(PALETTE):
            variants.append((f"{name}={i}", base | {name: value}))
        nested = prop.get("$ref") or next(
            (m["$ref"] for m in prop.get("anyOf", []) if "$ref" in m), None
        )
        if nested is not None:
            for sub in defs[nested.split("/")[-1]]["properties"]:
                for i, value in enumerate(PALETTE[:12]):
                    variants.append((f"{name}.{sub}={i}", base | {name: {sub: value}}))
            variants.append((f"{name}.zz", base | {name: {"zz": 1}}))
    variants.append(("zz", base | {"zz": 1}))
    cases = []
    types = {task_type.name: task_type}
    for name, settings in variants:
        workflow = Workflow(
            name="w", tasks=[TaskSpec(id="t", type=task_type.name, settings=settings)]
        )
        errors = validate_workflow(workflow, types)
        custom = [
            e for e in errors if ": Value error, " in e or e.endswith(": Value error")
        ]
        case: dict[str, Any] = {
            "name": name,
            "settings": typed(settings),
            "errors": [e for e in errors if e not in custom],
        }
        if custom:
            case["custom"] = True
        elif dumps and not errors:
            dump = task_type.settings.model_validate(settings).model_dump(mode="json")
            case["changes"] = typed(
                {k: v for k, v in dump.items() if base_dump.get(k) != v}
            )
        cases.append(case)
    return {
        "type": task_type.name,
        "base_dump": typed(base_dump) if dumps else None,
        "cases": cases,
    }


# planner


class _S(BaseModel):
    pass


def _type_of(spec: dict[str, Any]) -> TaskType:
    if spec["name"] == COMMAND.name:
        return COMMAND
    return TaskType(
        name=spec["name"],
        settings=_S,
        command=None if spec["splittable"] else "run {settings}",
        uses_cores=spec["uses_cores"],
        count_units="m:count" if spec["splittable"] else None,
        compute_unit="m:unit" if spec["splittable"] else None,
        merge="m:merge" if spec["splittable"] else None,
    )


def _plan_case(name: str, case: dict[str, Any]) -> dict[str, Any]:
    task = TaskSpec(
        id="t", type=case["type"]["name"], settings=case.get("settings", {})
    )
    resources = ResolvedResources(**case["resources"])
    nodes = [Node(**n) for n in case["nodes"]]
    stream = io.StringIO()
    handler = logging.StreamHandler(stream)
    handler.setFormatter(logging.Formatter("%(message)s"))
    logger = logging.getLogger("simrun.planner")
    logger.addHandler(handler)
    try:
        plan = plan_task(
            task,
            _type_of(case["type"]),
            resources,
            nodes,
            SplitMode(case["mode"]),
            Priority(case["priority"]),
            case["units"],
            case["pod_start_s"],
        )
        result: dict[str, Any] = {"plan": typed(_plan_dict(plan))}
    except PlanError as error:
        result = {"error": str(error)}
    except ZeroDivisionError:
        result = {"crash": True}
    finally:
        logger.removeHandler(handler)
    warnings = [line for line in stream.getvalue().splitlines() if line]
    return {"name": name, **case, "warnings": warnings, **result}


def _plan_dict(plan: Any) -> dict[str, Any]:
    import dataclasses

    return dataclasses.asdict(plan)


def _resources(
    per_worker: float, gpus: int = 0, seconds: float | None = None, base: float = 2.0
) -> dict[str, Any]:
    return {
        "memory_base_gb": base,
        "memory_per_worker_gb": per_worker,
        "scratch_gb": 0.0,
        "gpus": gpus,
        "seconds_per_unit": seconds,
        "samples": 0,
        "source": "default",
    }


def _node(
    name: str, cores: int, memory: float, gpus: int = 0, reserved: str | None = None
) -> dict[str, Any]:
    return {
        "name": name,
        "cores": cores,
        "memory_gb": memory,
        "gpus": gpus,
        "reserved_by": reserved,
    }


NODES = [_node("srv-01", 104, 1000.0)] + [
    _node(f"srv-{i:02d}", 40, 188.0) for i in range(2, 13)
]
SPLIT = {"name": "t", "splittable": True, "uses_cores": False}
SINGLE = {"name": "t", "splittable": False, "uses_cores": False}
CORES = {"name": "t", "splittable": False, "uses_cores": True}
CMD = {"name": "command", "splittable": False, "uses_cores": False}


def _planner_test_cases() -> Iterator[tuple[str, dict[str, Any]]]:
    """The cases of `tests/test_planner.py`, with floats where the service has floats."""

    def case(
        type_: dict[str, Any],
        resources: dict[str, Any],
        nodes: list[dict[str, Any]] = NODES,
        mode: str = "fastest",
        priority: str = "owner",
        units: int | None = 400,
        pod_start_s: float = 10.0,
        settings: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        return {
            "type": type_,
            "settings": settings or {},
            "resources": resources,
            "nodes": nodes,
            "mode": mode,
            "priority": priority,
            "units": units,
            "pod_start_s": pod_start_s,
        }

    yield "fastest", case(SPLIT, _resources(5.1))
    yield "single server", case(SPLIT, _resources(5.1), mode="single-server")
    yield "agent", case(SPLIT, _resources(5.1), priority="agent")
    reserved = [_node("srv-01", 104, 1000.0)] + [
        _node(f"srv-{i:02d}", 40, 188.0, reserved="x") for i in range(2, 13)
    ]
    yield "reserved", case(SPLIT, _resources(5.1), nodes=reserved, units=None)
    for per_worker in (2000.0, 200.0, 130.0, 800.0):
        yield f"shape {per_worker}", case(SPLIT, _resources(per_worker), units=None)
    gpu_nodes = [_node("a", 40, 188.0), _node("g", 16, 128.0, gpus=2)]
    yield "gpus", case(SPLIT, _resources(5.1, gpus=1), nodes=gpu_nodes, units=None)
    yield "no gpu", case(SPLIT, _resources(5.1, gpus=3), nodes=gpu_nodes, units=None)
    yield (
        "slots",
        case(
            SPLIT, _resources(5.1), nodes=[_node("a", 40, 188.0), _node("b", 40, 188.0)]
        ),
    )
    command = {"image": "i", "args": ["x"], "cores": 4, "memory_gb": 10.5, "gpus": 1}
    yield (
        "command",
        case(
            CMD,
            _resources(5.1),
            nodes=[_node("g", 16, 12.0, gpus=1)],
            units=None,
            settings=command,
            priority="standard",
        ),
    )
    for kw in ({"cores": 500}, {"memory_gb": 2000}, {"gpus": 1}, {}):
        settings = {"image": "i", "args": ["x"], "cores": 4, "memory_gb": 10} | kw
        yield (
            f"command {kw}",
            case(
                CMD, _resources(5.1), units=None, settings=settings, priority="standard"
            ),
        )
    yield "unsplit", case(SINGLE, _resources(5.1), units=None)
    yield "uses cores", case(CORES, _resources(5.1), units=None)
    for seconds in (0.1, 0.5, 1.0, 2.0, 3.0, 10.0):
        yield f"learned {seconds}", case(SPLIT, _resources(5.1, seconds=seconds))
    for start in (2.0, 20.0):
        yield (
            f"pod start {start}",
            case(SPLIT, _resources(5.1, seconds=1.0), pod_start_s=start),
        )
    for units in (40, 36, 1, 3, 0, -5):
        yield f"units {units}", case(SPLIT, _resources(5.1), units=units)
    yield (
        "single learned",
        case(SPLIT, _resources(5.1, seconds=10.0), mode="single-server"),
    )
    yield "single 3", case(SPLIT, _resources(5.1), mode="single-server", units=3)
    agents = [_node(f"agent-{i}", 19, 5.0) for i in range(3)]
    yield "rounding", case(SPLIT, _resources(0.2, base=0.5), nodes=agents, units=None)


def _random_cases(n: int) -> Iterator[tuple[str, dict[str, Any]]]:
    """A seeded sweep of plans over random nodes, resources and units."""
    rng = random.Random(2026)
    shapes = [
        (104, 1000.0, 0),
        (40, 188.0, 0),
        (19, 5.0, 0),
        (16, 128.0, 2),
        (8, 31.5, 0),
        (64, 500.0, 0),
        (2, 4.0, 0),
        (12, 62.7, 1),
    ]
    for i in range(n):
        nodes = []
        for j in range(rng.randint(1, 6)):
            cores, memory, gpus = rng.choice(shapes)
            reserved = "r" if rng.random() < 0.15 else None
            nodes.append(_node(f"n{j}", cores, memory, gpus, reserved))
        per_worker = rng.choice(
            [
                0.1,
                0.2,
                0.3,
                0.5,
                1.0,
                5.1,
                6.0,
                30.0,
                130.0,
                round(rng.uniform(0.05, 300), 2),
            ]
        )
        resources = _resources(
            per_worker,
            gpus=rng.choice([0, 0, 0, 1]),
            seconds=rng.choice([None, None, 0.01, 0.1, 1.0, 2.5, 10.0, 100.0]),
            base=rng.choice([0.5, 1.0, 2.0, 0.1]),
        )
        kind = rng.choice([SPLIT, SPLIT, SINGLE, CORES, CMD])
        settings = {}
        if kind is CMD:
            settings = {
                "image": "i",
                "args": ["x"],
                "cores": rng.choice([1, 2, 8, 40, 200]),
                "memory_gb": rng.choice([0.5, 1, 4.2, 10, 187.9, 1000]),
                "gpus": rng.choice([0, 0, 1]),
                "scratch_gb": rng.choice([0, 5.5]),
            }
        yield (
            f"random {i}",
            {
                "type": kind,
                "settings": settings,
                "resources": resources,
                "nodes": nodes,
                "mode": rng.choice(["fastest", "fastest", "single-server"]),
                "priority": rng.choice(["owner", "standard", "agent"]),
                "units": rng.choice([None, rng.randint(1, 2000), rng.randint(1, 40)])
                if kind is SPLIT
                else None,
                "pod_start_s": rng.choice([10.0, 2.0, 20.0, 0.5]),
            },
        )


def planner_cases() -> list[dict[str, Any]]:
    """The planner goldens."""
    return [
        _plan_case(name, case)
        for name, case in [*_planner_test_cases(), *_random_cases(300)]
    ]


# the compact YAML of a workflow


LONG_WORDS = " ".join(f"word{i}" for i in range(40))
YAML_STRINGS: list[Any] = [
    "plain",
    "",
    " lead",
    "trail ",
    "two  spaces",
    "a: b",
    "a:b",
    "- a",
    "-a",
    "? a",
    "#a",
    "a #b",
    "a#b",
    "[a]",
    "a, b",
    "{a}",
    "&a",
    "*a",
    "!a",
    "|a",
    ">a",
    "'a'",
    '"a"',
    "%a",
    "@a",
    "`a",
    "---",
    "...",
    "a\nb",
    "a\n\nb",
    "a \nb",
    "a\n b",
    "\na",
    "a\n",
    "tab\there",
    "bell\x07",
    "nul\x00",
    "del\x7f",
    "café",
    "smile \U0001f600",
    "nbsp\xa0x",
    "line sep",
    "bom﻿",
    "back\\slash",
    "it's",
    'say "hi"',
    "yes",
    "No",
    "on",
    "null",
    "~",
    "true",
    "3",
    "3.0",
    "1e3",
    "1_000",
    "0x1F",
    "017",
    "1:30",
    ".inf",
    ".nan",
    "2026-01-02",
    "2026-01-02 10:00:00",
    "<<",
    "=",
    LONG_WORDS,
    "x" * 100,
    "y" * 100 + " " + "z" * 30,
    LONG_WORDS + " é",
    LONG_WORDS + "\n" + LONG_WORDS,
    "'" + LONG_WORDS + "'",
    "é" * 90,
    "a" * 79 + " b",
    "a" * 80 + " b",
    "a" * 81 + " b c",
    " " + "x " * 60,
    "a  " * 40,
    "k" * 127,
]
YAML_VALUES: list[Any] = [
    *PALETTE,
    *YAML_STRINGS,
    1e-05,
    -0.0,
    123456789012345678,
    -7,
    [[1, 2], [], {}],
    [{"a": 1, "b": [2]}, {"c": {}}],
    {"nested": {"deep": {"x": [1, "two", 3.5]}}},
    {"k" * 127: 1, "k" * 124: 2},
    {"": "empty key", "3": "digit key", "yes": "bool key", "a: b": 1},
    {"a\nb": 1},
    [LONG_WORDS, [LONG_WORDS]],
]


def _yaml_workflow_bodies() -> Iterator[tuple[str, Any]]:
    """Bodies of `/workflows/yaml`: the workflows of the corpus and settings of many values."""
    for i, data in enumerate(TEST_WORKFLOWS):
        yield f"test {i}", data
    for name, data in _mutations(SMALL):
        yield name, data
    for name, text in _yaml_blocks():
        try:
            data = yaml.safe_load(text)
        except yaml.YAMLError:
            continue
        if isinstance(data, dict) and "tasks" in data:
            yield name, data
    for i, value in enumerate(YAML_VALUES):
        settings = {"value": value, "after": 1}
        task = {"id": "t", "type": "command", "settings": settings}
        yield f"value {i}", {"name": "w", "tasks": [task]}
        if isinstance(value, str):
            yield (
                f"name {i}",
                {
                    "name": value,
                    "reserve": value,
                    "tasks": [{"id": "t", "type": value}],
                },
            )
            yield (
                f"key {i}",
                {
                    "name": "w",
                    "tasks": [{"id": "t", "type": "c", "settings": {value: 1}}],
                },
            )
    yield (
        "defaults",
        {
            "name": "w",
            "split": "fastest",
            "reserve": None,
            "tasks": [
                {
                    "id": "a",
                    "type": "x",
                    "settings": {},
                    "inputs": {},
                    "split": "fastest",
                    "resources": {},
                    "stage": [],
                },
                {
                    "id": "b",
                    "type": "x",
                    "inputs": {"in": "a.out"},
                    "resources": {"workers": 2, "memory_per_worker_gb": 2, "gpus": 0},
                    "stage": ["in"],
                },
            ],
        },
    )


def workflow_yaml_cases() -> list[dict[str, Any]]:
    """JSON bodies and the compact YAML `workflow_yaml` writes of them, `/workflows/yaml`."""
    cases = []
    for name, data in _yaml_workflow_bodies():
        try:
            body = json.dumps(data, ensure_ascii=False, allow_nan=False)
        except TypeError, ValueError:
            continue  # a timestamp, a key which is no string: no JSON body has them
        try:
            workflow = Workflow.model_validate(json.loads(body))
        except ValidationError:
            cases.append({"name": name, "body": body, "yaml": None})
            continue
        text = workflow_yaml(workflow)
        # the text reads back as the workflow it was written of
        assert Workflow.model_validate(yaml.safe_load(text)) == workflow, name
        cases.append({"name": name, "body": body, "yaml": text})
    return cases


# resources


class _Cost(BaseModel):
    subset: str = "all"
    grid: list[float] = [1.0, 2.5]
    options: dict[str, Any] = {}
    level: int | None = None
    scale: float = 1.0


def _cost_type(setting: str) -> TaskType:
    return TaskType(
        name=f"demo.cost-{setting}",
        settings=_Cost,
        command="run {settings}",
        cost_setting=setting,
        hint=ResourceHint(memory_base_gb=1.0, memory_per_worker_gb=2.5, gpus=1),
    )


COST_TYPES = [_cost_type(s) for s in ("subset", "grid", "options", "level", "scale")]


def _observation(rng: random.Random, runs: list[str]) -> Observation:
    return Observation(
        per_worker_gb=rng.choice(
            [
                None,
                0.01,
                0.05,
                0.3,
                1.0,
                4.6,
                5.0,
                round(rng.uniform(0, 50), 3),
                rng.uniform(0, 300),
            ]
        ),
        seconds_per_unit=rng.choice([None, 0.001, 1.0, 2.5, rng.uniform(0, 100)]),
        oom=rng.random() < 0.25,
        run=rng.choice(runs),
    )


def admission_cases(n: int = 400) -> list[dict[str, Any]]:
    """The admissions of `simrun.admission.admit` over a seeded sweep of machines."""
    rng = random.Random(20261129)
    cases: list[dict[str, Any]] = []
    for i in range(n):
        candidates = []
        for _ in range(rng.randint(0, 6)):
            fixed = rng.random() < 0.3
            low = rng.randint(1, 4)
            high = low if fixed else rng.randint(low, 24)
            work = rng.choice([None, 0.0, 0.4, rng.uniform(1, 300), rng.uniform(1, 30)])
            candidates.append(
                Candidate(
                    min_cores=low,
                    max_cores=high,
                    memory_base_gb=rng.choice([0.0, 0.5, 1.0, rng.uniform(0, 3)]),
                    per_worker_gb=rng.choice([0.0, 0.1, 0.5, rng.uniform(0, 4)]),
                    work_s=work,
                )
            )
        free_cores = rng.randint(0, 24)
        free_memory = rng.choice([0.0, 4.0, 64.0, rng.uniform(-4, 64)])
        idle = rng.random() < 0.5
        grants = admit(free_cores, free_memory, idle, candidates)
        cases.append(
            {
                "name": f"admission {i}",
                "free_cores": free_cores,
                "free_memory_gb": free_memory,
                "idle": idle,
                "candidates": [dataclasses.asdict(c) for c in candidates],
                "grants": [dataclasses.asdict(g) for g in grants],
            }
        )
    return cases


def resources_cases() -> dict[str, Any]:
    """`resolve_observations` over seeded observations and `resource_key` of settings."""
    rng = random.Random(2911)
    hints = [
        ResourceHint(),
        ResourceHint(memory_base_gb=0.5, memory_per_worker_gb=0.5),
        ResourceHint(
            memory_base_gb=4.0, memory_per_worker_gb=6.0, scratch_gb=10.0, gpus=2
        ),
    ]
    overrides: list[ResourceOverride | None] = [
        None,
        None,
        ResourceOverride(),
        ResourceOverride(memory_per_worker_gb=3.5),
        ResourceOverride(scratch_gb=1.5, gpus=0),
        ResourceOverride(workers=2, gpus=1),
    ]
    resolved = []
    for i in range(400):
        runs = [f"r{j}" for j in range(rng.randint(1, 4))] + [""]
        rows = [
            _observation(rng, runs) for _ in range(rng.choice([0, 1, 2, 3, 5, 12, 20]))
        ]
        hint = rng.choice(hints)
        override = rng.choice(overrides)
        resolved.append(
            {
                "name": f"random {i}",
                "observations": [dataclasses.asdict(r) for r in rows],
                "hint": dataclasses.asdict(hint),
                "override": None if override is None else override.model_dump(),
                "resolved": dataclasses.asdict(
                    resolve_observations(rows, hint, override)
                ),
            }
        )
    keys = []
    for task_type in [SQUARES, COMMAND, *COST_TYPES]:
        variants: list[dict[str, Any]] = [{}, {"n": 3}, {"n": 3, "sleep_s": 2}]
        variants += [{"n": 1, "sleep_s": v} for v in PALETTE]
        variants += [
            {task_type.cost_setting or "x": v} for v in [*PALETTE, *YAML_STRINGS[:30]]
        ]
        variants += [
            {"options": {"b": 1, "a": [1.5, "é"]}},
            {"grid": [3, 1]},
            {"level": "2"},
        ]
        for i, settings in enumerate(variants):
            for model in ("", "hctz") if i == 0 else ("",):
                key = resource_key(task_type, settings, model)
                keys.append(
                    {
                        "name": f"{task_type.name} {i} {model}",
                        "type": task_type.name,
                        "settings": typed(settings),
                        "model": model,
                        "key": key.text(),
                    }
                )
    return {"manifests": [manifest_of(t) for t in COST_TYPES], "cases": resolved + keys}


# estimate


class _SubsetSettings(SQUARES.settings):  # ty: ignore[unsupported-base]
    subset: str = "all"


ESTIMATE_TYPES = {
    **BUILTIN,
    "demo.subset": dataclasses.replace(
        SQUARES, name="demo.subset", settings=_SubsetSettings, cost_setting="subset"
    ),
    "demo.report": TaskType(
        name="demo.report",
        settings=_Cost,
        command="report --settings {settings} --out {out}",
        uses_cores=True,
        hint=ResourceHint(memory_base_gb=0.5, memory_per_worker_gb=1.0),
    ),
}


def _source(name: str) -> dict[str, Any]:
    return {
        "name": name,
        "branch": "develop",
        "commit": "0" * 40,
        "dirty": False,
        "changed_files": [],
        "diff_sha256": "",
        "snapshot": "",
        "patch": None,
    }


def _report(
    per_worker: float, processes: int, units: int, unit_s: float
) -> WorkerReport:
    return WorkerReport(
        worker="w",
        node="srv-02",
        processes=processes,
        units_done=list(range(units)),
        seconds=unit_s * units / processes,
        unit_seconds=unit_s * units,
        peak_memory_bytes=int((0.5 + per_worker * processes) * 2**30),
        memory_limit_bytes=int((0.5 + per_worker * processes) * 2**30),
    )


def _squares(n: Any = 4, **task: Any) -> dict[str, Any]:
    return {"id": "squares", "type": "demo.squares", "settings": {"n": n}, **task}


def _estimate_requests() -> Iterator[tuple[str, str, dict[str, Any]]]:
    """Requests of `/estimate`: a name, the token and the body."""
    command = {"image": "i", "args": ["sum", "{input}"], "cores": 2, "memory_gb": 4}
    for n in (-5, 0, 1, 4, 36, 100, 360, 1000, 5000):
        yield f"n {n}", "t-mk", {"workflow": {"name": "w", "tasks": [_squares(n)]}}
    for token in ("t-alice", "t-alice-bot", "t-mk-bot"):
        yield (
            f"token {token}",
            token,
            {"workflow": {"name": "w", "tasks": [_squares(100)]}},
        )
    for sleep in (0.0, 0.5, 2):
        for model in ("", "hctz"):
            body = {
                "workflow": {
                    "name": "w",
                    "tasks": [_squares(360, settings={"n": 360, "sleep_s": sleep})],
                },
                "sources": [_source(model)] if model else [],
            }
            yield f"learned {sleep} {model}", "t-mk", body
    for subset in ("all", "a", "b"):
        task = {
            "id": "sub",
            "type": "demo.subset",
            "settings": {"n": 50, "subset": subset},
        }
        body = {
            "workflow": {"name": "w", "tasks": [task]},
            "sources": [_source("hctz")],
        }
        yield f"subset {subset}", "t-mk", body
    for split in ("fastest", "single-server"):
        workflow = {"name": "w", "split": split, "tasks": [_squares(100)]}
        yield f"workflow split {split}", "t-mk", {"workflow": workflow}
        workflow = {"name": "w", "tasks": [_squares(100, split=split)]}
        yield f"task split {split}", "t-mk", {"workflow": workflow}
        workflow = {"name": "w", "tasks": [_squares(100, split="fastest")]}
        yield f"request split {split}", "t-mk", {"workflow": workflow, "split": split}
    for override in (
        {"memory_per_worker_gb": 4.0},
        {"memory_per_worker_gb": 400.0},
        {"memory_per_worker_gb": 2000.0},
        {"gpus": 1},
        {"gpus": 5},
        {"scratch_gb": 20.0},
        {"workers": 3},
    ):
        workflow = {"name": "w", "tasks": [_squares(360, resources=override)]}
        yield f"override {override}", "t-mk", {"workflow": workflow}
    for reserve in ("srv-03", "srv-04", "nope"):
        workflow = {"name": "w", "reserve": reserve, "tasks": [_squares(100)]}
        yield f"reserve {reserve}", "t-mk", {"workflow": workflow}
        workflow = {"name": "w", "tasks": [_squares(100)]}
        yield (
            f"request reserve {reserve}",
            "t-mk",
            {"workflow": workflow, "reserve": reserve},
        )
    chain = {
        "name": "w",
        "tasks": [
            {
                "id": "sum",
                "type": "command",
                "settings": command,
                "inputs": {"in": "squares.squares"},
            },
            {"id": "report", "type": "demo.report", "inputs": {"in": "sum.out"}},
            _squares(40),
        ],
    }
    yield "chain", "t-mk", {"workflow": chain}
    for kw in (
        {"cores": 500},
        {"memory_gb": 2000},
        {"gpus": 1},
        {"scratch_gb": 5.5},
        {"cores": 40, "memory_gb": 188},
    ):
        task = {"id": "cmd", "type": "command", "settings": command | kw}
        yield f"command {kw}", "t-mk", {"workflow": {"name": "w", "tasks": [task]}}
    yield (
        "invalid",
        "t-mk",
        {
            "workflow": {
                "name": "w",
                "tasks": [_squares("x"), {"id": "b", "type": "nope"}],
            }
        },
    )
    yield "no tasks", "t-mk", {"workflow": {"name": "w", "tasks": []}}


def estimate_cases() -> dict[str, Any]:
    """`/estimate` and `/estimate/context` of the service on the fake backend.

    A case names its request, the answer of `/estimate` and the answer of
    `/estimate/context` to its sources, an index into `contexts`.
    """
    from fastapi.testclient import TestClient

    from simrun.config import ClusterConfig
    from simrun.service.app import ServiceSettings, create_app
    from simrun.testing import TEST_NODES, TOKENS, FakeBackend

    configs = {
        "cluster": (list(TEST_NODES), True, 10.0),
        "local": ([Node("host", 20, 62.5)], False, 10.0),
        "small": (
            [Node("a", 8, 31.0), Node("g", 16, 128.0, gpus=2, allocatable_cores=15.5)],
            True,
            2.0,
        ),
    }
    manifests: list[Any] = []
    contexts: list[Any] = []
    cases = []
    with tempfile.TemporaryDirectory() as tmp:
        for config, (nodes, extra_workers, pod_start_s) in configs.items():
            root = Path(tmp) / config
            tokens = root / "tokens.yaml"
            tokens.parent.mkdir(parents=True)
            tokens.write_text(yaml.safe_dump(TOKENS))
            settings = ServiceSettings(
                store=root / "store",
                db=root / "db" / "resources.sqlite",
                tokens=tokens,
                owner="mk",
                cluster=ClusterConfig(
                    registry="localhost:5000", pod_start_s=pod_start_s
                ),
                poll_s=3600.0,
                default_image="localhost:5000/base:1",
                web=None,
            )
            backend = FakeBackend(nodes=nodes)
            backend.store = settings.store
            backend.runs_images = False  # the sources of the cases have no snapshot
            backend.extra_workers = extra_workers
            if config == "cluster":
                backend.reserve("srv-04", "run-1")
            store = ResourceStore(settings.db)
            squares = ESTIMATE_TYPES["demo.squares"]
            subset = ESTIMATE_TYPES["demo.subset"]
            for model in ("", "hctz"):
                for _ in range(3):
                    store.record(
                        resource_key(squares, {"n": 1}, model),
                        _report(1.7, 8, 40, 0.25),
                        0.5,
                        run="r1",
                    )
                store.record(
                    resource_key(squares, {"n": 1, "sleep_s": 0.5}, model),
                    _report(2.2, 4, 12, 3.0),
                    0.5,
                    run="r2",
                )
                store.record(
                    resource_key(squares, {"n": 1, "sleep_s": 0.5}, model),
                    _report(3.0, 4, 0, 3.0),
                    0.5,
                    oom=True,
                    run="r3",
                )
            store.record(
                resource_key(subset, {"n": 1, "subset": "a"}, "hctz"),
                _report(12.0, 2, 10, 30.0),
                0.5,
                run="r4",
            )
            store.record(
                resource_key(subset, {"n": 1, "subset": "b"}, "hctz"),
                _report(0.3, 30, 300, 0.01),
                0.5,
                run="r5",
            )
            with TestClient(create_app(settings, backend, ESTIMATE_TYPES)) as client:
                headers = {"Authorization": "Bearer t-mk"}
                manifests = client.get("/task-types/manifests", headers=headers).json()
                for name, token, body in _estimate_requests():
                    headers = {"Authorization": f"Bearer {token}"}
                    context = client.post(
                        "/estimate/context",
                        json={"sources": body.get("sources", [])},
                        headers=headers,
                    )
                    answer = client.post("/estimate", json=body, headers=headers)
                    assert context.status_code == 200, context.text
                    assert answer.status_code in (200, 409, 422), (name, answer.text)
                    if context.json() not in contexts:
                        contexts.append(context.json())
                    cases.append(
                        {
                            "name": f"{config} {name}",
                            "request": body,
                            "context": contexts.index(context.json()),
                            "status": answer.status_code,
                            "answer": answer.json(),
                        }
                    )
    return {"manifests": manifests, "contexts": contexts, "cases": cases}


# the ledger

LEDGER_UNITS = 40
LEDGER_WORKERS = ("a", "b", "c", "w0")
# the time of a heartbeat which is stale, seconds since the epoch
LEDGER_OLD_BEAT = 1000.0


def ledger_cases(n: int = 400) -> dict[str, Any]:
    """A seeded sequence of the transitions of a ledger and their answers.

    Every case is an operation of `simrun.ledger.Ledger` by one of a few workers
    (`age` sets the heartbeat of a worker to `LEDGER_OLD_BEAT`, a stale one), its
    answer (a value or the message of the `ValueError`) and the state after it.
    The Rust ledger replays it on its stores (`crates/simrun-core/tests/ledger.rs`
    and `crates/simrun-exec/tests/ledger.rs`).
    """
    rng = random.Random(3)
    cases: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "units"
        ledger = Ledger.create(root, LEDGER_UNITS)
        for _ in range(n):
            op = rng.choice(
                ["claim"] * 4
                + ["complete"] * 3
                + ["release", "release_all", "heartbeat", "age", "release_stale"]
            )
            worker = rng.choice(LEDGER_WORKERS)
            claims = ledger.claims().get(worker, [])
            index = (
                rng.choice(claims)
                if claims and rng.random() < 0.8
                else rng.randrange(LEDGER_UNITS)
            )
            args: list[Any] = [worker]
            try:
                if op == "claim":
                    result: Any = ledger.claim(worker)
                elif op in ("complete", "release"):
                    args = [index, worker]
                    result = getattr(ledger, op)(index, worker)
                elif op == "release_all":
                    result = ledger.release_all(worker)
                elif op == "heartbeat":
                    result = ledger.heartbeat(worker)
                elif op == "age":
                    path = root / "heartbeats" / worker
                    path.parent.mkdir(exist_ok=True)
                    path.touch()
                    os.utime(path, (LEDGER_OLD_BEAT, LEDGER_OLD_BEAT))
                    result = None
                else:
                    args = [60.0, "w0"]
                    result = ledger.release_stale(60.0, "w0")
            except ValueError as error:
                result = {"error": str(error)}
            counts = ledger.counts()
            cases.append(
                {
                    "op": op,
                    "args": args,
                    "result": result,
                    "counts": [counts.pending, counts.claimed, counts.done],
                    "claims": dict(sorted(ledger.claims().items())),
                    "missing": ledger.missing(),
                }
            )
    return {"n_units": LEDGER_UNITS, "old_beat": LEDGER_OLD_BEAT, "cases": cases}


class _Report(BaseModel):
    title: str = "report"


PODSPEC_TYPES = {
    **BUILTIN,
    "demo.report": TaskType(
        name="demo.report",
        settings=_Report,
        inputs=("a", "b", "z"),
        command="report --settings {settings} --in={input} {input} --out {out}",
        hint=ResourceHint(memory_base_gb=1.25, memory_per_worker_gb=0.5),
    ),
    "demo.boxed": TaskType(
        name="demo.boxed",
        settings=_Report,
        command="boxed {out}",
        image="registry:5000/boxed:2",
    ),
}


def _podspec_record(sources: list[dict[str, Any]], image: str | None) -> RunRecord:
    """A run of every kind of task of the podspec cases."""
    command = {"image": "img:1", "cores": 2, "memory_gb": 4}
    tasks = [
        {"id": "squares", "type": "demo.squares", "settings": {"n": 4}},
        {
            "id": "report",
            "type": "demo.report",
            "inputs": {"b": "squares.squares", "a": "squares.squares"},
            "stage": ["a"],
        },
        {
            "id": "sum",
            "type": "command",
            "settings": command
            | {"args": ["sum", "{input}", "--out={out}", "-s", "{settings}"]},
            "inputs": {"z": "squares.squares", "y": "report.out", "Y": "report.out"},
        },
        {"id": "plain", "type": "command", "settings": command | {"args": ["echo"]}},
        {"id": "boxed", "type": "demo.boxed", "inputs": {"x": "squares.squares"}},
        {
            "id": "badstage",
            "type": "demo.report",
            "inputs": {"a": "squares.squares"},
            "stage": ["nope"],
        },
    ]
    return RunRecord(
        id="20261129-120000-abcdef",
        submitted_by="mk",
        owner="mk",
        agent=None,
        priority=Priority.OWNER,
        group=None,
        workflow=Workflow(name="podspec", tasks=tasks),
        sources=[SourceProvenance.model_validate(s) for s in sources],
        image=image,
        reserve=None,
        state=RunState.SUBMITTING,
        tasks={},
        plans={},
        backend_name=None,
        created=datetime.datetime(2026, 11, 29, 12, 0, tzinfo=datetime.UTC),
        finished=None,
        message=None,
    )


def _attempt(call: Callable[[], Any]) -> Any:
    try:
        return call()
    except ValueError as error:
        return {"error": str(error)}


def _podspec_case(
    record: RunRecord, task: TaskSpec, shape: PodShape, store: str, scratch: str
) -> dict[str, Any]:
    task_type = PODSPEC_TYPES[task.type]
    return {
        "record": record.model_dump(mode="json"),
        "task": task.id,
        "type": manifest_of(task_type),
        "shape": dataclasses.asdict(shape),
        "store": store,
        "scratch": scratch,
        "env": _attempt(
            lambda: podspec.env_values(record, task, task_type, shape, store, scratch)
        ),
        "argv": _attempt(
            lambda: podspec.unsplit_argv(record, task, task_type, store, scratch)
        ),
        "command": _attempt(
            lambda: list(
                podspec.unsplit_command(record, task, task_type, store, scratch)
            )
        ),
        "image": _attempt(lambda: podspec.image(record, task, task_type)),
        "merge_shape": dataclasses.asdict(
            podspec.merge_shape(shape, task_type.hint.memory_base_gb)
        ),
    }


ENV_REQUIREMENTS = [
    "",
    "pydantic==2.14.1\npyyaml==6.0.3\n",
    "editables==0.6\nhatchling==1.33.0\npydantic==2.14.1\n\n \t\n",
    "numpy==2.3.5 ; python_full_version >= '3.14'\npandas==2.3.3\n",
    "pkpdsim @ git+https://github.com/matthiaskoenig/pkpdsim@9065f38\npydantic==2.14.1\n",
    "name-with-ü==1.0\n\x1c",
    "--index-url https://pypi.org/simple\npydantic==2.14.1 \\\n    --hash=sha256:00\n",
    "--index-url https://pypi.org/simple\n"
    "--extra-index-url https://matthiaskoenig.github.io/roadrunner-wheels/simple/\n"
    "libroadrunner==2.12.0.dev714 \\\n    --hash=sha256:00\n",
    "pydantic==2.14.1 # not --extra-index-url x\n --extra-index-url y\n",
]
ENV_SYSTEM_PACKAGES: list[list[str]] = [
    [],
    ["libexpat1"],
    ["libexpat1", "zlib1g"],
    ["git"],
    ["libexpat1", "git", "libgomp1"],
]
ENV_BASES = [
    ClusterConfig(registry="reg:5000"),
    ClusterConfig(registry="localhost:5000", base_image="astral-sh/uv:0.13.7"),
    ClusterConfig(registry="reg:5000", base_image="ghcr.io/astral-sh/uv:0.13"),
    ClusterConfig(registry="reg:5000", base_image="localhost/uv:1"),
    ClusterConfig(registry="r.example:5000", base_image="host:5000/uv@sha256:00"),
    ClusterConfig(registry="reg:5000", base_image="uv"),
]
ENV_HARNESS = [
    (
        "simrun-0.4.0-py3-none-any.whl",
        "simrun_bin-0.4.0-py3-none-manylinux_2_28_x86_64.whl",
        "reg:5000/simrun-service:0.4.0",
    ),
    ("w.whl", "b.whl", "localhost:5000/simrun-service:0.1.0"),
    (
        "simrun-0.4.0-py3-none-any.whl",
        "simrun_bin-0.4.0-py3-none-musllinux_1_2_aarch64.whl",
        "ghcr.io/matthiaskoenig/simrun-service:0.4.0@sha256:ab",
    ),
]
ENV_PYTHONS = ["3.14", "3.15", "3.13"]
ENV_NAMES = [
    "pydantic",
    "My_Model",
    "my.lib",
    "Foo--Bar__baz..Qux",
    "a-",
    "_a_",
    "simrun-bin",
    "ÄÖ.ü",
]
ENV_CONSTRAINTS = [
    "",
    "# raised by hand\nhatchling==1.33.0\neditables == 0.6\n",
    "hatchling==1.33.0  # a comment\n\n   \nsetuptools==84.2.1\n",
    "Hatch_Ling==1.0\nhatchling==2.0\n",
    "hatchling>=1\n",
    "hatchling==1.0 ; python_version < '3'\n",
    "hatchling ==\n",
    "-r other.txt\n",
    "hatchling==1.0 extra\n",
    "hatchling==1!2.0+local.1\n",
]


def environment_cases() -> dict[str, Any]:
    """The Dockerfiles and image references of environments, and more.

    Also `base_image_ref` of clusters, the normalised names of packages and the
    pins of constraints files.
    """
    rng = random.Random(6)
    dockerfiles = []
    for i, requirements in enumerate(ENV_REQUIREMENTS):
        for python in ENV_PYTHONS:
            for j, packages in enumerate(ENV_SYSTEM_PACKAGES):
                for cluster in (ENV_BASES[(i + j) % len(ENV_BASES)],):
                    wheel, bin_wheel, harness = rng.choice(ENV_HARNESS)
                    lock = (
                        f'version = 1\nrevision = {i}\nrequires-python = ">={python}"\n'
                    )
                    env = Environment(
                        lock=lock,
                        lock_sha256=f"{rng.getrandbits(256):064x}",
                        python=python,
                        simrun_version="0.4.0",
                        editable=["snap/model"],
                        requirements=requirements,
                    )
                    base = cluster.base_image_ref()
                    text = dockerfile(
                        env,
                        base,
                        wheel,
                        packages,
                        bin_wheel=bin_wheel,
                        harness_image=harness,
                    )
                    dockerfiles.append(
                        {
                            "requirements": requirements,
                            "lock_sha256": env.lock_sha256,
                            "python": python,
                            "base_image": base,
                            "wheel": wheel,
                            "system_packages": packages,
                            "bin_wheel": bin_wheel,
                            "harness_image": harness,
                            "registry": cluster.registry,
                            "dockerfile": text,
                            "image_ref": image_ref(env, cluster.registry, text),
                        }
                    )
    bases = [
        {
            "registry": c.registry,
            "base_image": c.base_image,
            "base_image_ref": c.base_image_ref(),
        }
        for c in ENV_BASES
    ]
    names = {name: normalise(name) for name in ENV_NAMES}
    constraints = []
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "constraints.txt"
        for text in ENV_CONSTRAINTS:
            path.write_text(text)
            try:
                answer: Any = {"pins": load_constraints(path)}
            except ValueError as error:
                answer = {"error": str(error).replace(str(path), "<path>")}
            constraints.append({"text": text, **answer})
    return {
        "dockerfiles": dockerfiles,
        "bases": bases,
        "names": names,
        "constraints": constraints,
        "build_constraints": load_constraints(BUILD_CONSTRAINTS),
    }


def podspec_cases() -> list[dict[str, Any]]:
    """The environment and the commands of `simrun.podspec` over a corpus."""
    snapshot = _source("model") | {"snapshot": "snapshots/model/1"}
    library = _source("lib") | {"snapshot": "snapshots/lib/2"}
    tree = _source("model") | {"path": "/home/u/model"}
    records = [
        _podspec_record([], None),
        _podspec_record([snapshot], "env:1"),
        _podspec_record([snapshot, library, _source("plain")], None),
        _podspec_record([tree, library], "env:2"),
    ]
    shapes = [
        PodShape(1, 1, 1, 0.5, 2, 1.0, 0.0, 0),
        PodShape(8, 13, 4, 2.75, 25, 5.5, 10.0, 1),
        PodShape(2, 3, 2, 1e-05, 3, 1.25e16, 0.5, 0),
    ]
    places = [("/store", "/scratch/w0"), ("/home/u/.simrun/store", "/tmp/s")]
    return [
        _podspec_case(record, task, shape, *places[(r + s) % len(places)])
        for r, record in enumerate(records)
        for task in record.workflow.tasks
        for s, shape in enumerate(shapes)
    ]


LOCAL_DATA = ROOT / "crates" / "simrun-backend-local" / "tests" / "data"
LOCAL_SQUARES = {"n": 12}


def local_backend_squares() -> dict[str, Any]:
    """The outputs of `demo.squares` run by the python local backend.

    The python harness runs the python implementation of the type; the Rust
    local backend runs the native one and the example module, whose outputs
    `crates/simrun-backend-local/tests/backend.rs` compares with these.
    """
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        backend = LocalBackend(root / "store", root / "scratch", cores=2)
        try:
            workflow = Workflow(
                name="squares",
                tasks=[
                    {"id": "squares", "type": "demo.squares", "settings": LOCAL_SQUARES}
                ],
            )
            plan = plan_task(
                workflow.tasks[0],
                SQUARES,
                ResolvedResources(
                    memory_base_gb=0.5,
                    memory_per_worker_gb=0.5,
                    scratch_gb=0.0,
                    gpus=0,
                    seconds_per_unit=None,
                    samples=0,
                    source="plugin hint",
                ),
                backend.nodes(),
                SplitMode.FASTEST,
                Priority.OWNER,
                LOCAL_SQUARES["n"],
            )
            record = _podspec_record([], None).model_copy(update={"workflow": workflow})
            task_dir = root / "store" / "runs" / record.id / "tasks" / "squares"
            task_dir.mkdir(parents=True)
            (task_dir / "settings.json").write_text(json.dumps(LOCAL_SQUARES))
            (task_dir / "provenance.json").write_text("[]")
            name = backend.submit(
                record, {"squares": plan}, BUILTIN, ClusterConfig(registry="local")
            )
            deadline = time.monotonic() + 60
            while (phase := backend.status(name).phase) not in ("Succeeded", "Failed"):
                if time.monotonic() > deadline:
                    raise RuntimeError("the python local backend did not end")
                time.sleep(0.05)
            if phase != "Succeeded":
                raise RuntimeError("the python local backend failed on demo.squares")
            out = task_dir / "out"
            files = {
                str(p.relative_to(out)): p.read_text()
                for p in sorted(out.rglob("*"))
                if p.is_file()
            }
        finally:
            backend.close()
    return {"settings": LOCAL_SQUARES, "files": files}


# the Argo backend

ARGO_DATA = ROOT / "crates" / "simrun-backend-argo" / "tests" / "data"
ARGO_RUN = "20261105-120000-abc123"
ARGO_WF = "simrun-r1"
_REPORT_TYPE = PODSPEC_TYPES["demo.report"]
ARGO_TYPES = {
    **BUILTIN,
    "demo.report": _REPORT_TYPE,
    "demo.boxed": PODSPEC_TYPES["demo.boxed"],
    "demo.boxsplit": dataclasses.replace(
        SQUARES,
        name="demo.boxsplit",
        image="registry:5000/split:3",
        hint=ResourceHint(memory_base_gb=1.75, memory_per_worker_gb=0.5),
    ),
    "plot": TaskType(
        name="plot",
        settings=SQUARES.settings,
        inputs=("a", "b"),
        command="plot --input={input} --settings {settings} {input} --out {out}",
        image="localhost:5000/plot:2",
    ),
    "plot.simple": TaskType(
        name="plot.simple",
        settings=SQUARES.settings,
        command="plot --settings {settings} --out {out}",
        image="localhost:5000/plot:2",
    ),
}
ARGO_CONFIG = ClusterConfig(registry="localhost:5000")
_TEST_SHAPES = {
    "squares": PodShape(4, 3, 4, 0.5, 5, 0.75, 2.0, 1),
    "report": PodShape(2, 3, 1, 3.0, 5, 5.0, 0.0, 0),
}
ARGO_PLANS = {
    "squares": TaskPlan(
        "squares",
        3,
        _TEST_SHAPES["squares"],
        "simrun-owner-base",
        "simrun-owner-extra",
        10,
    ),
    "report": TaskPlan(
        "report",
        1,
        _TEST_SHAPES["report"],
        "simrun-owner-base",
        "simrun-owner-extra",
        None,
    ),
}


def _argo_record(
    tasks: list[dict[str, Any]],
    sources: list[dict[str, Any]],
    image: str | None = "localhost:5000/env:1",
    group: str | None = "g1",
    reserve: str | None = None,
    run_id: str = ARGO_RUN,
) -> RunRecord:
    """A run of the Argo cases."""
    return RunRecord(
        id=run_id,
        submitted_by="u",
        owner="o",
        agent=None,
        priority=Priority.OWNER,
        group=group,
        workflow=Workflow(name="demo", tasks=tasks),
        sources=[SourceProvenance.model_validate(s) for s in sources],
        image=image,
        reserve=reserve,
        state=RunState.QUEUED,
        tasks={t["id"]: TaskState.WAITING for t in tasks},
        plans={},
        backend_name=None,
        created=datetime.datetime(2026, 11, 5, 12, 0, tzinfo=datetime.UTC),
        finished=None,
        message=None,
    )


_ARGO_SNAPSHOT = _source("sbmlsim") | {"snapshot": "snapshots/sbmlsim/00"}
_ARGO_REPORT = {
    "id": "report",
    "type": "command",
    "settings": {
        "image": "localhost:5000/tools:1",
        "args": ["python", "-m", "report"],
        "cores": 2,
        "memory_gb": 3.0,
    },
    "inputs": {"sums": "squares.squares"},
    "stage": ["sums"],
}
_ARGO_SQUARES = {"id": "squares", "type": "demo.squares", "settings": {"n": 10}}


def _argo_test_cases() -> Iterator[tuple[str, RunRecord, dict[str, TaskPlan], Any]]:
    """The runs of `tests/test_argo.py`: name, record, plans, cluster."""
    tasks = [_ARGO_SQUARES, _ARGO_REPORT]
    plans = ARGO_PLANS

    def record(**fields: Any) -> RunRecord:
        return _argo_record(fields.pop("tasks", tasks), [_ARGO_SNAPSHOT], **fields)

    yield "test", record(), plans, ARGO_CONFIG
    yield "reserved", record(reserve="srv-01"), plans, ARGO_CONFIG
    python = ARGO_CONFIG.model_copy(update={"harness": "python"})
    yield "python harness", record(), plans, python
    runner = ARGO_CONFIG.model_copy(update={"service_account": "runner"})
    yield "service account", record(), plans, runner
    yield "missing image", record(image=None), plans, ARGO_CONFIG
    yield "group", record(group="Team A/" + "x" * 80), plans, ARGO_CONFIG
    yield "group other", record(group="Team A/" + "x" * 79 + "y"), plans, ARGO_CONFIG
    yield "no group", record(group=None), plans, ARGO_CONFIG
    merging = {
        k: dataclasses.replace(p, coordinator_merges=True) for k, p in plans.items()
    }
    yield "coordinator merges", record(), merging, ARGO_CONFIG
    single = {**plans, "squares": dataclasses.replace(plans["squares"], pods=1)}
    yield "single pod", record(), single, ARGO_CONFIG
    plain = _source("plain")
    unedited = _argo_record(tasks, [_ARGO_SNAPSHOT, plain])
    yield "source without snapshot", unedited, plans, ARGO_CONFIG
    plot = {"id": "plot", "type": "plot.simple", "settings": {"n": 1}}
    yield (
        "unsplit plugin",
        record(tasks=[plot]),
        {"plot": dataclasses.replace(plans["report"], task_id="plot")},
        ARGO_CONFIG,
    )
    summing = {
        "id": "sum",
        "type": "command",
        "settings": {
            "image": "localhost:5000/tools:1",
            "args": ["sum", "--input={input}", "{out}", "--settings={settings}"],
            "cores": 1,
            "memory_gb": 1.0,
        },
        "inputs": {"b": "squares.squares", "a": "squares.squares"},
    }
    yield (
        "command args",
        record(tasks=[_ARGO_SQUARES, summing]),
        {"squares": plans["squares"], "sum": plans["report"]},
        ARGO_CONFIG,
    )
    repeated = [
        _ARGO_SQUARES,
        {
            "id": "plot",
            "type": "plot",
            "settings": {"n": 1},
            "inputs": {"b": "squares.squares", "a": "other.out"},
            "stage": ["b"],
        },
        {"id": "other", "type": "plot", "settings": {"n": 1}},
    ]
    yield (
        "repeated inputs",
        record(tasks=repeated),
        {
            "squares": plans["squares"],
            "plot": plans["report"],
            "other": plans["report"],
        },
        ARGO_CONFIG,
    )


ARGO_GROUPS = [
    None,
    "g1",
    "Team A/" + "x" * 80,
    "UPPER",
    "a" * 63,
    "a" * 64,
    "-lead",
    "trail.",
    "café ☕",
    "",
    "...",
]
ARGO_IMAGES = [
    None,
    "localhost:5000/env:1",
    "localhost:5000/env:1",
    "registry:5000/env@sha256:00",
]
_ARGO_SPLIT_TYPES = ["demo.squares", "demo.boxsplit"]
_ARGO_UNSPLIT_TYPES = ["command", "demo.report", "demo.boxed", "plot", "plot.simple"]


def _argo_task(rng: random.Random, i: int, earlier: list[str]) -> dict[str, Any]:
    """A task of the sweep: split or unsplit, with inputs from the earlier tasks."""
    task_type = rng.choice(_ARGO_SPLIT_TYPES + _ARGO_UNSPLIT_TYPES)
    task: dict[str, Any] = {"id": f"t{i}", "type": task_type}
    if task_type == "command":
        args = rng.choice(
            [
                ["run", "{input}", "--out={out}", "-s", "{settings}"],
                ["echo"],
                [],
                ["sh", "-c", "cat {settings} > {out}/x"],
            ]
        )
        task["settings"] = {
            "image": rng.choice(["img:1", "localhost:5000/tools:1"]),
            "args": args,
            "cores": rng.randint(1, 8),
            "memory_gb": rng.choice([1.0, 2.5]),
        }
    elif task_type in ("demo.squares", "demo.boxsplit"):
        task["settings"] = {"n": rng.randint(1, 40)}
    elif task_type.startswith("plot"):
        task["settings"] = {"n": 1}
    if earlier and rng.random() < 0.7:
        ports = rng.sample(["a", "b", "z", "y"], rng.randint(1, 3))
        task["inputs"] = {
            port: f"{rng.choice(earlier)}.{rng.choice(['out', 'squares'])}"
            for port in ports
        }
        staged = [p for p in ports if rng.random() < 0.4]
        if rng.random() < 0.05:
            staged.append("nope")
        if staged:
            task["stage"] = staged
    return task


def _argo_shape(rng: random.Random) -> PodShape:
    per_worker = rng.choice([0.5, 0.75, 1.0, 2.75, 1e-05, 3.0])
    return PodShape(
        cores=rng.randint(1, 32),
        memory_gb=rng.randint(1, 200),
        processes=rng.randint(1, 16),
        per_worker_gb=per_worker,
        retry_memory_gb=rng.randint(1, 300),
        retry_per_worker_gb=rng.choice([per_worker, per_worker * 1.5, 1.25e16]),
        scratch_gb=rng.choice([0.0, 0.0, 2.0, 0.5, 10.0, 1e-05, 1.25e16]),
        gpus=rng.choice([0, 0, 0, 1, 2]),
    )


def _argo_config(rng: random.Random) -> ClusterConfig:
    fields: dict[str, Any] = {"registry": "localhost:5000"}
    if rng.random() < 0.3:
        fields["harness"] = "python"
    if rng.random() < 0.3:
        fields |= {"namespace": "runs", "local_queue": "q-1", "store_claim": "nfs"}
    if rng.random() < 0.3:
        fields |= {"store_mount": "/mnt/store", "scratch_path": "/var/scratch"}
    if rng.random() < 0.3:
        fields |= {
            "grace_s": rng.choice([0, 5, 3600]),
            "ttl_after_finished_s": rng.choice([0, 60]),
        }
    if rng.random() < 0.2:
        fields["service_account"] = "runner"
    return ClusterConfig(**fields)


def _argo_random_cases(
    n: int,
) -> Iterator[tuple[str, RunRecord, dict[str, TaskPlan], Any]]:
    """A seeded sweep of runs over the kinds of tasks, plans and clusters."""
    rng = random.Random(6)
    priorities = list(PRIORITY_VALUES)
    sources = [
        [],
        [_ARGO_SNAPSHOT],
        [_source("model") | {"path": "/home/u/model"}, _ARGO_SNAPSHOT],
        [_ARGO_SNAPSHOT, _source("lib") | {"snapshot": "snapshots/lib/2"}],
    ]
    for i in range(n):
        tasks: list[dict[str, Any]] = []
        for t in range(rng.randint(1, 4)):
            tasks.append(_argo_task(rng, t, [task["id"] for task in tasks]))
        plans: dict[str, TaskPlan] = {}
        for task in tasks:
            split = ARGO_TYPES[task["type"]].splittable
            base, extra = rng.choice(priorities), rng.choice(priorities)
            plans[task["id"]] = TaskPlan(
                task["id"],
                rng.choice([1, 2, 8]) if split else 1,
                _argo_shape(rng),
                base,
                extra,
                rng.randint(1, 40) if split else None,
                coordinator_merges=split and rng.random() < 0.5,
            )
        record = _argo_record(
            tasks,
            rng.choice(sources),
            image=rng.choice(ARGO_IMAGES),
            group=rng.choice(ARGO_GROUPS),
            reserve=rng.choice([None, None, "srv-02"]),
            run_id=rng.choice([ARGO_RUN, "20261129-235959-ffffff"]),
        )
        yield f"random {i}", record, plans, _argo_config(rng)


def argo_workflow_cases() -> dict[str, Any]:
    """The manifests `simrun.argo.to_argo` writes, or its refusals."""
    cases = []
    for name, record, plans, config in [
        *_argo_test_cases(),
        *_argo_random_cases(80),
    ]:
        used = sorted({t.type for t in record.workflow.tasks})
        types = {t: ARGO_TYPES[t] for t in used}
        case: dict[str, Any] = {
            "name": name,
            "record": record.model_dump(mode="json"),
            "plans": {k: dataclasses.asdict(p) for k, p in plans.items()},
            "types": used,
            "config": config.model_dump(mode="json"),
            "workflow_name": argo.workflow_name(record.id),
        }
        try:
            case["manifest"] = argo.to_argo(record, plans, types, config)
        except ValueError as error:
            case["error"] = str(error)
        cases.append(case)
    return {
        "types": {name: manifest_of(t) for name, t in ARGO_TYPES.items()},
        "cases": cases,
    }


def cwl_cases() -> dict[str, Any]:
    """The documents `simrun.cwl.to_cwl` writes for the runs of the Argo cases.

    The same runs as `argo_workflow_cases`, with the grace of their cluster and a
    scratch of their own, and the runs of `tests/test_cwl.py` with 1 to 4 pods.
    """
    rng = random.Random(7)
    runs = [*_argo_test_cases(), *_argo_random_cases(80)]
    squares = {**_ARGO_SQUARES, "settings": {"n": 20}}
    copy = {
        "id": "copy",
        "type": "command",
        "settings": {
            "image": "localhost:5000/tools:1",
            "args": ["sh", "-c", "cat {settings}"],
            "cores": 1,
            "memory_gb": 1.0,
        },
        "inputs": {"sums": "squares.squares"},
    }
    shape = PodShape(1, 1, 1, 0.5, 2, 0.75, 0.0, 0)
    for pods in (1, 2, 3, 4):
        plan = TaskPlan(
            "squares", pods, shape, "simrun-owner-base", "simrun-owner-extra", 20
        )
        copied = TaskPlan("copy", 1, shape, "b", "e", None)
        runs.append(
            (f"test pods {pods}", _argo_record([squares], []), {"squares": plan}, None)
        )
        runs.append(
            (
                f"test command pods {pods}",
                _argo_record([squares, copy], []),
                {"squares": plan, "copy": copied},
                None,
            )
        )
    cases = []
    for name, record, plans, config in runs:
        used = sorted({t.type for t in record.workflow.tasks})
        types = {t: ARGO_TYPES[t] for t in used}
        grace_s = (config or ARGO_CONFIG).grace_s
        scratch = rng.choice([DEFAULT_SCRATCH, "/scratch", "/var/tmp/s p"])
        case: dict[str, Any] = {
            "name": name,
            "record": record.model_dump(mode="json"),
            "plans": {k: dataclasses.asdict(p) for k, p in plans.items()},
            "types": used,
            "scratch": scratch,
            "grace_s": grace_s,
        }
        try:
            case["document"] = to_cwl(
                record, plans, types, scratch=scratch, grace_s=grace_s
            )
        except ValueError as error:
            case["error"] = str(error)
        cases.append(case)
    return {
        "types": {name: manifest_of(t) for name, t in ARGO_TYPES.items()},
        "cases": cases,
    }


ARGO_LABEL_TEXTS = [
    *[g for g in ARGO_GROUPS if g is not None],
    "Team A/" + "x" * 79 + "y",
    "a" * 54 + "-" * 20,
    "a.b_c-d",
    "A.B",
    "x" * 200,
    "İstanbul",
    "ΣΑΣ",
    "straße",
    "-",
    "_x_",
    "\U0001f600",
    "a\nb",
    "0",
]


def argo_label_cases() -> list[dict[str, Any]]:
    """The label values of `simrun.argo.label_value`."""
    return [{"text": t, "value": argo.label_value(t)} for t in ARGO_LABEL_TEXTS]


def _argo_node(
    name: str,
    kind: str | None,
    phase: str | None,
    children: list[str] | None = None,
    worker: str | None = None,
    message: str | None = None,
    exit_code: Any = None,
) -> dict[str, Any]:
    """A node of the status of a workflow, as `tests/service/test_argo_backend.py`."""
    node: dict[str, Any] = {
        "id": name,
        "name": f"{ARGO_WF}.{name}" if name else ARGO_WF,
        "type": kind,
        "phase": phase,
        "children": children or [],
    }
    if worker is not None:
        node["inputs"] = {"parameters": [{"name": "worker", "value": worker}]}
    if message is not None:
        node["message"] = message
    if exit_code is not None:
        node["outputs"] = {"exitCode": exit_code}
    return node


def _argo_workflow(*nodes: dict[str, Any], phase: str | None = "Running") -> Any:
    return {
        "metadata": {"name": ARGO_WF},
        "status": {"phase": phase, "nodes": {n["id"]: n for n in nodes}},
    }


_OOM = "main: OOMKilled (exit code 137)"


def _argo_status_test_cases() -> Iterator[Any]:
    """The workflows of the status tests of `tests/service/test_argo_backend.py`."""
    node, workflow = _argo_node, _argo_workflow
    yield workflow(
        node("", "DAG", "Running", ["a-w0", "a-extra"]),
        node("a-w0", "Retry", "Running", ["a-w0(0)"], "a-w0"),
        node("a-w0(0)", "Pod", "Running", worker="a-w0"),
        node("a-extra", "TaskGroup", "Running", ["a-extra(0:1)"]),
        node("a-extra(0:1)", "Retry", "Running", ["a-extra(0:1)(0)"], "a-w1"),
        node("a-extra(0:1)(0)", "Pod", "Pending", worker="a-w1"),
        node("b", "Retry", "Succeeded", ["b(0)"]),
        node("b(0)", "Pod", "Succeeded"),
    )
    yield {"metadata": {"name": ARGO_WF}}
    evicted = node("a-w0(0)", "Pod", "Error", worker="a-w0", message="pod deleted")
    yield workflow(
        node("a-w0", "Retry", "Running", ["a-w0(0)", "a-w0(1)"], "a-w0"),
        evicted,
        node("a-w0(1)", "Pod", "Pending", worker="a-w0"),
    )
    yield workflow(node("a-w0", "Retry", "Running", ["a-w0(0)"], "a-w0"), evicted)
    yield workflow(
        node("a-w0", "Retry", "Running", ["a-w0(0)", "a-w0(1)"], "a-w0"),
        evicted,
        node("a-w0(1)", "Pod", "Running", worker="a-w0"),
    )
    yield workflow(
        node("a-w0", "Retry", "Running", ["a-w0(0)", "a-w0(1)"], "a-w0"),
        node("a-w0(0)", "Pod", "Failed", worker="a-w0", message=_OOM),
        node("a-w0(1)", "Pod", "Pending", worker="a-w0"),
        node("a-extra(0:2)", "Retry", "Running", ["x(0)", "x(1)"], "a-w2"),
        node("x(0)", "Pod", "Failed", worker="a-w2", message=_OOM),
        node("x(1)", "Pod", "Failed", worker="a-w2", message=_OOM),
    )
    for message, exit_code in [
        ("pod deleted", None),
        ("Error (exit code 143)", "143"),
        ("Pod was evicted", None),
        ("Error (exit code 1)", "1"),
        ("Error (exit code 137)", "137"),
        (_OOM, "137"),
        ("init: OOMKilled (exit code 137)", None),
    ]:
        for phase in ("Error", "Failed"):
            yield workflow(
                node("a-w0", "Retry", "Running", ["a-w0(0)", "a-w0(1)"], "a-w0"),
                node("a-w0(0)", "Pod", phase, None, "a-w0", message, exit_code),
                node("a-w0(1)", "Pod", "Pending", worker="a-w0"),
            )
    yield workflow(
        node("a-w0", "Retry", "Failed", ["a-w0(0)"], "a-w0"),
        node("a-w0(0)", "Pod", "Failed", worker="a-w0"),
        phase="Failed",
    )
    yield workflow(
        node("b", "Retry", "Running", ["b(0)", "b(1)"]),
        node("b(0)", "Pod", "Failed", message=_OOM, exit_code="137"),
        node("b(1)", "Pod", "Running"),
        node("a-merge", "Retry", "Running", ["a-merge(0)"]),
        node("a-merge(0)", "Pod", "Failed", message=_OOM),
    )


_STATUS_PHASES = [
    None,
    "",
    "Pending",
    "Running",
    "Succeeded",
    "Failed",
    "Error",
    "Omitted",
    "Skipped",
]
_STATUS_MESSAGES = [
    None,
    "",
    _OOM,
    "OOMKilled",
    "init: OOMKilled (exit code 137)",
    "wait: Error (exit code 2)",
    "main: Error (exit code 1)",
    "Error (exit code 143)",
    "Error (exit code -1)",
    "pod deleted",
    "Pod was evicted",
    "main: Error (exit code 137) after (exit code 3)",
]
_STATUS_EXIT_CODES = [None, "137", "143", "1", "0", "-1", 0, 137, 3.0, "x", "", True]


def _argo_status_random(rng: random.Random) -> Any:
    """A workflow of a seeded sweep: DAG, task groups, retries and their pods."""
    nodes: list[dict[str, Any]] = []
    tops: list[str] = []
    for t in range(rng.randint(0, 4)):
        task = rng.choice(["a", "b-c", "d"]) + str(t)
        kind = rng.choice(["w0", "extra", "merge", "unsplit"])
        if kind == "extra":
            group = f"{task}-extra"
            items = [f"{group}({i}:{i + 1})" for i in range(rng.randint(1, 3))]
            nodes.append(_argo_node(group, "TaskGroup", rng.choice(_STATUS_PHASES)))
            tops.append(group)
            retried = [(item, f"{task}-w{i + 1}") for i, item in enumerate(items)]
        else:
            name = {"w0": f"{task}-w0", "merge": f"{task}-merge"}.get(kind, task)
            worker = name if kind == "w0" else None
            retried = [(name, worker)]
            tops.append(name)
        for name, worker in retried:
            attempts = [f"{name}({a})" for a in range(rng.randint(0, 3))]
            if rng.random() < 0.15:
                attempts.append(f"{name}(9)-gone")
            nodes.append(
                _argo_node(
                    name,
                    rng.choice(["Retry", "Retry", "Retry", "Pod", None]),
                    rng.choice(_STATUS_PHASES),
                    attempts,
                    worker if rng.random() < 0.9 else None,
                )
            )
            for attempt in attempts:
                if attempt.endswith("-gone"):
                    continue
                nodes.append(
                    _argo_node(
                        attempt,
                        "Pod",
                        rng.choice(_STATUS_PHASES),
                        None,
                        rng.choice([worker, worker, "", None]),
                        rng.choice(_STATUS_MESSAGES),
                        rng.choice(_STATUS_EXIT_CODES),
                    )
                )
    nodes.append(_argo_node("", "DAG", rng.choice(_STATUS_PHASES), tops))
    if rng.random() < 0.2:
        outside = _argo_node("x", "Pod", "Failed", message=_OOM)
        outside["name"] = "simrun-other.x"
        nodes.append(outside)
    if rng.random() < 0.1:
        nodes.append({"id": "bare"})
    rng.shuffle(nodes)
    workflow = _argo_workflow(*nodes, phase=rng.choice(_STATUS_PHASES))
    if rng.random() < 0.05:
        workflow["status"] = None
    return workflow


def argo_status_cases() -> list[dict[str, Any]]:
    """The statuses `workflow_status` reads of workflows of Argo."""
    rng = random.Random(7)
    workflows = [*_argo_status_test_cases()]
    workflows += [_argo_status_random(rng) for _ in range(200)]
    return [
        {
            "workflow": w,
            "status": argo_backend.workflow_status(w).model_dump(mode="json"),
        }
        for w in workflows
    ]


def _attempt_any(call: Callable[[], Any]) -> Any:
    """The answer of a call, or its refusal (ValueError)."""
    try:
        return call()
    except ValueError as error:
        return {"error": str(error)}


ARGO_QUANTITIES = [
    "0",
    "1",
    "20",
    "250m",
    "100m",
    "19500m",
    "0.5",
    "1.5",
    ".5",
    "5.",
    "+2",
    "1e3",
    "1E3m",
    "1k",
    "2M",
    "1G",
    "512Mi",
    "1Gi",
    "1.5Gi",
    "6442450Ki",
    "2Ti",
    "1Pi",
    "1Ei",
    "1mi",
    "3n",
    "7u",
    "12345678901234567890Mi",
    "0.1",
    "1_000",
    " 2 ",
    7,
    0.25,
    "abc",
    "5ki",
    "1Qi",
    "Mi",
    "",
    "1.2.3",
]


def _container(requests: dict[str, Any], **extra: Any) -> dict[str, Any]:
    return {"name": "c", "resources": {"requests": requests}, **extra}


def _argo_pod(
    node: str | None,
    namespace: str = "kube-system",
    containers: list[dict[str, Any]] | None = None,
    init: list[dict[str, Any]] | None = None,
    labels: dict[str, str] | None = None,
) -> dict[str, Any]:
    """A pod as `tests/service/test_argo_backend.py` writes them."""
    return {
        "metadata": {"name": "p", "namespace": namespace, "labels": labels or {}},
        "spec": {
            "nodeName": node,
            "containers": containers or [],
            "initContainers": init or [],
        },
    }


def _random_requests(rng: random.Random) -> dict[str, Any]:
    requests: dict[str, Any] = {}
    if rng.random() < 0.8:
        requests["cpu"] = rng.choice(ARGO_QUANTITIES[:30])
    if rng.random() < 0.8:
        requests["memory"] = rng.choice(ARGO_QUANTITIES[:30])
    return requests


def _random_pod(rng: random.Random, nodes: list[str], namespace: str) -> Any:
    containers = [_container(_random_requests(rng)) for _ in range(rng.randint(0, 3))]
    init = []
    for _ in range(rng.randint(0, 3)):
        extra = {"restartPolicy": "Always"} if rng.random() < 0.4 else {}
        init.append(_container(_random_requests(rng), **extra))
    labels = {"workflows.argoproj.io/workflow": ARGO_WF} if rng.random() < 0.4 else {}
    pod = _argo_pod(
        rng.choice([*nodes, None, "elsewhere"]),
        rng.choice([namespace, "kube-system"]),
        containers,
        init,
        labels,
    )
    if rng.random() < 0.3:
        pod["spec"]["overhead"] = _random_requests(rng)
    if rng.random() < 0.05:
        pod["spec"] = None
    return pod


def argo_request_cases() -> list[dict[str, Any]]:
    """The requests `pod_requests` counts of pods, or its refusals."""
    pods = [
        _argo_pod("n1"),
        _argo_pod(
            "n1",
            containers=[
                _container({"cpu": "250m", "memory": "512Mi"}),
                _container({"memory": "512Mi"}),
            ],
        ),
        _argo_pod(
            "n1",
            containers=[_container({"cpu": "1"})],
            init=[_container({"cpu": "2", "memory": "1Gi"})],
        ),
    ]
    overhead = json.loads(json.dumps(pods[2]))
    overhead["spec"]["overhead"] = {"cpu": "100m", "memory": "128Mi"}
    pods.append(overhead)
    pods += [
        _argo_pod("n1", containers=[_container({"cpu": q, "memory": q})])
        for q in ARGO_QUANTITIES
    ]
    pods += [{}, {"spec": {}}, {"spec": {"containers": [{"name": "x"}]}}]
    rng = random.Random(8)
    pods += [_random_pod(rng, ["n1"], "simrun") for _ in range(120)]
    return [
        {"pod": p, "requests": _attempt_any(lambda p=p: argo_backend.pod_requests(p))}
        for p in pods
    ]


def _k8s_node(
    taints: list[dict[str, Any]] | None = None,
    labels: dict[str, str] | None = None,
    unschedulable: Any = False,
    name: str = "n1",
    **allocatable: Any,
) -> dict[str, Any]:
    """A node as `tests/service/test_argo_backend.py` writes them."""
    return {
        "metadata": {"name": name, "labels": labels or {}},
        "spec": {"taints": taints, "unschedulable": unschedulable},
        "status": {"allocatable": {"cpu": "20", "memory": "6442450Ki", **allocatable}},
    }


_RESERVED = {"key": "simrun/reserved", "value": "r1", "effect": "NoExecute"}
_TAINTS = [
    _RESERVED,
    {"key": "simrun/reserved", "value": "r2", "effect": "NoSchedule"},
    {"key": "simrun/reserved", "value": "", "effect": "NoExecute"},
    {"key": "node-role.kubernetes.io/control-plane", "effect": "NoSchedule"},
    {"key": "x", "effect": "PreferNoSchedule"},
    {"key": "y", "value": "1", "effect": "NoExecute"},
    {"key": "z"},
]


def _random_k8s_node(rng: random.Random, name: str) -> dict[str, Any]:
    taints = rng.sample(_TAINTS, rng.randint(0, 2)) if rng.random() < 0.6 else None
    labels = rng.choice(
        [None, {"simrun/reserved": "r3"}, {"simrun/reserved": ""}, {"a": "b"}]
    )
    allocatable = {
        "cpu": rng.choice(["20", "19500m", "4", "0", "100m", "104", "1.5"]),
        "memory": rng.choice(
            ["6442450Ki", "1Gi", "256Mi", "1000Gi", "0", "16G", "128974848Ki"]
        ),
    }
    if rng.random() < 0.3:
        allocatable["nvidia.com/gpu"] = rng.choice(["0", "1", "2", "1.5", "500m"])
    node = _k8s_node(
        taints,
        labels,
        rng.choice([False, False, False, True, None, "yes", 0]),
        name,
        **allocatable,
    )
    if rng.random() < 0.05:
        node["status"] = None
    return node


def argo_node_cases() -> list[dict[str, Any]]:
    """The nodes of the planner `node_from` makes of Kubernetes nodes."""
    gpus = _k8s_node(cpu="19500m")
    gpus["status"]["allocatable"]["nvidia.com/gpu"] = "2"
    cases: list[tuple[Any, tuple[float, float]]] = [
        (_k8s_node(), (0.0, 0.0)),
        (gpus, (0.0, 0.0)),
        (_k8s_node([_RESERVED]), (0.0, 0.0)),
        (_k8s_node(labels={"simrun/reserved": "r2"}), (0.0, 0.0)),
        (_k8s_node([_TAINTS[3]]), (0.0, 0.0)),
        (_k8s_node([_TAINTS[4]]), (0.0, 0.0)),
        (_k8s_node(unschedulable=True), (0.0, 0.0)),
        (_k8s_node(), (0.5, 2.0)),
        (_k8s_node(cpu="abc"), (0.0, 0.0)),
        (_k8s_node(), (19.9, 5.89)),
        (_k8s_node(), (30.0, 10.0)),
    ]
    rng = random.Random(9)
    used = [0.0, 0.5, 1.25, 0.1, 19.9, 0.30000000000000004]
    for i in range(120):
        node = _random_k8s_node(rng, f"n{i}")
        cases.append((node, (rng.choice(used), rng.choice(used))))
    return [
        {
            "node": n,
            "used": list(u),
            "result": _attempt_any(
                lambda n=n, u=u: (
                    None if (r := argo_backend.node_from(n, u)) is None else asdict(r)
                )
            ),
        }
        for n, u in cases
    ]


def asdict(value: Any) -> dict[str, Any]:
    """A dataclass as a dict."""
    return dataclasses.asdict(value)


class _ArgoFake(ArgoBackend):
    """The Argo backend on answers given: the pods, the nodes, the node to reserve."""

    def __init__(
        self,
        config: ClusterConfig,
        pods: list[Any] | None = None,
        nodes: list[Any] | None = None,
        node: Any = None,
    ) -> None:
        self.config = config
        self.api = client.ApiClient()
        self.patches: list[Any] = []
        self.sent: dict[str, Any] = {}
        self._node_answer = node
        self._pod_answer = pods or []

        def listing(items: list[Any]) -> Callable[..., Any]:
            return lambda *args, **kwargs: SimpleNamespace(items=items)

        self.core = SimpleNamespace(
            list_node=listing(nodes or []),
            list_pod_for_all_namespaces=listing(pods or []),
            read_namespaced_pod_log=lambda *args, **kwargs: "",
            create_namespaced_config_map=lambda ns, body: self._send(
                "config_map", body
            ),
        )
        self.batch = SimpleNamespace(
            create_namespaced_job=lambda ns, body: (
                self._send("job", body) or {"metadata": {"uid": "u-1"}}
            ),
            read_namespaced_job=lambda *args: {"status": {"succeeded": 1}},
            delete_namespaced_job=lambda *args, **kwargs: None,
        )

    def _send(self, what: str, body: Any) -> None:
        self.sent[what] = self.api.sanitize_for_serialization(body)

    def _pods(self, labels: str, fields: str | None = None) -> list[dict[str, Any]]:
        return self._pod_answer

    def _node(self, node: str) -> dict[str, Any]:
        return self._node_answer

    def _patch_node(self, node: str, body: dict[str, Any]) -> None:
        self.patches.append(body)


def argo_cluster_cases() -> list[dict[str, Any]]:
    """The nodes of `ArgoBackend.nodes` over the nodes and the pods of a cluster."""
    config = ClusterConfig(registry="localhost:5000")
    daemon = _argo_pod("n1", containers=[_container({"cpu": "500m", "memory": "1Gi"})])
    run = _argo_pod(
        "n1",
        namespace="simrun",
        containers=[_container({"cpu": "4", "memory": "4Gi"})],
        labels={"workflows.argoproj.io/workflow": "simrun-r1"},
    )
    elsewhere = _argo_pod("n2", containers=[_container({"cpu": "8", "memory": "8Gi"})])
    infrastructure = _argo_pod(
        "n1",
        namespace="simrun",
        containers=[_container({"memory": "1Gi"})],
        labels={"app": "x"},
    )
    clusters: list[tuple[list[Any], list[Any]]] = [
        ([_k8s_node()], [daemon, run, elsewhere, infrastructure]),
        ([_k8s_node()], []),
        ([], [daemon]),
    ]
    rng = random.Random(10)
    for _ in range(40):
        names = [f"n{i}" for i in range(rng.randint(1, 4))]
        nodes = [_random_k8s_node(rng, name) for name in names]
        pods = [_random_pod(rng, names, "simrun") for _ in range(rng.randint(0, 8))]
        clusters.append((nodes, pods))
    cases = []
    for nodes, pods in clusters:
        fake = _ArgoFake(config, pods=pods, nodes=nodes)
        result = _attempt_any(lambda fake=fake: [asdict(n) for n in fake.nodes()])
        cases.append(
            {
                "namespace": config.namespace,
                "nodes": nodes,
                "pods": pods,
                "result": result,
            }
        )
    return cases


def _placement_pod(
    name: str | None,
    annotation: str | None,
    phase: str | None,
    env: list[dict[str, Any]] | None = None,
    workflow: str | None = ARGO_WF,
    node: str | None = "n2",
) -> dict[str, Any]:
    pod = _argo_pod(
        node,
        namespace="simrun",
        containers=[{"name": "main", "resources": {"requests": {"cpu": "4"}}}],
        labels={"workflows.argoproj.io/workflow": workflow} if workflow else {},
    )
    if name is not None:
        pod["metadata"]["name"] = name
    else:
        del pod["metadata"]["name"]
    if annotation is not None:
        pod["metadata"]["annotations"] = {"workflows.argoproj.io/node-name": annotation}
    if phase is not None:
        pod["status"] = {"phase": phase}
    if env is not None:
        pod["spec"]["containers"][0]["env"] = env
    return pod


_ENVS = [
    None,
    [],
    [{"name": "SIMRUN_WORKER", "value": "squares-w1"}],
    [
        {"name": "SIMRUN_WORKER", "value": "squares-w1"},
        {"name": "SIMRUN_ATTEMPT", "value": "2"},
    ],
    [{"name": "SIMRUN_ATTEMPT", "value": "{{retries}}"}],
    [{"name": "SIMRUN_ATTEMPT"}],
    [{"name": "SIMRUN_ATTEMPT", "value": " 3 "}],
    [{"name": "SIMRUN_ATTEMPT", "value": "-1"}],
    [{"name": "SIMRUN_ATTEMPT", "value": "1_0"}],
    [{"name": "SIMRUN_ATTEMPT", "value": "+4"}],
    [{"name": "SIMRUN_ATTEMPT", "value": "1.0"}],
    [{"name": "SIMRUN_WORKER"}],
]
_ANNOTATIONS = [
    None,
    "",
    f"{ARGO_WF}.squares-extra(0:1)",
    f"{ARGO_WF}.squares-extra(0:1)(2)",
    f"{ARGO_WF}.squares-merge",
    f"{ARGO_WF}.squares-w0(3)",
    f"{ARGO_WF}.a(b)c",
    f"{ARGO_WF}.a.b(1)",
    "no-dot",
    f"{ARGO_WF}.",
]


def argo_placement_cases() -> list[dict[str, Any]]:
    """The placements `ArgoBackend.placements` makes of the pods of runs."""
    config = ClusterConfig(registry="localhost:5000")
    pods = []
    for env in _ENVS:
        for annotation in _ANNOTATIONS[1:4]:
            pods.append(_placement_pod("p", annotation, "Running", env))
    for annotation in _ANNOTATIONS:
        pods.append(_placement_pod("p", annotation, "Pending"))
    pods.append(_placement_pod(None, _ANNOTATIONS[2], None, workflow=None))
    pods.append(_placement_pod(None, _ANNOTATIONS[2], None, node=None))
    other = _placement_pod("p", _ANNOTATIONS[2], "Running", _ENVS[3])
    other["spec"]["containers"][0]["name"] = "wait"
    pods.append(other)
    two = _placement_pod("p", _ANNOTATIONS[2], "Running", [])
    two["spec"]["containers"].append(
        {"name": "main", "env": [{"name": "SIMRUN_ATTEMPT", "value": "5"}]}
    )
    pods.append(two)
    pods.append({})
    cases = []
    for pod in pods:
        found = _ArgoFake(config, pods=[pod]).placements()
        placement = found[0].model_dump(mode="json") if found else None
        cases.append({"pod": pod, "placement": placement})
    return cases


def _log_pod(name: str, node: str, created: str | None, phase: Any) -> Any:
    pod: dict[str, Any] = {
        "metadata": {
            "name": name,
            "annotations": {"workflows.argoproj.io/node-name": f"{ARGO_WF}.{node}"},
        },
        "status": {"phase": phase},
    }
    if created is not None:
        pod["metadata"]["creationTimestamp"] = created
    return pod


def argo_log_cases() -> list[dict[str, Any]]:
    """The pods of a task whose logs `ArgoBackend.logs` reads, in their order."""
    config = ClusterConfig(registry="localhost:5000")
    names = [
        "a-w0(0)",
        "a-extra(1:2)(3)",
        "a-merge(0)",
        "a(0)",
        "a",
        "ab(0)",
        "b-w0(0)",
        "a-extra(0)",
        "a-w1(0)",
        "a.b-w0",
        "a.b-merge(1)",
        "a-w0",
        "a-extra(1:2)",
        "",
    ]
    rng = random.Random(11)
    cases = []
    for i in range(40):
        pods = []
        for j in range(rng.randint(0, 6)):
            created = rng.choice(
                [None, "", *(f"2026-01-01T00:00:0{k}Z" for k in "123")]
            )
            phase = rng.choice(["Succeeded", "Failed", "Running", "Pending", None])
            pods.append(_log_pod(f"p{i}-{j}", rng.choice(names), created, phase))
        if rng.random() < 0.1:
            pods.append({"metadata": {"name": f"p{i}-bare"}})
        task = rng.choice(["a", "a.b", "b"])
        fake = _ArgoFake(config, pods=pods)
        logs = [
            {"node": log.node, "pod": log.pod, "done": log.done}
            for log in fake.logs(ARGO_WF, task)
        ]
        cases.append({"workflow": ARGO_WF, "task": task, "pods": pods, "logs": logs})
    return cases


def argo_reservation_cases() -> list[dict[str, Any]]:
    """The patches of `ArgoBackend.reserve` and `unreserve` of nodes."""
    config = ClusterConfig(registry="localhost:5000")
    other = {"key": "other", "value": "x", "effect": "NoSchedule"}
    nodes: list[Any] = []
    for taints in (
        None,
        [],
        [other],
        [_RESERVED],
        [other, _RESERVED],
        [_RESERVED, {"key": "simrun/reserved", "value": "r2", "effect": "NoExecute"}],
        [{"key": "simrun/reserved", "value": "r1", "effect": "NoSchedule"}, other],
    ):
        for labels in (None, {}, {"simrun/reserved": "r1"}, {"simrun/reserved": "r2"}):
            node = _k8s_node(taints, labels)
            node["metadata"]["resourceVersion"] = "7"
            if labels is None:
                del node["metadata"]["labels"]
            nodes.append(node)
    bare = {"metadata": {"name": "n1", "resourceVersion": "8"}}
    nodes.append(bare)
    cases = []
    for node in nodes:
        for run_id in ("r1", "r2"):
            reserving = _ArgoFake(config, node=node)
            reserving.reserve("n1", run_id)
            releasing = _ArgoFake(config, node=node)
            releasing.unreserve("n1", run_id)
            cases.append(
                {
                    "node": node,
                    "run": run_id,
                    "reserve": reserving.patches[0],
                    "unreserve": releasing.patches[0] if releasing.patches else None,
                }
            )
    return cases


_REGISTRY_REFS = [
    "k3d-simrun-registry:5000/simrun/env:abc",
    "k3d-simrun-registry:5000/env",
    "k3d-simrun-registry:5000/env@sha256:00",
    "k3d-simrun-registry:5000/a/b:c@sha256:01",
    "k3d-simrun-registry:5000/",
    "k3d-simrun-registry:5000",
    "k3d-simrun-registry:5000/env:",
    "docker.io/library/python:3",
    "",
    "localhost:5000/x:1",
]


def argo_image_cases() -> list[dict[str, Any]]:
    """The URLs of `manifest_url` and the build jobs of `ArgoBackend.build_image`."""
    base = ClusterConfig(registry="k3d-simrun-registry:5000")
    configs = [
        base,
        base.model_copy(update={"registry_url": "http://localhost:5000/"}),
        base.model_copy(update={"registry_url": "https://r.example/base//"}),
        ClusterConfig(
            registry="localhost:5000",
            buildkit="tcp://b:1",
            buildctl_image="moby/buildkit:x",
            namespace="runs",
        ),
    ]
    cases: list[dict[str, Any]] = []
    for config in configs:
        for ref in _REGISTRY_REFS:
            cases.append(
                {
                    "kind": "manifest_url",
                    "ref": ref,
                    "config": config.model_dump(mode="json"),
                    "url": _attempt_any(
                        lambda r=ref, c=config: argo_backend.manifest_url(r, c)
                    ),
                }
            )
    contexts: list[list[dict[str, Any]]] = [
        [{"name": "Dockerfile", "text": "FROM scratch\n"}],
        [
            {"name": "uv.lock", "text": "version = 1\n"},
            {"name": "Dockerfile", "text": "FROM python:3.14 ☕\n"},
            {"name": "bytes.bin", "fill": "\x00\xff", "size": 3},
        ],
        [{"name": "Dockerfile", "text": "x"}, {"name": "sub", "directory": True}],
        # base64 of more than `MAX_CONTEXT_BYTES`
        [{"name": "a", "fill": "a", "size": 750_001}],
    ]
    for config in configs[::3]:
        for ref in ("k3d-simrun-registry:5000/x:1", "localhost:5000/env:abc"):
            for files in contexts:
                cases.append(_argo_build_case(config, ref, files))
    return cases


def _argo_build_case(
    config: ClusterConfig, ref: str, files: list[dict[str, Any]]
) -> dict[str, Any]:
    """The job and the ConfigMap `build_image` sends for a context, or its refusal."""
    with tempfile.TemporaryDirectory() as tmp:
        context = Path(tmp) / "context"
        context.mkdir()
        for f in files:
            path = context / f["name"]
            if f.get("directory"):
                path.mkdir()
            elif "text" in f:
                path.write_bytes(f["text"].encode())
            else:
                fill = f["fill"].encode("latin-1")
                path.write_bytes((fill * f["size"])[: f["size"]])
        fake = _ArgoFake(config)
        fixed = uuid.UUID("0123456789abcdef0123456789abcdef")
        case: dict[str, Any] = {
            "kind": "build",
            "ref": ref,
            "config": config.model_dump(mode="json"),
            "files": files,
            "suffix": fixed.hex[:6],
        }
        with unittest.mock.patch.object(argo_backend.uuid, "uuid4", lambda: fixed):
            try:
                fake.build_image(context, ref)
            except ValueError as error:
                case["error"] = str(error).replace(str(context), "{context}")
                return case
    case["job"] = fake.sent["job"]
    case["config_map"] = fake.sent["config_map"]
    return case


def argo_constants() -> dict[str, Any]:
    """The constants of `simrun.argo` and `simrun.service.argo_backend`."""
    from kubernetes.client.exceptions import ApiException

    failures = []
    for status, reason in ((400, "Bad Request"), (403, "Forbidden"), (500, None)):

        def refuse(*args: Any, status: int = status, reason: Any = reason, **kw: Any):
            raise ApiException(status=status, reason=reason)

        fake = _ArgoFake(
            ClusterConfig(registry="localhost:5000"),
            pods=[_log_pod("p", "a", None, "Running")],
        )
        fake.core.read_namespaced_pod_log = refuse
        (log,) = fake.logs(ARGO_WF, "a")
        failures.append({"status": status, "reason": reason, "text": log.text})
    names = [
        "QUEUE_LABEL",
        "PRIORITY_LABEL",
        "TOPOLOGY_ANNOTATION",
        "TOPOLOGY_LEVEL",
        "RESERVED_KEY",
        "RUN_LABEL",
        "GROUP_LABEL",
        "GPU_RESOURCE",
        "LABEL_MAX",
        "LABEL_HASH",
        "RETRY_LIMIT",
        "RETRY_EXIT_CODES",
        "RETRY_EXPRESSION",
        "GRACE_MARGIN_S",
        "WORKER_PARAMETERS",
        "ENTRYPOINT",
        "CONTAINER",
        "STORE_VOLUME",
        "SCRATCH_VOLUME",
    ]
    backend_names = [
        "GROUP",
        "VERSION",
        "PLURAL",
        "WORKFLOW_LABEL",
        "WATCH_TIMEOUT_S",
        "WATCH_RETRY_S",
        "NODE_ANNOTATION",
        "WORKER_LABEL",
        "OFF_WORKERS",
        "EXECUTOR_CPU",
        "EXECUTOR_MEMORY_GB",
        "GIB",
        "OOM_REASON",
        "EXECUTOR_CONTAINERS",
        "REGISTRY_AUTH_SECRET",
        "MAX_CONTEXT_BYTES",
        "BUILD_TIMEOUT_S",
        "BUILD_POLL_S",
        "BUILD_TTL_S",
        "LOG_LIMIT_BYTES",
        "MANIFEST_TYPES",
    ]
    constants: dict[str, Any] = {n: getattr(argo, n) for n in names}
    constants |= {n: getattr(argo_backend, n) for n in backend_names}
    constants["GROUP_TYPES"] = sorted(argo_backend.GROUP_TYPES)
    constants["FAILED_PHASES"] = sorted(argo_backend.FAILED_PHASES)
    constants["log_failures"] = failures
    return json.loads(json.dumps(constants))


# writing


# the floats, texts and datetimes the records are written with
RECORD_FLOATS = [
    0.0,
    -0.0,
    1.0,
    0.1,
    2.5,
    -1.5,
    1e-5,
    1.2345e-5,
    1e-6,
    1.234e-7,
    1e15,
    9990000000000000.0,
    1e16,
    1.2e16,
    1e21,
    1.5e300,
    5e-324,
    123456789.123,
    1 / 3,
    0.30000000000000004,
    9007199254740993.0,
    float("nan"),
    float("inf"),
]
RECORD_TEXTS = [
    "",
    "x",
    "é",
    "日本語",
    "😀",
    "a\nb",
    "tab\tcr\r",
    'quote"',
    "back\\slash",
    "\x00\x01\x1f\x7f",
    "\b\f",
    "  ",
    "</script>",
    "a/b",
]
_UTC = datetime.UTC
RECORD_DATETIMES = [
    datetime.datetime(2026, 11, 29, 12, 0, 0, tzinfo=_UTC),
    datetime.datetime(2026, 11, 29, 12, 0, 0, 123456, tzinfo=_UTC),
    datetime.datetime(2026, 11, 29, 12, 0, 0, 120, tzinfo=_UTC),
    datetime.datetime(
        2026, 2, 28, 23, 59, 59, 999999, datetime.timezone(datetime.timedelta(hours=2))
    ),
    datetime.datetime(
        2024, 2, 29, 1, 2, 3, tzinfo=datetime.timezone(-datetime.timedelta(minutes=330))
    ),
    datetime.datetime(1969, 12, 31, 23, 59, 59, 500000, tzinfo=_UTC),
    datetime.datetime(2026, 1, 2, 3, 4, 5),
]


def _record_settings(rng: random.Random) -> dict[str, Any]:
    """Settings of a task over the palette, the floats and the texts."""
    values = [*PALETTE, *RECORD_FLOATS, *RECORD_TEXTS, 2**63 - 1, -(2**63)]
    values += [{"nested": {"a": [1.5, {"b": None}], "é": "😀"}}, [[], [{}]]]
    settings: dict[str, Any] = {}
    for _ in range(rng.randint(0, 5)):
        key = rng.choice([*RECORD_TEXTS[1:], "n", "sleep_s", "options", "a b"])
        settings[key] = rng.choice(values)
    return settings


def _record_workflow(rng: random.Random) -> Workflow:
    tasks: list[dict[str, Any]] = []
    for i, task_id in enumerate(["a", "b-2", "c3"][: rng.randint(1, 3)]):
        task: dict[str, Any] = {
            "id": task_id,
            "type": rng.choice(["demo.squares", "command", "x.y"]),
        }
        if rng.random() < 0.8:
            task["settings"] = _record_settings(rng)
        if i and rng.random() < 0.7:
            task["inputs"] = {"x": f"{tasks[i - 1]['id']}.out", "é": "a.squares"}
        if rng.random() < 0.3:
            task["split"] = rng.choice(["fastest", "single-server"])
        if rng.random() < 0.4:
            task["resources"] = {
                k: v
                for k, v in {
                    "workers": rng.choice([None, 1, 8]),
                    "memory_per_worker_gb": rng.choice([None, 2, 0.75, 1e-6]),
                    "scratch_gb": rng.choice([None, 0, 10.5]),
                    "gpus": rng.choice([None, 0, 2]),
                }.items()
                if v is not None or rng.random() < 0.3
            }
        if rng.random() < 0.3:
            task["stage"] = ["x"]
        tasks.append(task)
    data: dict[str, Any] = {"name": rng.choice(RECORD_TEXTS[1:]), "tasks": tasks}
    if rng.random() < 0.3:
        data["split"] = "single-server"
    if rng.random() < 0.2:
        data["reserve"] = "srv-02"
    return Workflow(**data)


def _record_plan(rng: random.Random, task_id: str) -> dict[str, Any]:
    shape = PodShape(
        cores=rng.choice([1, 4, 40]),
        memory_gb=rng.choice([1, 21, 188]),
        processes=rng.choice([1, 40]),
        per_worker_gb=rng.choice([0.5, 0.75, 1e-6, 2.0, 1 / 3]),
        retry_memory_gb=rng.choice([2, 31]),
        retry_per_worker_gb=rng.choice([0.75, 1.125, 3.0]),
        scratch_gb=rng.choice([0.0, 10.5, 1e16]),
        gpus=rng.choice([0, 2]),
    )
    plan = TaskPlan(
        task_id,
        rng.choice([1, 8]),
        shape,
        "simrun-owner-base",
        "simrun-owner-extra",
        rng.choice([None, 4, 400]),
        coordinator_merges=rng.random() < 0.5,
    )
    return dataclasses.asdict(plan)


def _record_source(rng: random.Random) -> SourceProvenance:
    return SourceProvenance(
        name=rng.choice(["hctz", "sbmlsim", "é"]),
        branch=rng.choice([None, "develop", "feat/ü"]),
        commit="0123456789abcdef" * 2 + "01234567",
        dirty=rng.random() < 0.5,
        changed_files=rng.choice([[], ["M src/a.py"], [" M a b.py", "?? 日本.txt"]]),
        diff_sha256=rng.choice(["", "ab" * 32]),
        snapshot=rng.choice(["", "snapshots/hctz-0123"]),
        patch=rng.choice([None, "snapshots/hctz-0123.patch"]),
        path=rng.choice([None, "/home/user/git/hctz"]),
    )


def _random_record(rng: random.Random, i: int) -> RunRecord:
    workflow = _record_workflow(rng)
    ids = [t.id for t in workflow.tasks]
    state = rng.choice(list(RunState))
    finished = rng.choice(RECORD_DATETIMES) if state in TERMINAL else None
    return RunRecord(
        id=f"20261129-1200{i % 60:02d}-{i:06x}",
        submitted_by=rng.choice(["mk", "mk-bot", "é"]),
        owner=rng.choice(["mk", "alice"]),
        agent=rng.choice([None, "mk-bot", "😀"]),
        priority=rng.choice(list(Priority)),
        group=rng.choice([None, *RECORD_TEXTS]),
        workflow=workflow,
        sources=[_record_source(rng) for _ in range(rng.choice([0, 0, 1, 2]))],
        image=rng.choice([None, "localhost:5000/base:1"]),
        reserve=rng.choice([None, "srv-02"]),
        state=state,
        tasks={t: rng.choice(list(TaskState)) for t in ids},
        plans={t: _record_plan(rng, t) for t in ids if rng.random() < 0.8},
        backend_name=rng.choice([None, f"simrun-{i}"]),
        created=rng.choice(RECORD_DATETIMES),
        finished=finished,
        message=rng.choice([None, *RECORD_TEXTS]),
        built=rng.choice([None, *RECORD_DATETIMES]),
        oom_kills=rng.choice([{}, {"a-w1": [0]}, {"a-w1": [0, 2], "b-2": [1]}]),
        merge_pending=rng.choice(
            [{}, {"a": rng.choice(RECORD_DATETIMES)}, {"a": RECORD_DATETIMES[1]}]
        ),
        pending_release=rng.choice([None, "srv-02"]),
        pending_cancel=rng.random() < 0.3,
        pending_logs=rng.random() < 0.3,
        local_commands=rng.choice([None, "direct", "docker"]),
    )


def _record_case(
    name: str, record: RunRecord, text: str | None = None
) -> dict[str, Any]:
    """A record as pydantic writes it, its summaries and its row of the index.

    `input` is the text read (None: the written one), `record` what pydantic
    writes of it, `rust` what the Rust store writes of it when it differs: the
    fields pydantic does not know kept after the known ones.
    """
    written = record.model_dump_json(indent=2)
    rust = written
    if text is not None:
        # the Rust record keeps the fields it does not know, after the known ones
        raw = json.loads(text)
        data = record.model_dump(mode="json")
        data.update({k: v for k, v in raw.items() if k not in RunRecord.model_fields})
        for source, read in zip(data["sources"], raw.get("sources", []), strict=True):
            known = SourceProvenance.model_fields
            source.update({k: v for k, v in read.items() if k not in known})
        rust = pydantic_core.to_json(data, indent=2).decode()
    summary = RunSummary.of(record)
    # the files of a submission as the service writes them, of the record as read
    read = RunRecord.model_validate_json(written)
    sources = [source.model_dump(mode="json") for source in read.sources]
    return {
        "name": name,
        "input": text,
        "record": written,
        "rust": None if rust == written else rust,
        "summary": summary.model_dump_json(),
        "summary_indent": summary.model_dump_json(indent=2),
        "row": list(_row(record)),
        "provenance": json.dumps(sources, indent=2),
        "settings": {
            t.id: json.dumps(t.settings, indent=2) for t in read.workflow.tasks
        },
    }


def _irregular_records() -> Iterator[tuple[str, str]]:
    """Texts of records which pydantic reads but does not write so."""
    base = json.loads(
        RunRecord(
            id="20261129-120000-abcdef",
            submitted_by="mk",
            owner="mk",
            agent=None,
            priority=Priority.OWNER,
            group=None,
            workflow=Workflow(name="w", tasks=[{"id": "a", "type": "demo.squares"}]),
            sources=[],
            image=None,
            reserve=None,
            state=RunState.SUCCEEDED,
            tasks={"a": TaskState.DONE},
            plans={},
            backend_name="simrun-20261129-120000-abcdef",
            created=RECORD_DATETIMES[0],
            finished=RECORD_DATETIMES[1],
            message=None,
        ).model_dump_json()
    )

    def text(**change: Any) -> str:
        return json.dumps({**base, **change}, indent=2, ensure_ascii=False)

    for created in [
        "2026-11-29T12:00:00+00:00",
        "2026-11-29T12:00:00-00:00",
        "2026-11-29 12:00:00.5",
        "2026-11-29t12:00z",
        "2026-11-29T12:00:00.1234567Z",
        "2026-11-29T12:00:00,25+0130",
        "2026-11-29",
        "1700000000",
        1700000000,
        1700000000.25,
    ]:
        yield f"created {created!r}", text(created=created)
    defaults = {k: v for k, v in base.items() if k not in ("built", "oom_kills")}
    defaults = {k: v for k, v in defaults.items() if not k.startswith("pending_")}
    defaults.pop("merge_pending")
    defaults.pop("local_commands")
    yield "the fields with defaults left out", json.dumps(defaults, indent=2)
    workflow = {"name": "w", "tasks": [{"id": "a", "type": "demo.squares"}]}
    yield "a workflow without its defaults", text(workflow=workflow)
    resources = {"memory_per_worker_gb": 2, "scratch_gb": 0, "workers": 3}
    task = {"id": "a", "type": "demo.squares", "resources": resources}
    yield "an integer of a float field", text(workflow={"name": "w", "tasks": [task]})
    yield "compact", json.dumps(base, separators=(",", ":"))
    yield (
        "unknown fields",
        text(future={"a": [1, 2.5, "é"]}, zeta=None, alpha=1e-7),
    )
    source = {**_source("hctz"), "path": "/x", "extra": 1}
    yield "a source with an unknown field", text(sources=[source])


def records_cases() -> list[dict[str, Any]]:
    """Records over many field values, irregular texts, and the scenarios of the tests."""
    rng = random.Random(2912)
    cases = [_record_case(f"random {i}", _random_record(rng, i)) for i in range(200)]
    for name, text in _irregular_records():
        cases.append(_record_case(name, RunRecord.model_validate_json(text), text))
    cases.extend(_record_case(n, r) for n, r in _scenario_records())
    return cases


def _scenario_records() -> Iterator[tuple[str, RunRecord]]:
    """The records the service writes in the scenarios of its tests.

    The run ids and the times are replaced by fixed ones, so the goldens do not
    change from one run to the next.
    """
    from fastapi.testclient import TestClient

    from simrun.config import ClusterConfig
    from simrun.service.app import ServiceSettings, create_app
    from simrun.testing import TOKENS, FakeBackend

    command = {"image": "i", "args": ["true"], "cores": 1, "memory_gb": 1.0}
    two = {
        "name": "demo",
        "tasks": [
            _squares(),
            {"id": "cmd", "type": "command", "settings": command},
        ],
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tokens = root / "tokens.yaml"
        tokens.write_text(yaml.safe_dump(TOKENS))
        settings = ServiceSettings(
            store=root / "store",
            db=root / "db" / "resources.sqlite",
            tokens=tokens,
            owner="mk",
            cluster=ClusterConfig(registry="localhost:5000"),
            poll_s=3600.0,
            default_image="localhost:5000/base:1",
            web=None,
        )
        backend = FakeBackend()
        backend.store = settings.store
        with TestClient(create_app(settings, backend, ESTIMATE_TYPES)) as client:
            controller = client.app.state.controller  # ty: ignore[unresolved-attribute]
            seen: list[str] = []

            def submit(token: str = "t-mk", **body: Any) -> str:
                body = {"workflow": {"name": "demo", "tasks": [_squares()]}, **body}
                response = client.post(
                    "/runs",
                    json={"sources": [], **body},
                    headers={"Authorization": f"Bearer {token}"},
                )
                assert response.status_code == 201, response.text
                run_id = response.json()["id"]
                while controller.in_flight(run_id):
                    time.sleep(0.001)
                seen.append(run_id)
                return run_id

            def record(name: str, run_id: str) -> tuple[str, RunRecord]:
                text = (settings.store / "runs" / run_id / "run.json").read_text()
                for i, old in enumerate(seen):
                    text = text.replace(old, f"20261129-1300{i:02d}-c0ffee")
                found = RunRecord.model_validate_json(text)
                fixed = {
                    "created": RECORD_DATETIMES[1],
                    "finished": None if found.finished is None else RECORD_DATETIMES[0],
                    "built": None if found.built is None else RECORD_DATETIMES[2],
                    "merge_pending": dict.fromkeys(
                        found.merge_pending, RECORD_DATETIMES[3]
                    ),
                }
                return name, found.model_copy(update=fixed)

            run = submit()
            yield record("submitted", run)
            backend.start(f"simrun-{run}")
            controller.reconcile()
            yield record("running", run)
            backend.finish(f"simrun-{run}")
            controller.reconcile()
            yield record("succeeded", run)
            run = submit(token="t-mk-bot", group="g é", reserve="srv-02")
            backend.oom_kill(f"simrun-{run}", "squares-w1")
            backend.start(f"simrun-{run}")
            controller.reconcile()
            yield record("killed once, an agent's run in a group", run)
            backend.oom_kill(f"simrun-{run}", "squares-w1")
            controller.reconcile()
            yield record("killed twice", run)
            run = submit(workflow=two)
            backend.start(f"simrun-{run}")
            backend.fail_attempt(f"simrun-{run}", "cmd", exit_code=4)
            backend.fail(f"simrun-{run}", "cmd")
            controller.reconcile()
            yield record("a command failed", run)
            run = submit(workflow=two, split="single-server")
            controller.cancel(run)
            yield record("cancelled", run)
            run = submit(workflow={"name": "demo", "tasks": [_squares(n=400)]})
            backend.merges = False
            backend.finish(f"simrun-{run}")
            controller.reconcile()
            yield record("waits for the marker of its merge", run)
            backend.delete(f"simrun-{run}")
            backend.merges = True
            run = submit(
                workflow={
                    "name": "r",
                    "tasks": [{"id": "report", "type": "demo.report"}],
                }
            )
            backend.delete(f"simrun-{run}")
            controller.reconcile()
            yield record("gone", run)


# the output of the command line

CLI_DATA = ROOT / "crates" / "simrun-cli" / "tests" / "data"
# the widths of the consoles the outputs are written at
CLI_WIDTHS = (80, 120, 40)


def _cli_answers() -> dict[str, Any]:
    """Answers of the python service on the fake backend to the calls of the commands.

    The ids of the runs and the times are replaced by fixed ones, so the goldens
    do not change between runs of the script.
    """
    from fastapi.testclient import TestClient

    from simrun.service.app import ServiceSettings, create_app
    from simrun.testing import TOKENS, FakeBackend

    answers: dict[str, Any] = {}
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tokens = root / "tokens.yaml"
        tokens.write_text(yaml.safe_dump(TOKENS))
        settings = ServiceSettings(
            store=root / "store",
            db=root / "db" / "resources.sqlite",
            tokens=tokens,
            owner="mk",
            cluster=ClusterConfig(registry="localhost:5000"),
            poll_s=3600.0,
            default_image="localhost:5000/base:1",
            web=None,
        )
        backend = FakeBackend()
        backend.store = settings.store
        types = {SQUARES.name: SQUARES, COMMAND.name: COMMAND}
        with TestClient(create_app(settings, backend, types)) as client:

            def call(method: str, path: str, token: str = "t-mk", **kw: Any) -> Any:
                headers = {"Authorization": f"Bearer {token}"}
                response = client.request(method, path, headers=headers, **kw)
                assert response.status_code < 400, (path, response.text)
                return response.json()

            def submit(n: int, token: str = "t-mk", **kw: Any) -> str:
                workflow = {
                    "name": "demo",
                    "tasks": [
                        {"id": "squares", "type": "demo.squares", "settings": {"n": n}},
                        {
                            "id": "report-of-the-squares",
                            "type": "demo.squares",
                            "settings": {"n": 1},
                        },
                    ],
                }
                body = {"workflow": workflow, "sources": [], **kw}
                run_id = call("POST", "/runs", token, json=body)["id"]
                controller = client.app.state.controller  # ty: ignore[unresolved-attribute]
                while controller.in_flight(run_id):
                    time.sleep(0.01)
                return run_id

            first = submit(4)
            second = submit(10, "t-mk-bot", group="hctz-variants-of-the-pk-fit")
            third = submit(2, "t-alice", group="g")
            answers["submit"] = next(
                r for r in call("GET", "/runs") if r["id"] == second
            )
            answers["cancel"] = call("POST", f"/runs/{first}/cancel")
            answers["list"] = call("GET", "/runs")
            answers["list-one"] = call("GET", "/runs", params={"group": "g"})
            answers["list-none"] = call("GET", "/runs", params={"group": "none"})
            answers["wait"] = call("GET", f"/runs/{second}/wait", params={"timeout": 0})
            answers["wait-ended"] = call(
                "GET", f"/runs/{first}/wait", params={"timeout": 0}
            )
            for run in (first, second):
                answers[f"status-{len(answers)}"] = {
                    "record": call("GET", f"/runs/{run}"),
                    "progress": call("GET", f"/runs/{run}/progress"),
                }
            answers["compare"] = call(
                "POST", "/compare", json={"runs": [first, second, third]}
            )
            answers["usage"] = call("GET", "/usage")
            answers["cleanup-dry"] = call(
                "POST", "/cleanup", json={"older_than_days": 0, "dry_run": True}
            )
            answers["estimate"] = call(
                "POST",
                "/estimate",
                json={
                    "workflow": {
                        "name": "demo",
                        "tasks": [
                            {
                                "id": "squares",
                                "type": "demo.squares",
                                "settings": {"n": 40},
                            },
                            {"id": "one", "type": "demo.squares", "settings": {"n": 1}},
                            {
                                "id": "cmd",
                                "type": "command",
                                "settings": {
                                    "image": "x:1",
                                    "args": ["true"],
                                    "cores": 2,
                                    "memory_gb": 2.5,
                                },
                            },
                        ],
                    },
                    "sources": [],
                },
            )
            out = settings.store / "runs" / second / "tasks" / "squares" / "out"
            (out / "squares").mkdir(parents=True)
            (out / "summary.json").write_text("{}")
            (out / "squares" / "0.json").write_text('{"i": 0}')
            answers["outputs"] = {
                "run": second,
                "task": "squares",
                "files": call("GET", f"/runs/{second}/outputs/squares"),
            }
            answers["cleanup"] = call("POST", "/cleanup", json={"older_than_days": 0})
        text = json.dumps(answers)
        for i, run in enumerate((first, second, third)):
            text = text.replace(run, f"20261129-12000{i}-abcde{i}")
        text = re.sub(
            r'"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z"',
            '"2026-11-29T12:00:00.123456Z"',
            text,
        )
    answers = json.loads(text)
    # the runs of one second in the order of their ids, not of their random part
    for key in ("list", "list-one"):
        answers[key].sort(key=lambda r: r["id"])
    for key in ("groups", "runs"):
        answers["usage"][key] = dict(sorted(answers["usage"][key].items()))
    # a message of a run which wraps, and one of another language
    answers["wait-ended"]["message"] = (
        "task squares failed: the pod squares-w0 was killed for its memory twice, "
        "the third attempt asks for 12 GiB; zu wenig Speicher \u00e4\u00f6\u00fc"
    )
    answers["usage"]["groups"][
        "a-very-long-group-of-runs-which-wraps-in-its-column"
    ] = 3 * 2**30
    status = next(v for k, v in answers.items() if k.startswith("status-"))
    status["progress"]["squares"]["counts"] = {
        "pending": 6,
        "claimed": 1,
        "done": 3,
        "total": 10,
    }
    status["progress"]["squares"]["last"] = {"unit": 2, "time": 1.5}
    return answers


def _cli_output(name: str, answer: Any, width: int, as_json: bool) -> str:
    """What the python command line prints for an answer of the service."""
    import contextlib

    from rich.console import Console

    import simrun.cli as cli
    from simrun.service.app import (
        CleanupResult,
        OutputFile,
        TaskEstimate,
        TaskProgress,
        Usage,
    )
    from simrun.service.compare import CompareTable

    command = name.split("-")[0]

    class Fake:
        def list_runs(self, *args: Any) -> Any:
            return [RunSummary.model_validate(r) for r in answer]

        def wait(self, *args: Any) -> Any:
            return RunSummary.model_validate(answer)

        def cancel(self, *args: Any) -> Any:
            return RunSummary.model_validate(answer)

        def status(self, *args: Any) -> Any:
            return RunRecord.model_validate(answer["record"])

        def progress(self, *args: Any) -> Any:
            return {
                k: TaskProgress.model_validate(v) for k, v in answer["progress"].items()
            }

        def compare(self, *args: Any) -> Any:
            return CompareTable.model_validate(answer)

        def usage(self) -> Any:
            return Usage.model_validate(answer)

        def cleanup(self, *args: Any) -> Any:
            return CleanupResult.model_validate(answer)

        def estimate(self, *args: Any) -> Any:
            return {k: TaskEstimate.model_validate(v) for k, v in answer.items()}

        def outputs(self, *args: Any) -> Any:
            return [OutputFile.model_validate(f) for f in answer["files"]]

        def submit(self, *args: Any) -> Any:
            return RunSummary.model_validate(answer)

    buffer = io.StringIO()
    with (
        unittest.mock.patch.object(cli, "_client", lambda *a, **k: Fake()),
        unittest.mock.patch.object(cli, "console", Console(file=buffer, width=width)),
        contextlib.redirect_stdout(buffer),
    ):
        try:
            if command == "list":
                cli.list_(None, None, None, None, False, as_json)
            elif command in ("wait", "cancel", "status", "compare"):
                function = getattr(cli, command)
                arg = ["x"] if command == "compare" else "x"
                if command == "wait":
                    function(arg, None, False, as_json)
                else:
                    function(arg, False, as_json)
            elif command == "usage":
                cli.usage(False, as_json)
            elif command == "cleanup":
                cli.cleanup(30, None, False, False, False, as_json)
            elif command == "estimate":
                cli.estimate(Path("wf.yaml"), None, False, None, False, as_json)
            elif command == "outputs":
                cli.outputs(answer["run"], answer["task"], None, False, as_json)
            elif command == "submit":
                cli.submit(
                    Path("wf.yaml"),
                    None,
                    None,
                    False,
                    None,
                    False,
                    False,
                    False,
                    False,
                    None,
                    as_json,
                )
            else:
                raise AssertionError(command)
        except cli.typer.Exit:
            pass  # the exit code of `wait`, checked by the tests of the commands
    return buffer.getvalue()


def cli_output_cases() -> dict[str, Any]:
    """The answers of the service and what the commands print for them."""
    answers = _cli_answers()
    cases = []
    for name, answer in answers.items():
        for as_json in (False, True):
            for width in CLI_WIDTHS if not as_json else (80,):
                cases.append(
                    {
                        "name": name,
                        "width": width,
                        "json": as_json,
                        "stdout": _cli_output(name, answer, width, as_json),
                    }
                )
    return {"answers": answers, "cases": cases}


# the MCP server

MCP_DATA = ROOT / "crates" / "simrun-mcp" / "data"


def mcp_tools() -> list[Any]:
    """The tools of the MCP server as FastMCP lists them on stdio (`tools/list`).

    The Rust server lists the same tools, embedded from this golden.
    """
    import subprocess

    env = {**os.environ, "SIMRUN_URL": "http://127.0.0.1:9", "SIMRUN_TOKEN": "t"}
    requests = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "rust_parity", "version": "0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    server = subprocess.Popen(
        [sys.executable, "-c", "from simrun.mcp import main; main()"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=env,
    )
    assert server.stdin is not None and server.stdout is not None
    try:
        for request in requests:
            server.stdin.write(json.dumps(request) + "\n")
        server.stdin.flush()
        # the input stays open until the answer: the server ends at its end
        for line in server.stdout:
            answer = json.loads(line)
            if answer.get("id") == 2:
                return answer["result"]["tools"]
        raise AssertionError("the MCP server ended without listing its tools")
    finally:
        server.stdin.close()
        server.wait(60)


def outputs(sbmlsim: dict[str, TaskType] | None) -> dict[Path, str]:
    """Every file of the goldens and the embedded data, by its path."""
    files: dict[Path, str] = {}

    def put(path: Path, data: Any, indent: int | None = None) -> None:
        if indent is None and isinstance(data, list):
            # a case per line: compact and a readable diff
            lines = (json.dumps(item, ensure_ascii=False) for item in data)
            files[path] = "[\n" + ",\n".join(lines) + "\n]\n"
            return
        if (
            indent is None
            and isinstance(data, dict)
            and isinstance(data.get("cases"), list)
        ):
            head = json.dumps(
                {k: v for k, v in data.items() if k != "cases"}, ensure_ascii=False
            )
            lines = (json.dumps(item, ensure_ascii=False) for item in data["cases"])
            files[path] = head[:-1] + ', "cases": [\n' + ",\n".join(lines) + "\n]}\n"
            return
        files[path] = json.dumps(data, indent=indent, ensure_ascii=False) + "\n"

    put(
        CORE / "schemas" / "workflow.schema.json",
        Workflow.model_json_schema(),
        indent=2,
    )
    for task_type in BUILTIN.values():
        put(
            CORE / "manifests" / f"{task_type.name}.json",
            manifest_of(task_type),
            indent=2,
        )
    put(PARITY / "yaml.json", yaml_cases())
    for registry, cases in workflow_cases(BUILTIN, sbmlsim).items():
        put(PARITY / f"workflows-{registry}.json", cases)
    types = BUILTIN | (sbmlsim or {})
    for task_type in types.values():
        put(PARITY / "settings" / f"{task_type.name}.json", settings_cases(task_type))
    put(PARITY / "planner.json", planner_cases())
    put(PARITY / "workflow-yaml.json", workflow_yaml_cases())
    put(PARITY / "resources.json", resources_cases())
    put(PARITY / "admission.json", admission_cases())
    put(PARITY / "estimate.json", estimate_cases())
    put(PARITY / "ledger.json", ledger_cases())
    put(PARITY / "records.json", records_cases())
    put(PARITY / "podspec.json", podspec_cases())
    put(PARITY / "cwl.json", cwl_cases())
    put(PARITY / "environment.json", environment_cases(), indent=1)
    put(LOCAL_DATA / "squares.json", local_backend_squares(), indent=2)
    put(ARGO_DATA / "constants.json", argo_constants(), indent=2)
    put(ARGO_DATA / "workflows.json", argo_workflow_cases())
    put(ARGO_DATA / "labels.json", argo_label_cases())
    put(ARGO_DATA / "status.json", argo_status_cases())
    put(ARGO_DATA / "requests.json", argo_request_cases())
    put(ARGO_DATA / "nodes.json", argo_node_cases())
    put(ARGO_DATA / "cluster-nodes.json", argo_cluster_cases())
    put(ARGO_DATA / "placements.json", argo_placement_cases())
    put(ARGO_DATA / "logs.json", argo_log_cases())
    put(ARGO_DATA / "reservations.json", argo_reservation_cases())
    put(ARGO_DATA / "images.json", argo_image_cases())
    views = {
        name: TaskTypeView.of(t).model_dump(mode="json") for name, t in BUILTIN.items()
    }
    put(PARITY / "views-builtin.json", views)
    put(CLI_DATA / "output.json", cli_output_cases())
    put(MCP_DATA / "tools.json", mcp_tools(), indent=2)
    put(SERVICE / "data" / "bodies.json", body_schemas(), indent=2)
    # the pins of the build backends of the environments, embedded by the service
    files[SERVICE / "data" / "build_constraints.txt"] = BUILD_CONSTRAINTS.read_text()
    if sbmlsim is not None:
        for name, task_type in sbmlsim.items():
            put(
                SBMLSIM_MANIFESTS / f"{name}.json",
                sbmlsim_manifest(task_type),
                indent=2,
            )
        views = {
            name: TaskTypeView.of(t).model_dump(mode="json")
            for name, t in sbmlsim.items()
        }
        put(PARITY / "views-sbmlsim.json", views)
    return files


def _without(schema: Any, ref: str) -> Any:
    """A schema whose references to `ref` accept anything and without formats."""
    if isinstance(schema, dict):
        if schema.get("$ref") == ref:
            return {}
        return {
            k: _without(v, ref)
            for k, v in schema.items()
            if not (k == "format" and v == "date-time")
        }
    if isinstance(schema, list):
        return [_without(item, ref) for item in schema]
    return schema


def body_schemas() -> dict[str, Any]:
    """The JSON Schemas of the bodies of the routes of the service, by model.

    The Rust service (`crates/simrun-service`) validates a body with them as
    FastAPI validates it, the fields in the order of the model; a workflow is
    validated by the core (`Workflow::from_value`), so a reference to it accepts
    anything here, and a datetime is a string the service parses.
    """
    from simrun.service.app import (
        CleanupRequest,
        CompareRequest,
        EstimateContextRequest,
        SubmitRequest,
    )
    from simrun.service.edits import EditResult, EditState, OpenEdit, RunBody, SaveBody
    from simrun.store import RunRecord

    models: list[type[BaseModel]] = [
        SubmitRequest,
        EstimateContextRequest,
        CleanupRequest,
        CompareRequest,
        OpenEdit,
        EditState,
        SaveBody,
        RunBody,
        EditResult,
        RunRecord,  # the run.json of `POST /runs/import`
    ]
    schemas: dict[str, Any] = {}
    for model in models:
        schema = _without(model.model_json_schema(), "#/$defs/Workflow")
        defs = schema.get("$defs", {})
        for name in ("Workflow", "TaskSpec", "ResourceOverride"):
            defs.pop(name, None)
        if not defs:
            schema.pop("$defs", None)
        schemas[model.__name__] = schema
    return schemas


def stale(files: dict[Path, str]) -> list[Path]:
    """The files whose content differs from what is written."""
    return [p for p, text in files.items() if not p.exists() or p.read_text() != text]


def main() -> None:
    """Write the goldens, or compare them with `--check`."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="compare, do not write")
    args = parser.parse_args()
    sbmlsim = _sbmlsim_types()
    files = outputs(sbmlsim)
    if args.check:
        differ = stale(files)
        for path in differ:
            print(f"out of date: {path.relative_to(ROOT)}")
        sys.exit(1 if differ else 0)
    for path, text in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    print(f"wrote {len(files)} files{'' if sbmlsim else ', without sbmlsim'}")


if __name__ == "__main__":
    main()
