# syntax=docker/dockerfile:1
# The image of the service (`deploy/cluster/simrun.yaml`): uv, which resolves the
# environments of the runs, simrun with the dependencies of its lock, its wheel and
# the wheel of its Rust binaries at the paths of `simrun_wheel` and `simrun_bin_wheel`
# of the settings (the images of the environments install them), the plugins whose
# task types the service validates and splits, and the built web app at the path of
# `web` of the settings, which the service serves at /ui/.
#
# The build context, see "The service image" in docs/deployment.md:
#   requirements.txt  `uv export --frozen --no-dev --no-emit-project
#                     --no-emit-package simrun-bin` of simrun
#   constraints.txt   the same without hashes, the constraints of the plugins
#   simrun-<version>-py3-none-any.whl
#   simrun_bin-<version>-py3-none-manylinux_2_28_x86_64.whl
#   plugins/          the wheels of the plugins (may be empty)
#   web/              the web app, `npm ci && npm run build` in frontend/ (its dist/)
ARG BASE=registry.cluster.internal:5000/astral-sh/uv:0.13.7-python3.14-trixie-slim@sha256:e80c05a310400cfc90af00b5b7271ef9ad24816e3265e1162af8a678e1aad099
FROM ${BASE}
# the cache of uv at runtime (the service resolves environments with it) is a
# volume of the deployment; the build itself uses no cache
ENV UV_PYTHON_DOWNLOADS=never \
    UV_LINK_MODE=copy \
    UV_CACHE_DIR=/var/cache/uv \
    VIRTUAL_ENV=/opt/venv \
    PATH="/opt/venv/bin:$PATH"
RUN uv venv /opt/venv --python 3.14
COPY requirements.txt /tmp/requirements.txt
RUN uv pip install --no-cache --no-deps --require-hashes -r /tmp/requirements.txt \
    && rm /tmp/requirements.txt
ARG WHEEL=simrun-0.4.1-py3-none-any.whl
ARG BIN_WHEEL=simrun_bin-0.4.1-py3-none-manylinux_2_28_x86_64.whl
COPY ${WHEEL} ${BIN_WHEEL} /opt/simrun/
RUN uv pip install --no-cache --no-deps /opt/simrun/${WHEEL} /opt/simrun/${BIN_WHEEL}
# the plugins with their dependencies, at the versions of the lock of simrun
COPY constraints.txt /tmp/constraints.txt
COPY plugins/ /tmp/plugins/
RUN if ls /tmp/plugins/*.whl > /dev/null 2>&1; then \
        uv pip install --no-cache --constraint /tmp/constraints.txt /tmp/plugins/*.whl; \
    fi \
    && rm -rf /tmp/plugins /tmp/constraints.txt
COPY web/ /opt/simrun/web/
EXPOSE 8000
# the python service (uvicorn) by default; SIMRUN_SERVICE=rust runs the Rust one,
# simrun-serve of simrun-bin, with the python of the image for its python plugins
ENV SIMRUN_SERVICE=python
CMD ["sh", "-c", "if [ \"$SIMRUN_SERVICE\" = rust ]; then exec simrun-serve --host 0.0.0.0 --port 8000 --python /opt/venv/bin/python; else exec uvicorn --factory simrun.service.app:serve --host 0.0.0.0 --port 8000 --timeout-graceful-shutdown 5; fi"]
