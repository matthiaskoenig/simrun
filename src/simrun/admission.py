"""The admission of the waiting tasks of one machine: the cores and memory of each.

The plan of a task is the most it can use (the processes its units and the memory
of the machine allow); the local backend admits the tasks which wait with a share of
what the running ones leave. The waiting tasks are admitted in their order with their
fewest cores until one does not fit, so a large task is not passed by smaller ones
forever; the cores left are then given one by one to the admitted task whose work
would end last (`work_s / cores`), so independent tasks run side by side and the
longest one gets the most cores. A task whose work is not learned counts as the
largest learned work of the waiting tasks, so it is not starved, and the tasks
without learned work share equally. `simrun_core::admission` is the same in Rust,
which the parity tests check.
"""

from collections.abc import Sequence
from dataclasses import dataclass

from simrun.planner import whole_gib

MIN_WORK_S = 1.0
"""The least work a task counts with, in CPU seconds: a task of no measurable work
(a resumed run) still shares the cores with the others."""


@dataclass(frozen=True)
class Candidate:
    """A task which waits for its cores.

    Attributes:
        min_cores: The fewest cores it runs with; its cores for a task of fixed
            cores.
        max_cores: The most cores it can use, the processes of its plan.
        memory_base_gb: Its memory besides its processes in GiB.
        per_worker_gb: The memory of one of its processes in GiB, 0 for a task
            whose memory does not grow with its cores.
        work_s: The CPU seconds of its work as learned, None when unknown.
    """

    min_cores: int
    max_cores: int
    memory_base_gb: float
    per_worker_gb: float
    work_s: float | None = None

    def memory_gb(self, cores: int) -> int:
        """Its memory with a number of cores, whole GiB as a pod requests it."""
        return whole_gib(self.memory_base_gb + self.per_worker_gb * cores)


@dataclass(frozen=True)
class Grant:
    """What an admitted task gets.

    Attributes:
        cores: Its cores, the processes it runs.
        memory_gb: Its memory in whole GiB.
    """

    cores: int
    memory_gb: int


def admit(
    free_cores: int,
    free_memory_gb: float,
    idle: bool,
    candidates: Sequence[Candidate],
) -> list[Grant]:
    """The grants of the tasks admitted now, for the first candidates.

    Args:
        free_cores: The cores no task holds.
        free_memory_gb: The memory no task holds in GiB.
        idle: No task holds cores: the first candidate is then admitted even when
            its memory is more than the free memory, the whole machine is its.
        candidates: The waiting tasks in the order of their admission.

    Returns:
        A grant for each of the first candidates admitted now.
    """
    cores_left = free_cores
    memory_left = free_memory_gb
    grants: list[Grant] = []
    for candidate in candidates:
        cores = max(candidate.min_cores, 1)
        memory = candidate.memory_gb(cores)
        alone = idle and not grants
        if cores > cores_left or (memory > memory_left and not alone):
            break
        cores_left -= cores
        memory_left -= memory
        grants.append(Grant(cores, memory))
    admitted = candidates[: len(grants)]
    learned = [c.work_s for c in admitted if c.work_s is not None]
    known = max(learned) if learned else None
    work = [
        max(
            c.work_s
            if c.work_s is not None
            else (known if known is not None else MIN_WORK_S),
            MIN_WORK_S,
        )
        for c in admitted
    ]
    while cores_left > 0:
        best: tuple[int, float] | None = None
        for i, (grant, candidate) in enumerate(zip(grants, admitted, strict=True)):
            if grant.cores >= candidate.max_cores:
                continue
            more = candidate.memory_gb(grant.cores + 1) - grant.memory_gb
            if more > memory_left:
                continue
            end = work[i] / grant.cores
            if best is None or end > best[1]:
                best = (i, end)
        if best is None:
            break
        i = best[0]
        memory = admitted[i].memory_gb(grants[i].cores + 1)
        memory_left -= memory - grants[i].memory_gb
        grants[i] = Grant(grants[i].cores + 1, memory)
        cores_left -= 1
    return grants
