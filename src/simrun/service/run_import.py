"""A run computed elsewhere, e.g. in the browser, taken into the store (`POST /runs/import`).

The archive is an uncompressed tar with the layout of a run in the store
(`simrun.store`): `run.json` at its top and the directories of the tasks below
`tasks/<task>/` (`settings.json`, `provenance.json`, `out/`, `units/`, `workers/`,
`logs/` with `logs/index.json`, `progress.jsonl`), ended by a zero block. Its members
are regular files and directories with relative paths, no links; `run.json` is the record of a run
which ended, and every other member is below the directory of a task of its
workflow. A pid file of a process (`tasks/<task>/logs/<name>.pid`) is refused: the
local backend kills the processes the pid files of the store name when it starts.

`read_archive` checks an archive and reads its record, `extract` writes its members
into a directory; the service takes the identity of the record from the caller,
writes it into the directory and renames the directory into `runs/` under the lock
of the records, so a run appears complete or not at all.
"""

import json
import re
import shutil
import tarfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Literal

from pydantic import ValidationError

from simrun.store import RECORD_FILE, RunRecord, RunState

# the run id of `RunStore.new_run_id`
RUN_ID = re.compile(r"[0-9]{8}-[0-9]{6}-[0-9a-f]{6}")
ENDED = (RunState.SUCCEEDED, RunState.FAILED, RunState.CANCELLED)
TASKS_DIR = "tasks"
NOT_A_TAR = "the body is not a tar archive"


class ImportRefused(ValueError):
    """An archive which is not a run of the store: a 422 with the message."""


@dataclass(frozen=True)
class Member:
    """A member of the archive.

    Attributes:
        info: Its header.
        parts: The parts of its path, without `.`.
        kind: A regular file or a directory.
    """

    info: tarfile.TarInfo
    parts: tuple[str, ...]
    kind: Literal["file", "dir"]


def _member(info: tarfile.TarInfo) -> Member | None:
    """A member checked for its type and its path; None for the top directory.

    Raises:
        ImportRefused: Neither a regular file nor a directory, or a path which is
            absolute or has `..`.
    """
    if info.type in (tarfile.REGTYPE, tarfile.AREGTYPE):
        kind: Literal["file", "dir"] = "file"
    elif info.type == tarfile.DIRTYPE:
        kind = "dir"
    else:
        raise ImportRefused(
            f"member {info.name!r} is not a regular file or a directory"
        )
    path = PurePosixPath(info.name)
    if path.is_absolute() or ".." in path.parts:
        raise ImportRefused(f"member {info.name!r} is not a relative path")
    if not path.parts:
        if kind == "file":
            raise ImportRefused(f"member {info.name!r} is not a relative path")
        return None
    return Member(info, path.parts, kind)


def _check_end(tar: tarfile.TarFile, infos: list[tarfile.TarInfo]) -> None:
    """Check that a zero block follows the last member, the end of the archive.

    `tarfile` takes an archive which is cut off within a header for one which ends
    there; the end is checked, so a cut archive is refused as no archive.

    Raises:
        ImportRefused: No zero block after the last member.
    """
    end = 0
    if infos:
        last = infos[-1]
        size = last.size if last.isreg() else 0
        end = last.offset_data + -(-size // tarfile.BLOCKSIZE) * tarfile.BLOCKSIZE
    fileobj = tar.fileobj
    if fileobj is None:
        raise ImportRefused(NOT_A_TAR)
    fileobj.seek(end)
    if fileobj.read(tarfile.BLOCKSIZE) != bytes(tarfile.BLOCKSIZE):
        raise ImportRefused(NOT_A_TAR)


def _members(tar: tarfile.TarFile) -> list[Member]:
    """The members of an archive, checked; a path is one file or one directory.

    Raises:
        ImportRefused: A member of another type, a path which is not relative, a
            file of a path which another member has or which is a directory of
            another member.
    """
    kinds: dict[tuple[str, ...], str] = {}
    members = []
    try:
        infos = tar.getmembers()
    except tarfile.TarError as error:
        raise ImportRefused(NOT_A_TAR) from error
    _check_end(tar, infos)
    for info in infos:
        member = _member(info)
        if member is None:
            continue
        clash = ImportRefused(f"member {info.name!r} clashes with another member")
        for depth in range(1, len(member.parts)):
            if kinds.setdefault(member.parts[:depth], "dir") != "dir":
                raise clash
        seen = kinds.get(member.parts)
        if seen is not None and "file" in (seen, member.kind):
            raise clash
        kinds[member.parts] = member.kind
        members.append(member)
    return members


def _record(text: bytes) -> RunRecord:
    """The record of `run.json`, a run which ended.

    Raises:
        ImportRefused: No JSON, no valid record, an id which is not a run id, a run
            which has not ended or tasks which are not the ones of its workflow.
    """
    try:
        value = json.loads(text)
    except ValueError:
        raise ImportRefused(f"{RECORD_FILE} is not JSON") from None
    try:
        record = RunRecord.model_validate(value)
    except ValidationError as error:
        errors = "; ".join(
            f"{'.'.join(map(str, e['loc']))}: {e['msg']}" if e["loc"] else e["msg"]
            for e in error.errors()
        )
        raise ImportRefused(
            f"{RECORD_FILE} is not a valid run record: {errors}"
        ) from None
    if not RUN_ID.fullmatch(record.id):
        raise ImportRefused(
            f"run id {record.id!r} is not of the form YYYYMMDD-HHMMSS-<6 hex>"
        )
    if record.state not in ENDED:
        raise ImportRefused(f"run {record.id} has not ended: it is {record.state}")
    if list(record.tasks) != [t.id for t in record.workflow.tasks]:
        raise ImportRefused(
            f"the tasks of run {record.id} are not the tasks of its workflow"
        )
    return record


def _check_places(members: list[Member], record: RunRecord) -> None:
    """Check that every member is `run.json` or in the directory of a task.

    Raises:
        ImportRefused: A member elsewhere, or a pid file of a process.
    """
    tasks = set(record.tasks)
    for member in members:
        parts, name = member.parts, member.info.name
        placed = (
            (parts == (RECORD_FILE,) and member.kind == "file")
            or (parts == (TASKS_DIR,) and member.kind == "dir")
            or (
                len(parts) >= 2
                and parts[0] == TASKS_DIR
                and parts[1] in tasks
                and (len(parts) > 2 or member.kind == "dir")
            )
        )
        if not placed:
            raise ImportRefused(
                f"member {name!r} is neither {RECORD_FILE} nor in the directory of "
                "a task of the run"
            )
        if len(parts) == 4 and parts[2] == "logs" and parts[3].endswith(".pid"):
            raise ImportRefused(f"member {name!r} is a pid file of a process")


def read_archive(tar: tarfile.TarFile) -> tuple[RunRecord, list[Member]]:
    """The record and the members of an archive of a run, checked.

    Args:
        tar: The archive, opened for reading.

    Returns:
        The record of its `run.json` and its members but the top directory.

    Raises:
        ImportRefused: The archive is not a run which ended, see the module.
    """
    members = _members(tar)
    found = next(
        (m for m in members if m.parts == (RECORD_FILE,) and m.kind == "file"), None
    )
    if found is None:
        raise ImportRefused(f"the archive has no {RECORD_FILE}")
    handle = tar.extractfile(found.info)
    if handle is None:
        raise ImportRefused(f"the archive has no {RECORD_FILE}")
    try:
        with handle:
            text = handle.read()
    except tarfile.TarError as error:
        raise ImportRefused(NOT_A_TAR) from error
    record = _record(text)
    _check_places(members, record)
    return record, members


def extract(tar: tarfile.TarFile, members: list[Member], target: Path) -> None:
    """Write the members of a checked archive into a new directory.

    Args:
        tar: The archive.
        members: Its members, of `read_archive`.
        target: The directory, which must not exist; the modes and times of the
            members are not kept.

    Raises:
        ImportRefused: The content of a member is cut off.
    """
    target.mkdir()
    for member in members:
        path = target.joinpath(*member.parts)
        if member.kind == "dir":
            path.mkdir(parents=True, exist_ok=True)
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        source = tar.extractfile(member.info)
        if source is None:  # a regular file always has its content
            raise ImportRefused(f"member {member.info.name!r} has no content")
        try:
            with source, path.open("xb") as sink:
                shutil.copyfileobj(source, sink)
        except tarfile.TarError as error:
            raise ImportRefused(NOT_A_TAR) from error


def open_archive(path: Path) -> tarfile.TarFile:
    """An uncompressed tar file opened for reading.

    Raises:
        ImportRefused: The file is not a tar.
    """
    try:
        return tarfile.open(path, mode="r:")
    except tarfile.TarError as error:
        raise ImportRefused(NOT_A_TAR) from error
