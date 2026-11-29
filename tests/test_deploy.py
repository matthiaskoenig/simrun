"""The image of the service and its deployment fit together."""

from pathlib import Path

import yaml

ROOT = Path(__file__).parents[1]
DOCKERFILE = (ROOT / "deploy/service/Dockerfile").read_text()


def _env() -> dict[str, str]:
    """The variables of the ENV instructions (the image at runtime)."""
    env: dict[str, str] = {}
    text = DOCKERFILE.replace("\\\n", " ")
    for line in text.splitlines():
        if line.startswith("ENV "):
            for pair in line.removeprefix("ENV ").split():
                key, _, value = pair.partition("=")
                env[key] = value.strip('"')
    return env


def _manifest(kind: str, name: str) -> dict:
    docs = yaml.safe_load_all((ROOT / "deploy/cluster/simrun.yaml").read_text())
    return next(
        d for d in docs if d and d["kind"] == kind and d["metadata"]["name"] == name
    )


def _deployment() -> dict:
    return _manifest("Deployment", "simrun")


def _settings() -> dict:
    config = _manifest("ConfigMap", "simrun-config")
    return yaml.safe_load(config["data"]["settings.yaml"])


def test_the_service_keeps_the_cache_of_uv() -> None:
    # the service resolves environments with uv at runtime: a cache on a volume,
    # no cache only while the image is built
    env = _env()
    assert "UV_NO_CACHE" not in env
    cache = env["UV_CACHE_DIR"]
    spec = _deployment()["spec"]["template"]["spec"]
    (container,) = spec["containers"]
    mounts = {m["mountPath"]: m["name"] for m in container["volumeMounts"]}
    volume = next(v for v in spec["volumes"] if v["name"] == mounts[cache])
    assert "persistentVolumeClaim" in volume


def test_plugins_are_installed_with_the_lock_of_simrun_as_constraints() -> None:
    text = DOCKERFILE.replace("\\\n", " ")
    (line,) = [line for line in text.splitlines() if "/tmp/plugins/*.whl;" in line]
    assert "--constraint /tmp/constraints.txt" in line
    assert "COPY constraints.txt /tmp/constraints.txt" in DOCKERFILE


def test_the_service_serves_the_web_app_of_the_image() -> None:
    # the built app of the context (`web/`) is the directory `web` of the settings
    assert f"COPY web/ {_settings()['web']}/" in DOCKERFILE


def test_the_image_runs_the_service_with_the_python_of_its_plugins() -> None:
    # simrun-serve, the command of the image, which the deployment keeps
    assert (
        'CMD ["simrun-serve", "--host", "0.0.0.0", "--port", "8000", '
        '"--python", "/opt/venv/bin/python"]' in DOCKERFILE
    )
    [container] = _deployment()["spec"]["template"]["spec"]["containers"]
    assert "command" not in container
    assert "args" not in container


def test_the_builds_copy_the_wheel_of_the_image() -> None:
    settings = _settings()
    assert settings["simrun_wheel"] == "/opt/simrun/" + _env_arg("WHEEL")
    assert (
        settings["harness_image"]
        == _deployment()["spec"]["template"]["spec"]["containers"][0]["image"]
    )
    assert settings["backend"] == "argo"


def _env_arg(name: str) -> str:
    """The default of an ARG of the Dockerfile."""
    (line,) = [x for x in DOCKERFILE.splitlines() if x.startswith(f"ARG {name}=")]
    return line.split("=", 1)[1]
