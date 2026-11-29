"""The cluster of the integration tests: k3d with Kueue, Argo Workflows and BuildKit.

Run with `SIMRUN_K3D=1 uv run pytest -m cluster tests/cluster`. The session creates
the k3d cluster `simrun-test` (one server with the infrastructure, three agents of
6 GiB labelled `simrun/worker=true`) with the registry `k3d-simrun-registry:5000`
(`localhost:5000` from the host), applies `deploy/k3d`, builds the image of the runs
(simrun with the demo plugin, `Dockerfile`) and pushes it, and mirrors the base image
of the images of environments into the registry. Every test starts the service in
its process with an `ArgoBackend` and a database of its own; the store is
`.tools/k3d/store`, mounted into every node. After a test its workflows are deleted
and the reservations removed; after the session the cluster and the registry are
deleted unless `SIMRUN_K3D_KEEP=1`, and a kept cluster is used again.

k3d and kubectl are downloaded into `.tools/bin` (pinned versions); the KUBECONFIG
of the cluster is `.tools/kubeconfig`, so no context of the user is touched.
"""

import os
import socket
import subprocess
import sys
import time
import zipfile
from collections.abc import Callable, Generator, Iterator
from contextlib import AbstractContextManager, contextmanager
from pathlib import Path
from typing import Any

import httpx
import pytest
import yaml
from fastapi.testclient import TestClient
from k3d_cluster import (
    KUBECONFIG,
    REGISTRY,
    REGISTRY_HOST,
    STORE,
    Cluster,
    Service,
    apply_manifests,
    build_image,
    check_disk,
    create_cluster,
    delete_cluster,
    download_tools,
    enabled,
    mirror_uv_image,
    rust_service,
)
from kubernetes import config as kube_config

from simrun import worker
from simrun.config import ClusterConfig
from simrun.plugins import ENTRY_POINT_GROUP, TaskType
from simrun.service.app import ServiceSettings, create_app
from simrun.service.argo_backend import ArgoBackend
from simrun.testing import TOKENS


@pytest.fixture(scope="session")
def cluster() -> Iterator[Cluster]:
    """The k3d cluster, created for the session unless it is kept from before."""
    if not enabled():
        pytest.skip("the cluster tests run with SIMRUN_K3D=1")
    download_tools()
    check_disk()
    try:
        # inside: a creation which fails half way leaves nothing behind
        create_cluster()
        apply_manifests()
        image, wheel, bin_wheel = build_image()
        mirror_uv_image()
        api = kube_config.new_client_from_config(config_file=str(KUBECONFIG))
        config = ClusterConfig(
            registry=REGISTRY,
            registry_url=f"http://{REGISTRY_HOST}",
            ttl_after_finished_s=600,
        )
        yield Cluster(api, image, wheel, bin_wheel, config)
    finally:
        if os.environ.get("SIMRUN_K3D_KEEP") != "1":
            delete_cluster()


@pytest.fixture
def service_factory(
    cluster: Cluster, tmp_path: Path
) -> Callable[..., AbstractContextManager[Service]]:
    """Start the service: `types=` the task types (of the entry points by default),
    other keywords are settings; a database of its own, on the cluster of the session.
    """

    @contextmanager
    def factory(
        types: dict[str, TaskType] | None = None, **kw: Any
    ) -> Generator[Service]:
        tokens = tmp_path / "tokens.yaml"
        tokens.write_text(yaml.safe_dump(TOKENS))
        values: dict[str, Any] = {
            "store": STORE,
            "db": tmp_path / "resources.sqlite",
            "tokens": tokens,
            "owner": "mk",
            "cluster": cluster.config,
            "poll_s": 1.0,
            "default_image": cluster.image,
            "simrun_wheel": cluster.wheel,
            "simrun_bin_wheel": cluster.bin_wheel,
            # the image of the runs has the wheels in /opt/simrun
            "harness_image": cluster.image,
        }
        settings = ServiceSettings(**{**values, **kw})
        backend = ArgoBackend(cluster.config, cluster.api)
        try:
            if rust_service():
                with _rust_service(settings, types, tmp_path) as http:
                    yield Service(http, cluster, settings, backend)
            else:
                with TestClient(create_app(settings, backend, types)) as http:
                    backend = http.app.state.backend  # ty: ignore[unresolved-attribute]
                    yield Service(http, cluster, settings, backend)
        finally:
            cluster.clean()

    return factory


def _entry_points(types: dict[str, TaskType], site: Path) -> None:
    """A distribution in `site` whose entry points are the task types, so the python
    of the Rust service finds them as installed plugins."""
    lines = [f"[{ENTRY_POINT_GROUP}]"]
    for name, task_type in types.items():
        found = next(
            f"{module.__name__}:{attr}"
            for module in list(sys.modules.values())
            for attr, value in list(vars(module).items())
            if value is task_type
        )
        lines.append(f"{name} = {found}")
    info = site / "simrun_test_types-0.0.dist-info"
    info.mkdir(parents=True)
    (info / "METADATA").write_text(
        "Metadata-Version: 2.1\nName: simrun-test-types\nVersion: 0.0\n"
    )
    (info / "entry_points.txt").write_text("\n".join(lines) + "\n")


def _wheel_binaries(settings: ServiceSettings, tmp: Path) -> Path:
    """The binaries of the wheel simrun-bin of the session, for an environment which
    has not installed it (continuous integration builds it for the images)."""
    assert settings.simrun_bin_wheel is not None, "no wheel simrun-bin"
    out = tmp / "bin"
    out.mkdir()
    with zipfile.ZipFile(settings.simrun_bin_wheel) as wheel:
        for info in wheel.infolist():
            if "/scripts/" in info.filename and not info.is_dir():
                target = out / Path(info.filename).name
                target.write_bytes(wheel.read(info))
                target.chmod(0o755)
    return out


@contextmanager
def _rust_service(
    settings: ServiceSettings, types: dict[str, TaskType] | None, tmp: Path
) -> Generator[httpx.Client]:
    """The Rust service `simrun-serve` of the settings, on a free port of this host.

    The task types given are found by the python of the service as plugins: their
    modules on its `PYTHONPATH`, their entry points in a distribution of their own.
    """
    binaries = worker.harness_bin() or _wheel_binaries(settings, tmp)
    config = tmp / "settings.yaml"
    config.write_text(yaml.safe_dump(settings.model_dump(mode="json")))
    env = os.environ | {
        "SIMRUN_CONFIG": str(config),
        "KUBECONFIG": str(KUBECONFIG),
        worker.HARNESS_BIN_ENV: str(binaries),
    }
    if types is not None:
        site = tmp / "site"
        _entry_points(types, site)
        # the modules of the types where the tests import them from
        env["PYTHONPATH"] = os.pathsep.join([str(site), *filter(None, sys.path)])
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    log = (tmp / "service.log").open("wb")
    process = subprocess.Popen(
        [
            str(binaries / "simrun-serve"),
            *("--host", "127.0.0.1", "--port", str(port)),
            *("--python", sys.executable),
        ],
        env=env,
        stdout=log,
        stderr=subprocess.STDOUT,
    )
    http = httpx.Client(base_url=f"http://127.0.0.1:{port}", timeout=120)
    try:
        deadline = time.monotonic() + 60
        while True:
            assert process.poll() is None, (tmp / "service.log").read_text()
            try:
                http.get("/runs")
                break
            except httpx.TransportError:
                assert time.monotonic() < deadline, (tmp / "service.log").read_text()
                time.sleep(0.2)
        yield http
    finally:
        http.close()
        process.terminate()
        try:
            process.wait(30)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        log.close()
        print((tmp / "service.log").read_text()[-20000:])


@pytest.fixture
def service(
    service_factory: Callable[..., AbstractContextManager[Service]],
) -> Iterator[Service]:
    """The service with the task types of the entry points."""
    with service_factory() as svc:
        yield svc
