# The image of the runs of the cluster tests: simrun (the worker and the demo plugin)
# and its Rust binaries (simrun-bin, the harness) from the wheels of the working tree,
# with the dependencies of the python harness only.
FROM python:3.14-slim-trixie
RUN pip install --no-cache-dir --root-user-action=ignore "pydantic>=2.14" "pyyaml>=6.0.3"
ARG WHEEL
ARG BIN_WHEEL
COPY ${WHEEL} ${BIN_WHEEL} /tmp/
RUN pip install --no-cache-dir --root-user-action=ignore --no-deps /tmp/${WHEEL} \
    /tmp/${BIN_WHEEL} && rm /tmp/${WHEEL} /tmp/${BIN_WHEEL}
# the user of the host who owns the store of the tests
ARG UID=1000
ARG GID=1000
USER ${UID}:${GID}
