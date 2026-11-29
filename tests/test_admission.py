"""The admission of the waiting tasks of a machine; the goldens of
`scripts/rust_parity.py` hold the same cases for `simrun_core::admission`."""

from simrun.admission import Candidate, Grant, admit


def _task(low: int, high: int, work: float | None = None) -> Candidate:
    return Candidate(low, high, memory_base_gb=0.5, per_worker_gb=0.5, work_s=work)


def _cores(grants: list[Grant]) -> list[int]:
    return [g.cores for g in grants]


def test_a_task_alone_gets_what_it_can_use():
    assert _cores(admit(20, 64.0, True, [_task(1, 20)])) == [20]
    assert _cores(admit(20, 64.0, True, [_task(1, 6)])) == [6]


def test_tasks_without_learned_work_share_equally():
    assert _cores(admit(20, 64.0, True, [_task(1, 20)] * 3)) == [7, 7, 6]


def test_the_longest_work_gets_the_most_cores():
    # the analyses of hctz: factory, simulate, uncertainty, report, credibility
    tasks = [
        _task(1, 1, 6.0),
        _task(1, 20, 8.6),
        _task(1, 20, 121.0),
        _task(1, 1, 17.0),
        _task(1, 20, 18.5),
    ]
    assert _cores(admit(20, 64.0, True, tasks)) == [1, 1, 14, 1, 3]


def test_unknown_work_counts_as_the_largest_learned():
    assert _cores(admit(10, 64.0, True, [_task(1, 20, 10.0), _task(1, 20)])) == [5, 5]


def test_the_first_task_which_does_not_fit_stops_the_admission():
    fixed = [_task(2, 2), _task(3, 3), _task(1, 1)]
    assert _cores(admit(4, 64.0, False, fixed)) == [2]
    assert admit(0, 64.0, False, [_task(1, 4)]) == []


def test_memory_limits_the_cores_and_the_admission():
    # 0.5 + 0.5 per core: 2 GiB hold 3 cores
    assert admit(8, 2.0, False, [_task(1, 8)])[0].cores == 3
    big = Candidate(1, 8, memory_base_gb=0.5, per_worker_gb=8.0)
    assert admit(8, 4.0, False, [big]) == []
    # alone on the machine it starts anyway, with its fewest cores
    assert admit(8, 4.0, True, [big]) == [Grant(cores=1, memory_gb=9)]
