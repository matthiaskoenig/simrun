"""The configuration of the tests."""

import os

import pytest


def pytest_xdist_auto_num_workers(config: pytest.Config) -> int | None:
    """One worker for the tests on the k3d cluster, which share its nodes."""
    return 1 if os.environ.get("SIMRUN_K3D") == "1" else None
