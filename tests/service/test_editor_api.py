import yaml

from simrun.demo import SQUARES
from simrun.resources import ResourceStore, resource_key
from simrun.worker import WorkerReport
from simrun.workflow import Workflow


def test_task_types(service):
    response = service.get("/task-types")
    assert response.status_code == 200
    listed = response.json()
    names = [t["name"] for t in listed]
    assert names == sorted(names)
    assert {"demo.report", "demo.squares"} <= set(names)
    squares = next(t for t in listed if t["name"] == "demo.squares")
    assert squares["splittable"] is True
    titles = {
        k: v["title"] for k, v in squares["settings_schema"]["properties"].items()
    }
    assert titles == {
        "n": "Units",
        "sleep_s": "Sleep per unit (s)",
        "fail_at": "Fail at unit",
        "memory_mb": "Memory per unit (MB)",
    }
    assert squares["outputs"] == ["squares"]
    types = service.client.app.state.service.types
    hint = types["demo.squares"].hint
    assert squares["hint"]["memory_per_worker_gb"] == hint.memory_per_worker_gb
    assert squares["description"] == "Squares of numbers, split over servers"


def test_builtin_types_describe_themselves():
    from simrun.demo import SQUARES
    from simrun.plugins import TaskType
    from simrun.plugins_builtin import COMMAND

    assert COMMAND.description == "A command in an image of its own"
    assert SQUARES.description == "Squares of numbers, split over servers"
    assert TaskType(name="x", settings=COMMAND.settings).description == ""


def test_the_manifests_of_the_task_types(service):
    manifests = service.get("/task-types/manifests").json()
    names = [m["name"] for m in manifests]
    assert names == [t["name"] for t in service.get("/task-types").json()]
    squares = manifests[names.index("demo.squares")]
    assert squares["format"] == "simrun.task-type/1"
    kinds = [i["kind"] for i in squares["implementations"]]
    assert kinds == ["native", "python"]
    python = squares["implementations"][kinds.index("python")]
    assert python["count_units"] == {"setting": "n"}
    assert service.client.get("/task-types/manifests").status_code == 401


def test_the_context_of_an_estimate(service):
    report = WorkerReport(
        worker="squares-w0",
        node="srv-02",
        processes=4,
        units_done=[0, 1],
        seconds=2.0,
        unit_seconds=3.0,
        peak_memory_bytes=int(2.5 * 2**30),
    )
    resources = ResourceStore(service.settings.db)
    resources.record(resource_key(SQUARES, {"n": 2}, "model"), report, base_gb=0.5)
    resources.record(resource_key(SQUARES, {"n": 2}, "other"), report, base_gb=0.5)
    service.backend.reserve("srv-04", "someone")
    source = {
        "name": "model",
        "branch": "develop",
        "commit": "0" * 40,
        "dirty": False,
        "changed_files": [],
        "diff_sha256": "",
        "snapshot": "",
        "patch": None,
    }
    # the pods of the fake backend need the code: refused as at a submission
    refused = service.post("/estimate/context", {"sources": [source]})
    assert refused.status_code == 422
    assert "has no snapshot" in refused.json()["detail"]
    service.backend.runs_images = False
    context = service.post("/estimate/context", {"sources": [source]}).json()
    assert context["priority"] == "owner"
    assert context["model"] == "model"
    assert context["extra_workers"] is True
    assert context["pod_start_s"] == service.settings.cluster.pod_start_s
    assert len(context["nodes"]) == 12
    assert {n["name"]: n["reserved_by"] for n in context["nodes"]}[
        "srv-04"
    ] == "someone"
    assert context["observations"] == [
        {
            "task_type": "demo.squares",
            "variant": "0.0",
            "observations": [
                {
                    "per_worker_gb": 0.5,
                    "seconds_per_unit": 1.5,
                    "oom": False,
                    "run": "",
                }
            ],
        }
    ]
    agent = service.post("/estimate/context", {}, token="t-alice-bot").json()
    assert (agent["priority"], agent["model"], agent["observations"]) == (
        "agent",
        "",
        [],
    )


def test_workflow_yaml_route(service):
    response = service.post("/workflows/yaml", service.workflow())
    assert response.status_code == 200
    assert response.headers["content-type"].startswith("text/plain")
    loaded = Workflow.model_validate(yaml.safe_load(response.text))
    assert loaded == Workflow.model_validate(service.workflow())
    bad = {"name": "x", "tasks": [{"id": "Bad", "type": "t"}]}
    assert service.post("/workflows/yaml", bad).status_code == 422


def test_settings_errors_are_one_message_per_field():
    from simrun.demo import SQUARES
    from simrun.service.app import validate_workflow

    workflow = Workflow.model_validate(
        {
            "name": "w",
            "tasks": [
                {"id": "squares-2", "type": "demo.squares", "settings": {}},
                {
                    "id": "b",
                    "type": "demo.squares",
                    "settings": {"n": "x", "sleep_s": "y"},
                },
            ],
        }
    )
    errors = validate_workflow(workflow, {SQUARES.name: SQUARES})
    assert errors == [
        "task 'squares-2': n: Field required",
        "task 'b': n: Input should be a valid integer, unable to parse string as an integer",
        "task 'b': sleep_s: Input should be a valid number, unable to parse string as a number",
    ]
