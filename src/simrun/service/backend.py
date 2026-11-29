"""The backend the service runs workflows on: Argo Workflows, or a fake in tests."""

from collections.abc import Callable
from pathlib import Path
from typing import Literal, Protocol

from pydantic import BaseModel, Field

from simrun.config import ClusterConfig
from simrun.planner import Node, TaskPlan
from simrun.plugins import TaskType
from simrun.store import RunRecord

# phases of an Argo workflow or node which do not change any more
FINAL_PHASES = frozenset({"Succeeded", "Failed", "Error"})
# the phase of a task node whose pod was evicted (or lost) and waits for its retry
PREEMPTED_PHASE = "Preempted"
# the phase of a task node whose pod failed of itself (no kill for memory, no
# eviction) and waits for its retry
RETRYING_PHASE = "Retrying"

BackendKind = Literal["local", "cluster"]
"""Where a backend runs the runs: on this machine, or on the servers of a cluster."""


class FailedAttempt(BaseModel):
    """An attempt of a pod which failed.

    Attributes:
        attempt: The number of the attempt, from 0, as the pod has it in
            `SIMRUN_ATTEMPT` (Argo's `{{retries}}`) and in the name of its report.
        exit_code: The exit code of its main container, None without one (e.g. a
            pod deleted by an eviction of Kueue).
        oom_killed: Whether the main container was killed by the out of memory
            killer (the reason `OOMKilled`); an exit 137 alone is no evidence of it.
    """

    attempt: int
    exit_code: int | None = None
    oom_killed: bool = False


class PodLog(BaseModel):
    """The log of the main container of one pod (one attempt) of a task.

    Attributes:
        node: The node of the pod in the workflow, e.g. `squares-w0(1)`.
        pod: The name of the pod.
        text: The log.
        done: Whether the pod has terminated, so its log is complete.
    """

    node: str
    pod: str
    text: str
    done: bool = True


class Placement(BaseModel):
    """A pod of a run which has not terminated, with its node and requests.

    Attributes:
        workflow: The backend name of the run.
        dag_task: The DAG task of the pod: `<task>-w0`, `<task>-extra`,
            `<task>-merge` or `<task>`.
        pod: Name of the pod.
        node: The node the pod is bound to, `None` while it is not.
        phase: The phase of the pod.
        cores: The cores the pod requests.
        memory_gb: The GiB of memory the pod requests.
        worker: The worker id of the pod (`SIMRUN_WORKER`, the id of its ledger claims
            and report names), `None` for a pod without one, e.g. a merge.
        attempt: The attempt of the pod (`SIMRUN_ATTEMPT`, the number of its
            retries, the attempt of its report name), `None` when unknown.
    """

    workflow: str
    dag_task: str
    pod: str
    node: str | None
    phase: str
    cores: float
    memory_gb: float
    worker: str | None = None
    attempt: int | None = None


class BackendStatus(BaseModel):
    """The state of a workflow in the backend.

    The service, not the backend, decides the state of a run from it (see
    `simrun.service.controller`).

    Attributes:
        phase: Phase of the workflow, e.g. `Pending`, `Running`, `Succeeded`.
        tasks: Phase of every node of the DAG by its name: `<task>-w0`,
            `<task>-extra(<i>:<item>)` and `<task>-merge` of a split task, `<task>` of
            an unsplit one; a node not yet created is missing. A node whose pod was
            evicted and whose retry waits is `Preempted` (`PREEMPTED_PHASE`), one
            whose pod failed otherwise `Retrying` (`RETRYING_PHASE`).
        failed: The attempts of pods which failed, in the order of their number: per
            worker id (`<task>-w<i>`), per task id of an unsplit task and per
            `<task>-merge` of a merge.
    """

    phase: str
    tasks: dict[str, str]
    failed: dict[str, list[FailedAttempt]] = Field(default_factory=dict)


class Backend(Protocol):
    """What the service needs of a cluster."""

    name: str
    """The name of the backend, e.g. `local` or `argo` (`GET /backends`)."""

    kind: BackendKind
    """Where the backend runs the runs: `local` on this machine, `cluster` on the
    servers of a cluster; the web app offers them beside its own, the browser."""

    runs_images: bool
    """Whether the runs of the backend are containers: the service resolves the
    environment of a run and builds its image. False: it keeps the image of the record."""

    extra_workers: bool
    """Whether a split task may run as several pods, its coordinator and extra
    workers. False: the service plans one pod per split task, e.g. on one machine."""

    def submit(
        self,
        record: RunRecord,
        plans: dict[str, TaskPlan],
        types: dict[str, TaskType],
        cluster: ClusterConfig,
    ) -> str:
        """Submit a run and return the name of its workflow.

        Args:
            record: The run, with its image set when the backend `runs_images`.
            plans: The plan of every task by id.
            types: The task types by name.
            cluster: The configuration of the cluster.

        Returns:
            The name of the workflow of the run (`argo.workflow_name`).

        Raises:
            ValueError: The run cannot be submitted (e.g. a task has no image); the
                message is the one of the failed run.
        """
        ...

    def subscribe(self, callback: Callable[[], None]) -> None:
        """Register a callback the backend calls when the status of a run changed.

        The service registers the wake of its controller, so a backend which knows
        of a change makes it reconcile at once.
        """
        ...

    def status(self, name: str) -> BackendStatus:
        """The status of a workflow.

        Raises:
            KeyError: The workflow does not exist (any more).
        """
        ...

    def cancel(self, name: str) -> None:
        """Terminate a workflow and its pods."""
        ...

    def stop(self, name: str) -> None:
        """Stop a workflow whose run is decided: pods still pending are removed."""
        ...

    def logs(
        self, name: str, task_id: str, tail_lines: int | None = None
    ) -> list[PodLog]:
        """The logs of the pods of a task of a workflow, oldest first.

        Every attempt whose pod still exists; `tail_lines` limits each log to its
        last lines.
        """
        ...

    def nodes(self) -> list[Node]:
        """The nodes of the cluster."""
        ...

    def placements(self) -> list[Placement]:
        """The pods of the runs which have not terminated, with nodes and requests."""
        ...

    def reserve(self, node: str, run_id: str) -> None:
        """Reserve a node for a run.

        The node gets the taint `simrun/reserved=<run id>:NoExecute` and the label
        `simrun/reserved=<run id>`.
        """
        ...

    def unreserve(self, node: str, run_id: str) -> None:
        """Remove the taint and the label of the reservation of a run.

        A node reserved by another run (or by none) is left as it is, so a late
        release never removes the reservation of a later run.

        Raises:
            KeyError: The node does not exist.
        """
        ...

    def build_image(self, context: Path, ref: str) -> None:
        """Build the image of a build context and push it as `ref`."""
        ...

    def has_image(self, ref: str) -> bool:
        """Whether the registry has the image `ref`."""
        ...
